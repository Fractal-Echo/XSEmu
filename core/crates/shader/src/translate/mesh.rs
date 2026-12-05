//! Mesh programs: the console's mesh shaders, which its GPU runs as a primitive shader (NGG) whose lanes each export
//! one vertex and one primitive. One console thread runs on one host lane of a D3D mesh shader, a 64-lane program in
//! one of the compute layouts (`Layout`), the host group whole host waves as a compute program's is. D3D takes
//! `WaveSize` on compute shaders alone, so a mesh shader can't ask for the 32-lane host waves the layouts are built
//! for: the host has to run mesh shaders in waves of 32, as NVIDIA's do, which the gpu crate's `DispatchMesh` checks.
//!
//! What the hardware hands the program: its user SGPRs from s8; in s3 the wave's merged wave info, its index in the
//! group in bits 24-27, the group's waves in bits 28-31 and its lanes in the group in bits 0-7 and 8-15; in v5 the group's index in the dispatch times
//! the group's threads plus the thread's index in the group (a mesh dispatch is a draw whose vertex index counts the
//! groups' threads, and every wave reads the group from its first lane's), and 0 in v0-v4. The host dispatches the
//! console's groups flat, as one row of groups, so `SV_GroupID.x` is the group's index.
//!
//! What it exports: `s_sendmsg` GS_ALLOC_REQ sets the group's vertex and primitive counts from M0 (vertices in bits
//! 0-11, primitives in bits 12-23), kept in groupshared memory; `exp pos0`, the position exports past it and
//! `exp param<n>` give the thread's vertex's outputs as a vertex program's do ([`super::vertex::outputs`]), and
//! `exp prim` the thread's primitive: its vertices' indices in bits 0-8, 10-18 and 20-28 and a null primitive in bit 31.
//! The exports go to per-lane export slots under EXEC (a bank per pass). At the program's one end every thread meets at
//! a group barrier; the counts, each at most the declared maximum and both 0 if either is, are set (`SetMeshOutputCounts`), then each thread
//! below the vertex count stores its vertex and each below the primitive count its primitive's indices, a null
//! primitive, one that names a vertex past the count, or one never exported culled (`SV_CullPrimitive`, its indices 0).
//! Refused by name: a topology other than lines and triangles, a group past 128 threads, a primitive export's second
//! channel (layer, viewport and shading rate), a per-primitive parameter, 16-bit exports, any other target, and a
//! program with an `s_barrier` in a loop. A wave whose path skips `s_barrier`s another meets meets them as group
//! barriers where it rejoins, or before the end's ([`pads`]), as the hardware's barriers go on without a wave that ended.

use super::vertex::{self, Source};
use super::{Ctx, Layout, RN, Refusal, Result, Slot, VGPR};
use crate::container::native::MeshIo;
use crate::dxil::entry::{Element, MeshInfo, Topology, interp, semantic};
use crate::dxil::mesh as ms;
use crate::dxil::module::{Attr, Const, Global, Type};
use crate::dxil::{BinOp, Pred, Value};
use crate::ir::Program;
use crate::ir::cfg::Term;
use crate::isa::{Fields, Op};

const POS0: u8 = 12;
const PRIM: u8 = 20;
const PARAM0: u8 = 32;
/// `s_sendmsg`'s GS_ALLOC_REQ.
pub(super) const ALLOC_REQ: u16 = 9;
/// Where a mesh program's export slots start: a bank of 256 per pass, past the pixel and vertex programs' slots and the
/// clock.
pub(super) const EXPORTS: Slot = 1280;
const _: () = assert!(EXPORTS > super::CLOCK && EXPORTS + 2 * 256 <= super::SHADOWS);

/// A mesh program's signatures and limits, worked out before it's translated.
#[derive(Clone, Debug)]
pub(super) struct Mesh {
    pub outputs: Vec<Element>,
    /// The export each output element's column is stored from.
    sources: Vec<[Source; 4]>,
    /// `SV_CullPrimitive` alone.
    pub primitive_outputs: Vec<Element>,
    pub info: MeshInfo,
    pub threads: u32,
    /// For each block, the group barriers it meets on its way to each successor, in [`Term::successors`]' order, or to
    /// the program's end ([`pads`]).
    pub pads: Vec<[usize; 2]>,
}

impl Mesh {
    /// `params` pairs each parameter a pixel program reads with the input row it reads it at ([`super::link`]).
    pub fn new(program: &Program, io: &MeshIo, params: &[(u8, u8)]) -> Result<Mesh> {
        let topology = match io.topology {
            1 => Topology::Line,
            2 => Topology::Triangle,
            _ => return Err(Refusal::Form(Op::Exp, "a mesh topology other than lines or triangles")),
        };
        if io.threads == 0 || io.threads > 128 {
            return Err(Refusal::Form(Op::Exp, "a mesh group of no threads or past 128"));
        }
        let Some(pads) = pads(program) else {
            return Err(Refusal::Form(Op::SBarrier, "a mesh program with a barrier in a loop"));
        };
        let mut written = [0u8; 64];
        for inst in program.blocks.iter().flat_map(|b| &b.insts) {
            let Fields::Exp(e) = &inst.fields else { continue };
            if e.compr {
                return Err(Refusal::Form(Op::Exp, "16-bit exports"));
            }
            match e.target {
                POS0..=15 | PARAM0..=63 => {}
                PRIM if e.enable & !1 == 0 => {}
                PRIM => return Err(Refusal::Form(Op::Exp, "a primitive export's layer, viewport or shading rate")),
                _ => return Err(Refusal::Form(Op::Exp, "a target a mesh program doesn't export")),
            }
            written[usize::from(e.target)] |= e.enable;
        }
        let exported = |param: u8| written.get(usize::from(PARAM0) + usize::from(param)).is_some_and(|&w| w != 0);
        if io.outputs.iter().any(|o| o.per_primitive && exported(o.param)) {
            return Err(Refusal::Form(Op::Exp, "a per-primitive parameter"));
        }
        let (mut outputs, sources) = vertex::outputs(&written, params, io.clip_cntl)?;
        for e in &mut outputs {
            e.interp = if e.semantic == semantic::POSITION { interp::LINEAR_NOPERSPECTIVE } else { interp::LINEAR };
        }
        let info = MeshInfo {
            max_vertices: io.max_vertices.min(io.threads),
            max_primitives: io.max_primitives.min(io.threads),
            topology,
            payload_bytes: 0,
        };
        Ok(Mesh { outputs, sources, primitive_outputs: vec![ms::cull_primitive()], info, threads: io.threads, pads })
    }

    /// Whether it writes `SV_Position`.
    pub fn position(&self) -> bool {
        self.outputs.first().is_some_and(|e| e.semantic == semantic::POSITION)
    }
}

/// The group barriers each block meets on its way out ([`Mesh::pads`]), so that every path from the entry to a block
/// meets the same number of barriers, and every path to an end as many as the most any does; `None` where a loop holds
/// an `s_barrier`, which no count bounds. On the console a wave that ends leaves the hardware's barriers and the others
/// meet theirs without it, and a wave may skip one another meets, as one that alone sets the counts does to meet a
/// barrier before its exports when they are zero. On the host every wave meets the group barrier at the program's end
/// before the counts are read, so each meets the barriers its path skips where it rejoins the others, and the ones a
/// shorter path to an end skips before the end's: no wave meets the end's barrier at another's `s_barrier`. Waves then
/// meet barriers at different places, as the console's own `s_barrier`s in a wave's branch already have them do: D3D
/// leaves a group barrier outside group-uniform control flow undefined, and this counts on the host's GPUs pairing the
/// barriers each wave meets in order, wherever it meets them, as the console's does.
pub(super) fn pads(program: &Program) -> Option<Vec<[usize; 2]>> {
    let n = program.blocks.len();
    let barriers: Vec<usize> = program.blocks.iter().map(|b| b.insts.iter().filter(|i| i.op == Op::SBarrier).count()).collect();
    let mut need: Vec<Option<usize>> = vec![None; n];
    *need.first_mut()? = Some(0);
    let mut passes = 0;
    loop {
        let mut changed = false;
        for (b, block) in program.blocks.iter().enumerate() {
            let Some(before) = need[b] else { continue };
            let after = before + barriers[b];
            for s in block.term.successors().map(|s| s as usize) {
                if need.get(s)?.is_none_or(|k| k < after) {
                    need[s] = Some(after);
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
        passes += 1;
        if passes > n {
            return None;
        }
    }
    let out = |b: usize| need[b].map(|k| k + barriers[b]);
    let most = (0..n).filter(|&b| program.blocks[b].term == Term::End).filter_map(out).max().unwrap_or(0);
    let pads = (0..n)
        .map(|b| {
            let Some(after) = out(b) else { return [0, 0] };
            let mut pad = [0, 0];
            match program.blocks[b].term {
                Term::End => pad[0] = most - after,
                term => {
                    for (k, s) in term.successors().enumerate() {
                        pad[k] = need[s as usize].map_or(0, |k| k - after);
                    }
                }
            }
            pad
        })
        .collect();
    Some(pads)
}

/// The slot of export `target`'s component `c` in pass `sub`.
fn slot(sub: u8, target: u8, c: u8) -> Slot {
    EXPORTS + 256 * Slot::from(sub) + 4 * Slot::from(target) + Slot::from(c)
}

impl Ctx<'_, '_> {
    /// EXEC, the system-value registers and the group's counts, before the first instruction.
    pub(super) fn mesh_prologue(&mut self, m: &Mesh, users: u8) {
        let (flat, threads) = self.group(m.threads);
        let axis = self.i32(0);
        let group = self.op_call("dx.op.groupId.i32", 94, self.t.i32, &[self.t.i32], RN, &[axis]);
        let k = self.i32(m.threads.into());
        let base = self.b.bin(BinOp::Mul, group, k);
        let lanes: u32 = if self.layout == Layout::Wave32 { 32 } else { 64 };
        for (sub, &t) in (0u8..).zip(&threads) {
            let zero = self.i32(0);
            for v in 0..5 {
                self.set(VGPR + 256 * Slot::from(sub) + v, zero);
            }
            let index = self.b.bin(BinOp::Add, base, t);
            self.set(VGPR + 256 * Slot::from(sub) + 5, index);
            let null = self.i32(i64::from(i32::MIN));
            self.set(slot(sub, PRIM, 0), null);
        }
        let per = self.i32(lanes.into());
        let wave = self.b.bin(BinOp::UDiv, threads[0], per);
        let first = self.b.bin(BinOp::Mul, wave, per);
        let left = self.b.bin(BinOp::Sub, k, first);
        let past = self.b.cmp(Pred::IUgt, left, per);
        let n = self.b.select(past, per, left);
        let (eight, twenty_four) = (self.i32(8), self.i32(24));
        let waves = self.i32(i64::from(m.threads.div_ceil(lanes)) << 28);
        let info = self.b.bin(BinOp::Shl, wave, twenty_four);
        let info = self.b.bin(BinOp::Or, info, waves);
        let gs = self.b.bin(BinOp::Shl, n, eight);
        let info = self.b.bin(BinOp::Or, info, gs);
        let info = self.b.bin(BinOp::Or, info, n);
        self.mesh_threads = threads;
        self.common_prologue(users);
        self.set(3, info);
        let zero = self.i32(0);
        let leader = self.b.cmp(Pred::IEq, flat, zero);
        let counts = self.mesh_counts();
        self.guarded(leader, |cx| {
            cx.b.store(counts, zero, 4);
            None
        });
        self.group_barrier();
        self.end_prologue();
    }

    /// The groupshared dword the group's counts are kept in, declared at its first use.
    fn mesh_counts(&mut self) -> Value {
        if let Some(c) = self.mesh_counts {
            return c;
        }
        let m = &mut *self.b.module;
        let ty = m.ty(Type::Array(1, self.t.i32));
        let init = m.constant(Const::Undef(ty));
        let g =
            m.global(Global { name: "mesh_counts".into(), ty, addrspace: 3, constant: false, init: Some(init), align: 4, internal: true });
        let zero = self.i32(0);
        let c = self.b.gep(Value::Global(g), vec![zero, zero]);
        self.mesh_counts = Some(c);
        c
    }

    pub(super) fn group_barrier(&mut self) {
        let mode = self.i32(1 | 8);
        self.op_call("dx.op.barrier", 80, self.t.void, &[self.t.i32], &[Attr::NoDuplicate, Attr::NoUnwind], &[mode]);
    }

    /// `n` group barriers ([`pads`]).
    pub(super) fn group_barriers(&mut self, n: usize) {
        for _ in 0..n {
            self.group_barrier();
        }
    }

    /// `n` group barriers where `c` (an i1, the same across the console wave) holds.
    pub(super) fn group_barriers_where(&mut self, c: Value, n: usize) {
        let (then, join) = (self.b.new_block(), self.b.new_block());
        self.b.cond_br(c, then, join);
        self.b.at(then);
        self.group_barriers(n);
        self.b.br(join);
        self.b.at(join);
    }

    /// `s_sendmsg` GS_ALLOC_REQ: the group's counts from M0.
    pub(super) fn mesh_alloc(&mut self) {
        let m0 = self.get(Slot::from(crate::ir::effects::M0));
        let counts = self.mesh_counts();
        self.b.store(counts, m0, 4);
    }

    /// `exp`: the enabled components into this lane's export slots of the current pass.
    pub(super) fn mesh_export(&mut self, target: u8, enable: u8, src: [u8; 4]) {
        let active = self.active();
        for c in (0..4u8).filter(|c| enable & (1 << c) != 0) {
            let slot = slot(self.sub(), target, c);
            let v = self.get(self.vgpr(src[usize::from(c)]));
            let old = self.get(slot);
            let v = self.b.select(active, v, old);
            self.set(slot, v);
        }
    }

    /// The program's end, which every console end block branches to: the counts set, then each thread's vertex and
    /// primitive stored.
    pub(super) fn mesh_epilogue(&mut self, m: &Mesh, exit: usize) -> Result<()> {
        let mut failed = None;
        self.cur = exit;
        self.b.at(self.first[exit]);
        self.seal_ready();
        self.group_barrier();
        let counts = self.mesh_counts();
        let packed = self.b.load(counts, 4);
        let field = |cx: &mut Self, at: i64, max: u32| {
            let k = cx.i32(at);
            let v = cx.b.bin(BinOp::LShr, packed, k);
            let mask = cx.i32(0xFFF);
            let v = cx.b.bin(BinOp::And, v, mask);
            let max = cx.i32(max.into());
            let past = cx.b.cmp(Pred::IUgt, v, max);
            cx.b.select(past, max, v)
        };
        let vertices = field(self, 0, m.info.max_vertices);
        let primitives = field(self, 12, m.info.max_primitives);
        let zero = self.i32(0);
        let (no_vertices, no_primitives) = (self.b.cmp(Pred::IEq, vertices, zero), self.b.cmp(Pred::IEq, primitives, zero));
        let none = self.b.bin(BinOp::Or, no_vertices, no_primitives);
        let (vertices, primitives) = (self.b.select(none, zero, vertices), self.b.select(none, zero, primitives));
        ms::set_mesh_output_counts(&mut self.b, vertices, primitives);
        let threads = self.mesh_threads.clone();
        for (sub, t) in (0u8..).zip(threads) {
            let mut stores = Vec::new();
            for (id, (e, sources)) in (0u32..).zip(m.outputs.iter().zip(&m.sources)) {
                for c in (0..e.cols).filter(|c| e.usage & (1 << c) != 0) {
                    let v = match sources[usize::from(c)] {
                        None => self.i32(0),
                        Some((target, k)) => self.get(slot(sub, target, k)),
                    };
                    stores.push((id, c, self.bitcast(v, self.t.f32)));
                }
            }
            let inside = self.b.cmp(Pred::IUlt, t, vertices);
            self.guarded(inside, |cx| {
                let row = cx.i32(0);
                for (id, c, v) in stores {
                    if let Err(why) = ms::store_vertex_output(&mut cx.b, id, row, c, v, t) {
                        failed.get_or_insert(why);
                    }
                }
                None
            });
            let word = self.get(slot(sub, PRIM, 0));
            let zero = self.i32(0);
            let mut null = self.b.cmp(Pred::ISlt, word, zero);
            let corners = if m.info.topology == Topology::Line { 2 } else { 3 };
            let mut indices = Vec::new();
            for k in 0..corners {
                let shift = self.i32(10 * k);
                let v = self.b.bin(BinOp::LShr, word, shift);
                let mask = self.i32(0x1FF);
                let v = self.b.bin(BinOp::And, v, mask);
                let past = self.b.cmp(Pred::IUge, v, vertices);
                null = self.b.bin(BinOp::Or, null, past);
                indices.push(v);
            }
            let mut indices: Vec<Value> = indices.into_iter().map(|v| self.b.select(null, zero, v)).collect();
            indices.resize(3, zero);
            let one = self.i32(1);
            let cull = self.b.select(null, one, zero);
            let inside = self.b.cmp(Pred::IUlt, t, primitives);
            self.guarded(inside, |cx| {
                ms::emit_indices(&mut cx.b, t, [indices[0], indices[1], indices[2]]);
                let row = cx.i32(0);
                if let Err(why) = ms::store_primitive_output(&mut cx.b, 0, row, 0, cull, t) {
                    failed.get_or_insert(why);
                }
                None
            });
        }
        self.b.ret(None);
        failed.map_or(Ok(()), |why| Err(Refusal::Form(Op::Exp, why)))
    }
}
