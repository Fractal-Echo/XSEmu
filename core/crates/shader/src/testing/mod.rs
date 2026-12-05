//! What the dispatch tests run: compute programs with known inputs, each translated with the test dump
//! ([`crate::translate::translate_dumping`]) and run by the [`reference`] interpreter, so a test can dispatch the
//! translation on a host device and compare the two dumps. Hand-written cases cover what one program can pin down (the
//! empty-EXEC first-lane read, lane reads and writes across halves, partial waves); [`generate`] writes random programs
//! from the operations the translator and the reference both take, in each layout.

pub mod accesses;
pub mod draw;
pub mod generate;
mod half_float;
pub mod reference;
#[cfg(test)]
mod tests;

use crate::binding::{KNOWN_RUNS, KnownRun, TYPED_VIEWS, TypedView};
use crate::container::native::{ComputeIo, PsInput, RootParam, RootType, Usage, VsInput, VsOutput};
use crate::container::{HwStage, IndexEntry, NativeProgram, StageIo, Wave};
use crate::ir::Program;
use crate::isa::{Fields, Inst, Op, Operand, Valu, ValuEnc};
use crate::translate::{Known, Layout, Refusals, Translated, buffer_places, layout, translate_dumping_known};

/// A compute program and its dispatch: `groups` groups along x of `threads` threads, `user_data` in the user SGPRs, the
/// group's x id in the SGPR after them and the thread-group info (TG_SIZE) in the next, the thread's index in `v0`. A
/// pixel program ([`Case::pixel`]) instead draws a row of `threads` pixels (one group) behind [`draw::cover`], and the
/// SGPR after the user data reads 0.
#[derive(Clone, Debug)]
pub struct Case {
    pub name: String,
    pub code: Vec<u32>,
    pub pixel: Option<Pixels>,
    pub wave: Wave,
    pub threads: u32,
    pub groups: u32,
    pub user_data: Vec<u32>,
    /// The registers compared, and which of them hold floats (compared with both zeros equal and all NaNs equal).
    pub dump: Vec<Operand>,
    pub floats: Vec<bool>,
    /// Title memory the program can read: ranges of bytes at their GPU addresses.
    pub memory: Vec<(u64, Vec<u8>)>,
    /// The images console slot `i` of the table at [`IMAGE_TABLE`] holds, a compute program's root parameter 0 with its
    /// address in `s0` (as it is wherever `memory` holds that table); their T#s and texels are in `memory`.
    pub images: Vec<Image>,
}

/// An image a case reads or writes: a GFX10 `format`, MIMG `dim` (0 1D, 1 2D, 2 3D, 3 cube, 4 1D array, 5 2D array),
/// `size` (width, height, depth or layers, six a cube; 1 where the dimension has none), texels linear in title memory at `address` as
/// [`linear_pitches`] lays them out. A `written` image is stored to, and so in `UNORDERED_ACCESS` on the host.
#[derive(Clone, Debug)]
pub struct Image {
    pub format: u32,
    pub dim: u8,
    pub size: [u32; 3],
    pub address: u64,
    pub written: bool,
}

/// What [`set_ident_nonce`] set.
pub(crate) static IDENT_NONCE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Puts `n` in every module translated from now on (0 for none), so the same program translates to a module a
/// driver's cache hasn't seen: the compile lever's cold compiles. A translation remembered from before keeps its own.
pub fn set_ident_nonce(n: u32) {
    IDENT_NONCE.store(n, std::sync::atomic::Ordering::Relaxed);
}

/// Whether translations tally what each console operation costs ([`take_op_costs`]).
pub(crate) static OP_COSTS_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Per console operation: how many were lowered, the DXIL instructions they were lowered to, and those of them the
/// cleanup kept.
pub(crate) static OP_COSTS: std::sync::Mutex<std::collections::BTreeMap<&'static str, (u64, u64, u64)>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// Tallies, in every translation from now on, the DXIL instructions each console operation is lowered to, and those
/// the translator's cleanup keeps (both before the driver's own optimisation), or stops; the compile lever's
/// per-operation cost.
pub fn set_op_costs(on: bool) {
    OP_COSTS_ON.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// One console operation's line of the [`set_op_costs`] tally: how many were lowered, the DXIL instructions their
/// lowerings made, and those the cleanup kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpCost {
    pub op: &'static str,
    pub lowered: u64,
    pub made: u64,
    pub kept: u64,
}

/// The tally [`set_op_costs`] keeps, emptied, most instructions made first.
pub fn take_op_costs() -> Vec<OpCost> {
    let costs = std::mem::take(&mut *OP_COSTS.lock().unwrap_or_else(|e| e.into_inner()));
    let mut costs: Vec<OpCost> = costs.into_iter().map(|(op, (lowered, made, kept))| OpCost { op, lowered, made, kept }).collect();
    costs.sort_by_key(|c| (std::cmp::Reverse(c.made), c.op));
    costs
}

/// The tests' layout of a linear image (swizzle mode 0): rows of `width` texels padded to 256 bytes, slices and layers
/// to 512, as D3D12's copy footprints are. Only the tests' images are laid out this way; the console's own layouts are
/// the gpu crate's.
pub fn linear_pitches(width: u32, height: u32, texel_bytes: u32) -> (u32, u32) {
    let row = (width * texel_bytes).next_multiple_of(256);
    (row, (row * height).next_multiple_of(512))
}

impl Image {
    pub fn texel_bytes(&self) -> u32 {
        reference::buffer_format(self.format).map_or(0, |(widths, _)| widths.iter().sum::<u32>() / 8)
    }

    /// Row and slice pitches.
    pub fn pitches(&self) -> (u32, u32) {
        linear_pitches(self.size[0], self.size[1], self.texel_bytes())
    }

    /// Bytes of title memory its texels span.
    pub fn bytes(&self) -> usize {
        (self.pitches().1 * self.size[2]) as usize
    }

    /// Its T#: linear, the identity DST_SEL, one mip, the image type of its dimension.
    pub fn descriptor(&self) -> [u32; 8] {
        let [w, h, d] = self.size.map(|n| n - 1);
        [
            (self.address >> 8) as u32,
            (self.address >> 40) as u32 & 0xFF | self.format << 20 | (w & 3) << 30,
            (w >> 2) & 0xFFF | h << 14 | 1 << 31,
            4 | 5 << 3 | 6 << 6 | 7 << 9 | (8 + u32::from(self.dim)) << 28,
            d,
            0,
            0,
            0,
        ]
    }
}

/// Every case's LDS allocation.
pub const LDS_BYTES: u32 = 4096;
/// Every case's VGPR allocation, which a relative move's index is checked against.
pub const CASE_VGPRS: u16 = 256;
/// A typed view's range and its V#'s GFX10 buffer format: base, bytes, format.
pub type ViewRange = (u64, u64, u32);
/// Where the image cases' table of T#s is, and their texels after it, 64 KiB an image.
pub const IMAGE_TABLE: u64 = 0x4_0000_0000;
pub const IMAGE_TEXELS: u64 = IMAGE_TABLE + 0x1_0000;

/// What a pixel case's pixels are handed: the system values `input_addr` names, from `v0` in its bit order, and the
/// attributes the vertex shader exports, attribute `k` (input row `k`) at each of the triangle's three vertices. The
/// VGPRs in `seeded` (barycentrics, whose last bits are the rasterizer's) start the reference with what the host's
/// pixels held, taken from the dump: the program must not write them. `POS_FIXED_PT` alone, in `v0`, is `x`. The
/// line stipple coordinate and `ANCILLARY` are 0 (the draw is at pixel frequency), `POS_W_FLOAT` is the pixel's
/// clip-space W and
/// `FRONT_FACE` is 1.0 (the triangle is clockwise on screen, a front face).
#[derive(Clone, Debug, Default)]
pub struct Pixels {
    pub input_addr: u32,
    pub attributes: Vec<[[f32; 4]; 3]>,
    pub seeded: Vec<u8>,
    /// The format each colour target's export is written for ([`crate::container::native::StageIo::Ps`]'s `exports`).
    pub exports: [crate::container::native::ExportFormat; 8],
    /// Drawn as a rectangle: the triangle [`draw::RECT`], which covers half the row, through
    /// [`crate::translate::rect_gs`], which adds the fourth corner and so the other half.
    pub rect: bool,
    /// Drawn with a translated console vertex program of this wave size ([`draw::console_cover`]) in place of
    /// [`draw::cover`], which draws the same.
    pub console_vertex: Option<Wave>,
    /// With a console vertex program, one that loads [`draw::VERTICES`] and the attributes through its fetch from
    /// vertex buffers in the case's memory ([`draw::console_fetch`]).
    pub fetched: bool,
    /// The attributes shaded flat (`SPI_PS_INPUT_CNTL.FLAT_SHADE`), a bit each.
    pub flat: u32,
}

impl Case {
    pub fn stage(&self) -> HwStage {
        if self.pixel.is_some() { HwStage::Ps } else { HwStage::Cs }
    }

    pub fn native(&self) -> NativeProgram {
        let users = self.user_data.len() as u32;
        let table = RootParam { root: RootType::Table, table_offset_dwords: 0, sgprs: 1, base_register: 0, user_data: 0, slot: 0 };
        let (io, layout) = match &self.pixel {
            Some(px) => {
                let inputs = (0..px.attributes.len() as u8)
                    .map(|k| PsInput {
                        usage: Usage::Generic,
                        row: k,
                        mask: 0xF,
                        attr: k,
                        flat: px.flat >> k & 1 != 0,
                        linear: false,
                        fp16: false,
                        pack2: false,
                        row2: 0,
                    })
                    .collect();
                let io = StageIo::Ps { inputs, input_addr: px.input_addr, db_shader_control: 0, patches: Vec::new(), exports: px.exports };
                let user =
                    RootParam { root: RootType::Constants, table_offset_dwords: 0, sgprs: users, base_register: 0, user_data: 0, slot: 0 };
                (io, vec![if self.images.is_empty() { user } else { table }])
            }
            None => {
                let layout = if self.images.is_empty() && !self.has_table() { Vec::new() } else { vec![table] };
                (StageIo::Cs(ComputeIo { rsrc2: users << 1 | 1 << 7 | 1 << 10, threads: [self.threads, 1, 1] }), layout)
            }
        };
        NativeProgram {
            stage: self.stage(),
            wave: self.wave,
            vgprs: CASE_VGPRS,
            sgprs: 106,
            lds_bytes: LDS_BYTES,
            layout,
            used: Vec::new(),
            io,
            code: self.code.clone(),
        }
    }

    /// Translated with the test dump and with the V# words a bind reads from the case's table ([`Case::known`]).
    pub fn translate(&self) -> Result<Translated, Refusals> {
        let native = self.native();
        translate_dumping_known(&native, &self.dump, &self.known(&native))
    }

    /// Whether `memory` holds a table at [`IMAGE_TABLE`], which a compute program takes as its root parameter 0.
    fn has_table(&self) -> bool {
        self.memory.iter().any(|(at, _)| *at == IMAGE_TABLE)
    }

    /// What a bind reads for `native` from the case's table: each traced V#'s word 3 at its place, a known run
    /// (`Bindings::known_runs` entry `k`, in place order) for each V# with a range ([`KnownRun::range`]), every range of
    /// a case's memory being one run of the dispatch runner's packed pages, and a typed view (`Bindings::typed_views`
    /// entry `k`, in place order) for each V# one stands for ([`TypedView::range`]) over a range inside the case's memory.
    pub fn known(&self, native: &NativeProgram) -> Known {
        self.bound(native).0
    }

    /// The ranges [`Case::known`]'s known runs cover, entry by entry.
    pub fn known_runs(&self) -> Vec<(u64, u64)> {
        self.bound(&self.native()).1
    }

    /// [`Case::known`]'s typed views, entry by entry.
    pub fn typed_views(&self) -> Vec<ViewRange> {
        self.bound(&self.native()).2
    }

    fn bound(&self, native: &NativeProgram) -> (Known, Vec<(u64, u64)>, Vec<ViewRange>) {
        let Some((_, table)) = self.memory.iter().find(|(at, _)| *at == IMAGE_TABLE) else { return Default::default() };
        let mut known = Known::default();
        let (mut runs, mut views) = (Vec::new(), Vec::new());
        let inside = |(base, bytes): &(u64, u64)| self.memory.iter().any(|(at, m)| *at <= *base && base + bytes <= at + m.len() as u64);
        for p in buffer_places(native).unwrap_or_default().into_iter().filter(|p| p.param == 0) {
            let word = |i: usize| {
                let at = p.offset as usize + 4 * i;
                Some(u32::from_le_bytes(table.get(at..at + 4)?.try_into().ok()?))
            };
            let Some(words) = (|| Some([word(0)?, word(1)?, word(2)?, word(3)?]))() else { continue };
            known.buffer_word3.push((p, words[3]));
            if let Some(range) = KnownRun::range(words).filter(|_| runs.len() < KNOWN_RUNS as usize) {
                known.buffer_runs.push((p, runs.len() as u8));
                runs.push(range);
            }
            if let Some((base, bytes)) = TypedView::range(words).filter(|r| views.len() < TYPED_VIEWS as usize && inside(r)) {
                known.buffer_views.push((p, views.len() as u8));
                views.push((base, bytes, words[3] >> 12 & 0x7F));
            }
        }
        (known, runs, views)
    }

    /// The console vertex program a pixel case is drawn with, if any: [`draw::console_cover`] or
    /// [`draw::console_fetch`] with each attribute `param<k>` at its own row `k`.
    pub fn vertex(&self) -> Option<NativeProgram> {
        let px = self.pixel.as_ref()?;
        let wave = px.console_vertex?;
        let n = px.attributes.len() as u8;
        let outputs =
            (0..n).map(|k| VsOutput { usage: Usage::Generic, row: k, param: k, per_primitive: false, fp16: false, pack2: false }).collect();
        let (inputs, code) = match px.fetched {
            true => {
                let inputs = (0..=n).map(|k| VsInput { usage: Usage::Generic, row: k, mask: 0xF, vgpr: 4 + 4 * k }).collect();
                (inputs, draw::console_fetch(px.attributes.len()))
            }
            false => (Vec::new(), draw::console_cover(&px.attributes)),
        };
        Some(NativeProgram {
            stage: HwStage::Vs,
            wave,
            vgprs: 256,
            sgprs: 106,
            lds_bytes: 0,
            layout: Vec::new(),
            used: Vec::new(),
            io: StageIo::Vs { inputs, outputs, clip_cntl: None },
            code,
        })
    }

    /// [`Case::vertex`]'s translation, its parameters at their own rows and its fetch reading [`draw::fetch_layout`]
    /// matched to the signature a compiler gives it (`POSITION0`, then `TEXCOORD<k>`).
    pub fn translate_vertex(&self) -> Option<Result<Translated, String>> {
        let vs = self.vertex()?;
        let StageIo::Vs { inputs, outputs, .. } = &vs.io else { unreachable!("a vertex program") };
        let element = |name: &str, index: u32, register: u32| crate::container::signature::Element {
            stream: 0,
            name: name.into(),
            semantic_index: index,
            system_value: 0,
            component_type: 3,
            register,
            mask: 0xF,
            rw_mask: 0xF,
            min_precision: 0,
        };
        let elements = (0..inputs.len() as u32).map(|k| if k == 0 { element("POSITION", 0, 0) } else { element("TEXCOORD", k - 1, k) });
        let signature = crate::container::Signature { elements: elements.collect() };
        let fetched = self.pixel.as_ref().is_some_and(|px| px.fetched);
        let layout = if fetched { draw::fetch_layout(outputs.len()) } else { Vec::new() };
        Some(crate::translate::attributes(&signature, inputs, &layout).and_then(|attributes| {
            let params: Vec<(u8, u8)> = outputs.iter().map(|o| (o.param, o.row)).collect();
            crate::translate::translate_vertex(&vs, &params, &attributes).map_err(|e| e.to_string())
        }))
    }

    /// The V#s of the vertex buffers [`Case::vertex`]'s fetch reads, one per input-assembler slot.
    pub fn vertex_buffers(&self) -> Vec<[u32; 4]> {
        match &self.pixel {
            Some(px) if px.fetched => draw::fetch_buffers(&px.attributes).into_iter().map(|b| b.v).collect(),
            _ => Vec::new(),
        }
    }

    pub fn layout(&self) -> Option<Layout> {
        let program = Program::build(&self.code, self.stage(), self.wave).ok()?;
        Some(match (self.stage(), self.wave) {
            (HwStage::Ps, Wave::W64) => Layout::Lower,
            (HwStage::Ps, _) => Layout::Wave32,
            _ => layout(&program),
        })
    }

    /// What `b0` holds: the user data, then [`CODE_ADDRESS`] at `crate::binding::CODE_ADDRESS_DWORD`.
    pub fn b0(&self) -> Vec<u32> {
        let mut b0 = self.user_data.clone();
        b0.resize(crate::binding::CODE_ADDRESS_DWORD as usize, 0);
        b0.extend([CODE_ADDRESS as u32, (CODE_ADDRESS >> 32) as u32]);
        b0
    }

    /// The bytes of the dump: one dword per register per thread.
    pub fn out_bytes(&self) -> usize {
        (self.groups * self.threads) as usize * self.dump.len() * 4
    }

    /// The reference's dump (`None` for registers a thread never wrote) and title memory after the dispatch; a pixel
    /// case's seeded VGPRs are 0.
    pub fn reference(&self) -> Result<reference::Ran, String> {
        self.reference_after(None)
    }

    /// [`Case::reference`], a pixel case's seeded VGPRs taken from `got`, the host's dump.
    fn reference_after(&self, got: Option<&[u32]>) -> Result<reference::Ran, String> {
        reference::run(&reference::Dispatch {
            code: &self.code,
            wave: self.wave,
            pixel: self.pixel.as_ref(),
            got,
            threads: self.threads,
            groups: self.groups,
            user_data: &self.user_data,
            dump: &self.dump,
            memory: &self.memory,
            lds_bytes: LDS_BYTES,
        })
    }

    /// Where the program can end early, in order: the end of each instruction whose prefix, ended there, still goes
    /// into blocks (no branch leaves it), with that instruction's text.
    pub fn cuts(&self) -> Vec<(usize, String)> {
        let mut out = Vec::new();
        let mut at = 0;
        while let Ok(inst) = crate::isa::decode(&self.code, at) {
            at += inst.words as usize;
            if at >= self.code.len() {
                break;
            }
            if self.prefix(at).layout().is_some() {
                out.push((at, inst.to_string()));
            }
        }
        out
    }

    /// The program's first `words` dwords, ended with `s_endpgm`.
    pub fn prefix(&self, words: usize) -> Case {
        let mut code = self.code[..words].to_vec();
        code.extend(Inst { op: op("s_endpgm"), words: 0, fields: Fields::Sopp { simm16: 0 } }.encode());
        Case { name: format!("{}@{words}", self.name), code, ..self.clone() }
    }

    /// The render targets a pixel case draws to: as many colour targets as the highest it exports to needs, and
    /// whether it exports depth.
    pub fn targets(&self) -> (u32, bool) {
        let (mut colour, mut depth) = (0, false);
        let mut at = 0;
        while let Ok(inst) = crate::isa::decode(&self.code, at) {
            at += inst.words as usize;
            if let Fields::Exp(e) = inst.fields {
                match e.target {
                    0..8 => colour = colour.max(u32::from(e.target) + 1),
                    8 => depth = true,
                    _ => {}
                }
            }
        }
        (colour, depth)
    }

    /// Compares a dump and a pixel case's render targets ([`Case::targets`], each colour target's pixels as four
    /// floats, then depth's as one) against the reference's, naming the first few registers or pixels that differ;
    /// registers a thread never wrote, and components a kept pixel never exported, are left out.
    pub fn check(&self, got: &[u32], memory: &[Vec<u8>], targets: &[Vec<u32>]) -> Result<(), String> {
        let reference::Ran { dump: want, memory: want_memory, pixels } = self.reference_after(Some(got))?;
        self.check_targets(targets, &pixels)?;
        for (((at, _), got), want) in self.memory.iter().zip(memory).zip(&want_memory) {
            if let Some(k) = (0..want.len()).find(|&k| got.get(k) != want.get(k)) {
                return Err(format!(
                    "{}: title memory at {:#x}: {:#04x?}, expected {:#04x?}",
                    self.name,
                    at + k as u64,
                    got.get(k),
                    want[k]
                ));
            }
        }
        if got.len() < want.len() {
            return Err(format!("{}: {} dwords back, {} expected", self.name, got.len(), want.len()));
        }
        let per = self.dump.len();
        let same = |k: usize, a: u32, b: Option<u32>| {
            let Some(b) = b else { return true };
            if a == b {
                return true;
            }
            let (x, y) = (f32::from_bits(a), f32::from_bits(b));
            self.floats[k] && ((x == 0.0 && y == 0.0) || (x.is_nan() && y.is_nan()))
        };
        let bad: Vec<String> = (0..want.len())
            .filter(|&i| !same(i % per, got[i], want[i]))
            .take(8)
            .map(|i| {
                let t = i / per;
                format!(
                    "thread {} group {} {:?}: {:#010x}, expected {:#010x}",
                    t % self.threads as usize,
                    t / self.threads as usize,
                    self.dump[i % per],
                    got[i],
                    want[i].unwrap_or(0)
                )
            })
            .collect();
        if bad.is_empty() { Ok(()) } else { Err(format!("{}:\n  {}", self.name, bad.join("\n  "))) }
    }

    /// A pixel case's render targets against its pixels' exports: a pixel that isn't kept leaves the clear values,
    /// and depth is clamped to the viewport's range.
    fn check_targets(&self, targets: &[Vec<u32>], pixels: &[reference::Exported]) -> Result<(), String> {
        let (colour, depth) = self.targets();
        let expected = colour as usize + usize::from(depth);
        if targets.len() != expected {
            return Err(format!("{}: {} render targets back, {expected} expected", self.name, targets.len()));
        }
        let mut bad = Vec::new();
        for (t, e) in pixels.iter().enumerate() {
            let mut compare = |what: String, got: Option<&u32>, want: Option<f32>| {
                let Some(want) = want else { return };
                let got = got.map(|&g| f32::from_bits(g));
                let same = got.is_some_and(|g| g.to_bits() == want.to_bits() || g == want || (g.is_nan() && want.is_nan()));
                if !same {
                    bad.push(format!("pixel {t} {what}: {got:?}, expected {want:?} ({})", if e.kept { "kept" } else { "discarded" }));
                }
            };
            for (k, (target, values)) in targets.iter().zip(&e.values).take(colour as usize).enumerate() {
                for (c, value) in values.iter().enumerate() {
                    let want = if e.kept { value.map(f32::from_bits) } else { Some(draw::CLEAR_COLOUR) };
                    compare(format!("mrt{k}.{}", b"xyzw"[c] as char), target.get(t * 4 + c), want);
                }
            }
            if depth {
                let want = if e.kept { e.values[8][0].map(|v| f32::from_bits(v).clamp(0.0, 1.0)) } else { Some(draw::CLEAR_DEPTH) };
                compare("depth".into(), targets[colour as usize].get(t), want);
            }
        }
        bad.truncate(8);
        if bad.is_empty() { Ok(()) } else { Err(format!("{}:\n  {}", self.name, bad.join("\n  "))) }
    }

    /// A pixel case's system values against what the triangle gives each pixel: the barycentrics at its centre, to
    /// 1e-4 (the perspective-correct ones only with `perspective`), its fixed-point position, clip-space W to 1e-4,
    /// the front face and the line stipple and ancillary words, as [`Pixels`] says.
    pub fn check_inputs(&self, got: &[u32], perspective: bool) -> Result<(), String> {
        let Some(px) = &self.pixel else { return Ok(()) };
        let per = self.dump.len();
        let vgpr_of = |bit: u32| {
            (px.input_addr & (1 << bit) != 0).then(|| {
                (0..bit)
                    .filter(|b| px.input_addr & (1 << b) != 0)
                    .map(|b| [2u8, 2, 2, 3, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1][b as usize])
                    .sum::<u8>()
            })
        };
        if let Some(fixed) = vgpr_of(15)
            && let Some(slot) = self.dump.iter().position(|&o| o == Operand::Vgpr(fixed))
        {
            for t in 0..self.threads {
                let v = got[t as usize * per + slot];
                if v != t {
                    return Err(format!("{}: pixel {t}: POS_FIXED_PT v{fixed} is {v:#x}", self.name));
                }
            }
        }
        let sets = [(1, true), (5, false)].into_iter().filter(|&(bit, p)| px.input_addr & (1 << bit) != 0 && (perspective || !p));
        let mut vgpr = 0u8;
        let mut at = Vec::new();
        for (bit, count) in [2u8, 2, 2, 3, 2, 2, 2].iter().enumerate() {
            if px.input_addr & (1 << bit) != 0 {
                at.push((bit, vgpr));
                vgpr += count;
            }
        }
        for (bit, perspective) in sets {
            let first = at.iter().find(|(b, _)| *b == bit).map(|&(_, v)| v).unwrap_or(0);
            for t in 0..self.threads {
                let want = draw::barycentrics([t as f32 + 0.5, 0.5], [crate::translate::PIXEL_DUMP_WIDTH, 1], perspective);
                for k in 0..2 {
                    let Some(slot) = self.dump.iter().position(|&o| o == Operand::Vgpr(first + k)) else { continue };
                    let v = f32::from_bits(got[t as usize * per + slot]);
                    if (v - want[1 + usize::from(k)]).abs() > 1e-4 {
                        let row: Vec<f32> = (0..vgpr)
                            .filter_map(|n| self.dump.iter().position(|&o| o == Operand::Vgpr(n)))
                            .map(|slot| f32::from_bits(got[t as usize * per + slot]))
                            .collect();
                        let size = [crate::translate::PIXEL_DUMP_WIDTH, 1];
                        let at = [t as f32 + 0.5, 0.5];
                        return Err(format!(
                            "{}: pixel {t}: barycentric v{} is {v}, expected {}; the pixel's barycentric VGPRs {row:?}, \
                             the triangle's perspective {:?} and linear {:?}",
                            self.name,
                            first + k,
                            want[1 + usize::from(k)],
                            draw::barycentrics(at, size, true),
                            draw::barycentrics(at, size, false),
                        ));
                    }
                }
            }
        }
        for t in 0..self.threads {
            let screen = draw::barycentrics([t as f32 + 0.5, 0.5], [crate::translate::PIXEL_DUMP_WIDTH, 1], false);
            let w = 1.0 / (0..3).map(|k| screen[k] / draw::VERTICES[k][3]).sum::<f32>();
            for (bit, name) in [(7, "LINE_STIPPLE"), (11, "POS_W_FLOAT"), (12, "FRONT_FACE"), (13, "ANCILLARY")] {
                let Some(v) = vgpr_of(bit) else { continue };
                let Some(slot) = self.dump.iter().position(|&o| o == Operand::Vgpr(v)) else { continue };
                let got = got[t as usize * per + slot];
                let ok = match bit {
                    11 => (f32::from_bits(got) - w).abs() <= 1e-4 * w.abs(),
                    12 => got == 1.0f32.to_bits(),
                    _ => got == 0,
                };
                if !ok {
                    return Err(format!("{}: pixel {t}: {name} v{v} is {got:#x} ({})", self.name, f32::from_bits(got)));
                }
            }
        }
        Ok(())
    }
}

/// The operation with this name.
pub fn op(name: &str) -> Op {
    *Op::ALL.iter().find(|o| o.name() == name).unwrap_or_else(|| panic!("no operation {name}"))
}

/// A small assembler: instructions in order, labels and branches to them.
#[derive(Clone, Default)]
pub struct Asm {
    items: Vec<Item>,
    labels: u32,
}

#[derive(Clone)]
enum Item {
    I(Inst),
    Label(u32),
    Branch(Op, u32),
}

pub type Label = u32;

impl Asm {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn inst(&mut self, op: Op, fields: Fields) {
        self.items.push(Item::I(Inst { op, words: 0, fields }));
    }

    pub fn label(&mut self) -> Label {
        self.labels += 1;
        self.labels
    }

    pub fn place(&mut self, l: Label) {
        self.items.push(Item::Label(l));
    }

    pub fn branch(&mut self, name: &str, l: Label) {
        self.items.push(Item::Branch(op(name), l));
    }

    pub fn sop1(&mut self, name: &str, sdst: Operand, src0: Operand) {
        self.inst(op(name), Fields::Sop1 { sdst, src0 });
    }

    pub fn sop2(&mut self, name: &str, sdst: Operand, src0: Operand, src1: Operand) {
        self.inst(op(name), Fields::Sop2 { sdst, src0, src1 });
    }

    pub fn sopk(&mut self, name: &str, sdst: Operand, simm16: u16) {
        self.inst(op(name), Fields::Sopk { sdst, simm16, imm32: None });
    }

    /// A scalar memory instruction: `sdata` from `sbase` (an even SGPR) at `offset` plus `soffset`.
    pub fn smem(&mut self, name: &str, sdata: u8, sbase: u8, offset: i32, soffset: Option<Operand>) {
        self.inst(op(name), Fields::Smem(crate::isa::Smem { sdata, sbase, offset, soffset, glc: false, dlc: false }));
    }

    /// A MIMG instruction of `dim` (the encoding's 0-7): `vdata` with `dmask`, addresses from `vaddr` on, the T# at
    /// `srsrc` and the S# at `ssamp`.
    #[allow(clippy::too_many_arguments)]
    pub fn image(&mut self, name: &str, vdata: u8, vaddr: u8, srsrc: u8, ssamp: u8, dmask: u8, dim: u8) {
        self.mimg(name, vdata, vaddr, srsrc, ssamp, dmask, dim, false);
    }

    /// [`Self::image`] with A16 addresses.
    #[allow(clippy::too_many_arguments)]
    pub fn image_a16(&mut self, name: &str, vdata: u8, vaddr: u8, srsrc: u8, ssamp: u8, dmask: u8, dim: u8) {
        self.mimg(name, vdata, vaddr, srsrc, ssamp, dmask, dim, true);
    }

    #[allow(clippy::too_many_arguments)]
    fn mimg(&mut self, name: &str, vdata: u8, vaddr: u8, srsrc: u8, ssamp: u8, dmask: u8, dim: u8, a16: bool) {
        let m = crate::isa::Mimg {
            dmask,
            dim,
            unorm: false,
            glc: false,
            dlc: false,
            slc: false,
            r128: false,
            tfe: false,
            lwe: false,
            a16,
            d16: false,
            vaddr: vec![vaddr],
            nsa: false,
            vdata,
            srsrc,
            ssamp,
        };
        self.inst(op(name), Fields::Mimg(m));
    }

    /// A MUBUF load: `vdata` from the V# at `srsrc`, the index in `vaddr` (`idxen`) and the offset in the VGPR after it
    /// (`offen`), plus `soffset` and `offset`.
    #[allow(clippy::too_many_arguments)]
    pub fn buffer(&mut self, name: &str, vdata: u8, vaddr: u8, srsrc: u8, soffset: Operand, offset: u16, idxen: bool, offen: bool) {
        let b = crate::isa::Buf {
            offset,
            offen,
            idxen,
            glc: false,
            dlc: false,
            slc: false,
            tfe: false,
            lds: false,
            vaddr,
            vdata,
            srsrc,
            soffset,
            format: None,
        };
        self.inst(op(name), Fields::Buf(b));
    }

    /// A GLOBAL access: results to `vdst`, data from `data`, at the address in `v[addr:addr+1]`, or in `saddr` plus
    /// `v[addr]`, plus `offset`.
    pub fn global(&mut self, name: &str, vdst: u8, data: u8, addr: u8, saddr: Option<Operand>, offset: i16) {
        let f = crate::isa::Flat { offset, dlc: false, lds: false, glc: false, slc: false, addr, data, saddr, vdst };
        self.inst(op(name), Fields::Flat(f));
    }

    /// Gives the last instruction, an MTBUF one, its format.
    pub fn format(&mut self, format: u8) {
        match self.items.last_mut() {
            Some(Item::I(Inst { fields: Fields::Buf(b), .. })) => b.format = Some(format),
            _ => panic!("a format on an instruction without one"),
        }
    }

    /// Sets GLC on the last instruction, a buffer or global access: an atomic then returns the value before it.
    pub fn glc(&mut self) {
        match self.items.last_mut() {
            Some(Item::I(Inst { fields: Fields::Buf(b), .. })) => b.glc = true,
            Some(Item::I(Inst { fields: Fields::Flat(f), .. })) => f.glc = true,
            _ => panic!("GLC on an instruction without it"),
        }
    }

    /// Sets VOP3's `opsel` and `clamp` on the last instruction, a vector operation.
    pub fn opsel(&mut self, opsel: u8, clamp: bool) {
        match self.items.last_mut() {
            Some(Item::I(Inst { fields: Fields::Valu(v), .. })) => (v.opsel, v.clamp) = (opsel, clamp),
            _ => panic!("opsel on an instruction without it"),
        }
    }

    pub fn sopc(&mut self, name: &str, src0: Operand, src1: Operand) {
        self.inst(op(name), Fields::Sopc { src0, src1 });
    }

    /// A vector operation in its own encoding (VOP1, VOP2, VOPC writing VCC or EXEC), or in VOP3 when it has no other.
    pub fn v(&mut self, name: &str, vdst: u8, src: &[Operand]) {
        let o = op(name);
        let enc = match o.format() {
            crate::isa::Format::Vop1 => ValuEnc::Vop1,
            crate::isa::Format::Vop2 => ValuEnc::Vop2,
            crate::isa::Format::Vopc => ValuEnc::Vopc,
            crate::isa::Format::Vop3p => return self.vp(name, vdst, src, 0, 7),
            _ => ValuEnc::Vop3,
        };
        self.valu(o, enc, vdst, None, src, 0, 0);
    }

    /// A VOP3P operation, each source's low and high 16 bits taken from the halves `opsel` and `opsel_hi` pick.
    pub fn vp(&mut self, name: &str, vdst: u8, src: &[Operand], opsel: u8, opsel_hi: u8) {
        let mut v = Valu { enc: Some(ValuEnc::Vop3p), vdst, opsel, opsel_hi, ..Valu::default() };
        for (i, s) in src.iter().enumerate() {
            v.src[i] = Some(*s);
        }
        self.inst(op(name), Fields::Valu(v));
    }

    /// A vector operation in VOP3, with a scalar destination for compares and carries and source modifiers.
    pub fn v3(&mut self, name: &str, vdst: u8, sdst: Option<Operand>, src: &[Operand], neg: u8, abs: u8) {
        self.valu(op(name), ValuEnc::Vop3, vdst, sdst, src, neg, abs);
    }

    #[allow(clippy::too_many_arguments)]
    fn valu(&mut self, op: Op, enc: ValuEnc, vdst: u8, sdst: Option<Operand>, src: &[Operand], neg: u8, abs: u8) {
        let mut v = Valu { enc: Some(enc), vdst, sdst, neg, abs, ..Valu::default() };
        for (i, s) in src.iter().enumerate() {
            v.src[i] = Some(*s);
        }
        if enc == ValuEnc::Vop3 && op.format() == crate::isa::Format::Vopc {
            v.vdst = sdst.map_or(106, |s| s.code() as u8);
        }
        self.inst(op, Fields::Valu(v));
    }

    /// A DS instruction: `offset` is `offset1 << 8 | offset0`, the two-address forms' two offsets.
    #[allow(clippy::too_many_arguments)]
    pub fn ds(&mut self, name: &str, vdst: u8, addr: u8, data0: u8, data1: u8, offset: u16) {
        let ds = crate::isa::Ds { offset0: offset as u8, offset1: (offset >> 8) as u8, gds: false, addr, data0, data1, vdst };
        self.inst(op(name), Fields::Ds(ds));
    }

    pub fn barrier(&mut self) {
        self.inst(op("s_barrier"), Fields::Sopp { simm16: 0 });
    }

    /// A VOP1, VOP2 or VOPC operation with SDWA selections; a compare writes `sdst` (VCC without one).
    pub fn sdwa(&mut self, name: &str, vdst: u8, sdst: Option<Operand>, src: &[Operand], sdwa: crate::isa::Sdwa) {
        let o = op(name);
        let enc = match o.format() {
            crate::isa::Format::Vop1 => ValuEnc::Vop1,
            crate::isa::Format::Vop2 => ValuEnc::Vop2,
            _ => ValuEnc::Vopc,
        };
        let mut v = Valu { enc: Some(enc), vdst, sdst, sdwa: Some(sdwa), ..Valu::default() };
        if enc == ValuEnc::Vopc && sdst.is_none() {
            v.sdst = Some(Operand::VccLo);
        }
        for (i, s) in src.iter().enumerate() {
            v.src[i] = Some(*s);
        }
        self.inst(o, Fields::Valu(v));
    }

    /// A VOP1, VOP2 or VOPC operation whose source 0 is read through `dpp` (a compare into VCC, `v_cmpx` into EXEC).
    pub fn dpp(&mut self, name: &str, vdst: u8, src: &[Operand], dpp: crate::isa::Dpp) {
        let o = op(name);
        let (enc, sdst) = match o.format() {
            crate::isa::Format::Vop1 => (ValuEnc::Vop1, None),
            crate::isa::Format::Vopc => (ValuEnc::Vopc, Some(if name.starts_with("v_cmpx") { Operand::ExecLo } else { Operand::VccLo })),
            _ => (ValuEnc::Vop2, None),
        };
        let mut v = Valu { enc: Some(enc), vdst, sdst, dpp: Some(dpp), ..Valu::default() };
        for (i, s) in src.iter().enumerate() {
            v.src[i] = Some(*s);
        }
        self.inst(o, Fields::Valu(v));
    }

    /// The program, ended with `s_endpgm`.
    pub fn finish(mut self) -> Vec<u32> {
        self.inst(op("s_endpgm"), Fields::Sopp { simm16: 0 });
        let mut at = std::collections::HashMap::new();
        let mut pos = 0i64;
        for item in &self.items {
            match item {
                Item::I(i) => pos += i.encode().len() as i64,
                Item::Label(l) => {
                    at.insert(*l, pos);
                }
                Item::Branch(..) => pos += 1,
            }
        }
        let mut out = Vec::new();
        for item in self.items {
            match item {
                Item::I(i) => out.extend(i.encode()),
                Item::Label(_) => {}
                Item::Branch(op, l) => {
                    let simm16 = (at[&l] - out.len() as i64 - 1) as i16 as u16;
                    out.extend(Inst { op, words: 0, fields: Fields::Sopp { simm16 } }.encode());
                }
            }
        }
        out
    }
}

/// The container a title would hand to compute pipeline creation for `native`: a `DXIL` part whose bitcode is the
/// stub the console's compiler leaves, and whose `XDAT` index holds the program as a native blob, its root layout
/// included. Compute programs only.
pub fn container(native: &NativeProgram) -> Vec<u8> {
    use crate::container::build::dxbc;
    use crate::container::native::{RootType, build as blob};
    use crate::container::program::build as program;

    let StageIo::Cs(io) = native.io else { panic!("container() writes compute programs") };
    let mut stage = blob::Stage::new(HwStage::Cs, &native.code);
    stage.wave32 = native.wave == Wave::W32;
    stage.vgprs = u32::from(native.vgprs);
    stage.sgprs = u32::from(native.sgprs);
    stage.layout = native
        .layout
        .iter()
        .map(|p| {
            let root: u32 = match p.root {
                RootType::Constants => 0,
                RootType::Descriptor => 1,
                RootType::Table => 3,
                RootType::StaticSampler => 4,
                RootType::ResourceHeap => 5,
                RootType::SamplerHeap => 6,
                RootType::VertexBuffers | RootType::BaseVertex | RootType::StartInstance => {
                    panic!("the driver's SGPRs have no container form")
                }
                RootType::Other(n) => n,
            };
            let mut e = [0u8; 20];
            for (k, v) in [root, p.table_offset_dwords, p.sgprs, p.base_register].into_iter().enumerate() {
                e[4 * k..4 * k + 4].copy_from_slice(&v.to_le_bytes());
            }
            e[16] = p.user_data;
            e[17] = p.slot;
            e
        })
        .collect();
    for (k, v) in [io.rsrc2, io.threads[0], io.threads[1], io.threads[2]].into_iter().enumerate() {
        stage.data[0x24 + 4 * k..0x28 + 4 * k].copy_from_slice(&v.to_le_bytes());
    }
    let part = program::part(5, (6, 6), &program::bitcode(16), &[(IndexEntry::NATIVE, &blob::fssm_blob(&[stage]))]);
    dxbc(&[(b"DXIL", &part)])
}

/// Every case the dispatch tests run: the hand-written ones, then generated programs of each kind in each wave size,
/// some with a partial last wave.
pub fn suite() -> Vec<Case> {
    let mut out = cases();
    out.extend(interpolation());
    out.extend(system_values());
    out.extend(dpp_cases());
    out.extend(sdwa_cases());
    out.extend(shift64_cases());
    out.extend(bit_scan_cases());
    out.extend(cube_cases());
    out.extend(perm_cases());
    out.extend(relative_cases());
    out.extend(resinfo_cases());
    out.extend(permlane_cases());
    out.extend(exports());
    out.extend(compressed_exports());
    for seed in 0..24u64 {
        let pick = |sizes: &[u32]| sizes[seed as usize % sizes.len()];
        out.push(generate::lane_local(seed, Wave::W32, pick(&[64, 40])));
        out.push(generate::lane_local(seed, Wave::W64, pick(&[128, 96])));
        out.push(generate::any(seed, Wave::W32, pick(&[64, 40, 96])));
        out.push(generate::any(seed, Wave::W64, pick(&[128, 40, 96])));
        if seed < 8 {
            out.push(generate::pixel(seed, Wave::W32, crate::translate::PIXEL_DUMP_WIDTH));
            out.push(generate::pixel(seed, Wave::W64, crate::translate::PIXEL_DUMP_WIDTH));
        }
    }
    out
}

/// Two ranges of title memory: one across a 64 KiB page boundary above 4 GiB, one across the 4 GiB boundary.
pub const RANGE_PAGE: u64 = 0x1_0000_FFC0;
pub const RANGE_4G: u64 = 0xFFFF_FFE0;

/// Where `b0` says every case's code is (`crate::binding::CODE_ADDRESS_DWORD`), just under a 4 GiB boundary so that
/// addresses past the code carry into the high half.
pub const CODE_ADDRESS: u64 = 0x2_FFFF_FFE0;

/// Where the generated programs store: each thread its own 16 bytes.
pub const RANGE_STORE: u64 = 0x2_0000_0000;

fn fill(n: u32, tag: u32) -> Vec<u8> {
    (0..n).flat_map(|j| (tag + j).to_le_bytes()).collect()
}

fn ranges() -> Vec<(u64, Vec<u8>)> {
    vec![(RANGE_PAGE, fill(64, 0xA000_0000)), (RANGE_4G, fill(16, 0xB000_0000))]
}

/// Scalar loads: every width, across a page and across 4 GiB, an SGPR offset, unmapped and past-2^47 addresses read 0,
/// buffer loads bounded by their V#'s range with and without a stride.
fn memory_cases() -> Vec<Case> {
    use Operand::*;
    let s = Sgpr;
    let mut a = Asm::new();
    a.smem("s_load_dwordx16", 8, 0, 0x20, None);
    a.smem("s_load_dwordx4", 24, 2, 0x10, None);
    a.sopk("s_movk_i32", s(29), 0x40);
    a.smem("s_load_dword", 28, 0, -4, Some(s(29)));
    a.sop1("s_mov_b32", s(32), Int(0));
    a.sop1("s_mov_b32", s(33), Int(16));
    a.smem("s_load_dwordx2", 60, 32, 0, None);
    a.sop1("s_mov_b32", s(34), Int(0));
    a.sop1("s_mov_b32", s(35), Literal(0x8000));
    a.smem("s_load_dwordx2", 62, 34, 0, None);
    a.sop1("s_mov_b32", s(36), s(0));
    a.sop1("s_mov_b32", s(37), s(1));
    a.sopk("s_movk_i32", s(38), 0x28);
    a.sop1("s_mov_b32", s(39), Int(0));
    a.smem("s_buffer_load_dwordx8", 40, 36, 0x10, None);
    a.sopk("s_movk_i32", s(49), 0x24);
    a.smem("s_buffer_load_dword", 48, 36, 0, Some(s(49)));
    a.sop1("s_mov_b32", s(52), s(0));
    a.sop2("s_or_b32", s(53), s(1), Literal(8 << 16));
    a.sop1("s_mov_b32", s(54), Int(3));
    a.sop1("s_mov_b32", s(55), Int(0));
    a.smem("s_buffer_load_dwordx4", 56, 52, 0x10, None);
    let code = a.finish();
    let dump: Vec<Operand> = (8..29).chain(40..49).chain(56..64).map(s).collect();
    let user_data = vec![RANGE_PAGE as u32, (RANGE_PAGE >> 32) as u32, RANGE_4G as u32, (RANGE_4G >> 32) as u32];
    [(Wave::W32, 64), (Wave::W64, 128)]
        .into_iter()
        .map(|(wave, threads)| Case {
            pixel: None,
            name: format!("scalar-loads-{}", if wave == Wave::W64 { 64 } else { 32 }),
            code: code.clone(),
            wave,
            threads,
            groups: 1,
            user_data: user_data.clone(),
            floats: vec![false; dump.len()],
            dump: dump.clone(),
            memory: ranges(),
            images: Vec::new(),
        })
        .chain([mask_offsets()])
        .chain(group_info_cases())
        .chain(vector_load_cases())
        .chain(store_cases())
        .chain(sub_dword_cases())
        .chain(float_atomic_cases())
        .chain(lds_cases())
        .chain(counter_cases())
        .chain(lane_permute_cases())
        .chain(dot_cases())
        .chain(int16_cases())
        .chain(clamped_int_cases())
        .chain(pack16_cases())
        .chain(f16_cases())
        .chain(f16_transcendental_cases())
        .chain(packed_cases())
        .chain(rounding_cases())
        .chain(format_cases())
        .collect()
}

/// Vector loads, per lane: buffer loads through a V# of each OOB_SELECT (raw, structured, structured with offset,
/// unchecked) with VGPR, SGPR and immediate offsets, global loads from a VGPR pair and from an SGPR pair plus a VGPR, all
/// across the page boundary and past the ranges, and one load under a partial EXEC.
fn vector_load_cases() -> Vec<Case> {
    use Operand::*;
    let (s, v) = (Sgpr, Vgpr);
    let mut a = Asm::new();
    let vsharp = |a: &mut Asm, at: u8, stride: u32, records: u32, oob: u32| {
        a.sop1("s_mov_b32", s(at), s(0));
        a.sop2("s_or_b32", s(at + 1), s(1), Literal(stride << 16));
        a.sop1("s_mov_b32", s(at + 2), Literal(records));
        a.sop1("s_mov_b32", s(at + 3), Literal(oob << 28));
    };
    vsharp(&mut a, 8, 0, 200, 3);
    vsharp(&mut a, 12, 12, 15, 1);
    vsharp(&mut a, 16, 8, 20, 0);
    vsharp(&mut a, 20, 0, 0, 2);
    vsharp(&mut a, 24, 0, 1, 2);
    vsharp(&mut a, 32, 16, 16, 3);
    vsharp(&mut a, 36, 0, 16, 3);
    a.sopk("s_movk_i32", s(28), 8);
    a.v("v_lshlrev_b32", 1, &[Int(2), v(0)]);
    a.v("v_mov_b32", 2, &[v(0)]);
    a.v("v_and_b32", 3, &[Int(3), v(0)]);
    a.v("v_lshlrev_b32", 3, &[Int(2), v(3)]);
    a.v("v_lshlrev_b32", 6, &[Int(3), v(0)]);
    a.v("v_add_nc_u32", 4, &[s(0), v(6)]);
    a.v("v_mov_b32", 5, &[s(1)]);
    a.buffer("buffer_load_dword", 10, 1, 8, Null, 0, false, true);
    a.buffer("buffer_load_dwordx4", 11, 1, 8, s(28), 4, false, true);
    a.buffer("buffer_load_dwordx3", 15, 0, 12, Null, 0, true, false);
    a.buffer("buffer_load_dwordx2", 18, 2, 16, Null, 0, true, true);
    a.buffer("buffer_load_dword", 20, 1, 20, Null, 0, false, true);
    a.buffer("buffer_load_dwordx2", 21, 1, 24, s(28), 0, false, true);
    a.global("global_load_dwordx2", 23, 0, 1, Some(s(2)), -8);
    a.global("global_load_dwordx4", 25, 0, 4, None, 16);
    a.global("global_load_dword", 29, 0, 1, Some(s(0)), 0x7FC);
    a.buffer("buffer_load_dword", 31, 2, 32, Null, 0, true, false);
    a.buffer("buffer_load_dword", 32, 1, 36, s(28), 0, false, true);
    a.v("v_mov_b32", 30, &[Int(7)]);
    a.sop1("s_mov_b32", ExecLo, Literal(0x5555_5555));
    a.global("global_load_dword", 30, 0, 1, Some(s(0)), 0);
    let code = a.finish();
    let dump: Vec<Operand> = (10..33).map(v).collect();
    let user_data = vec![RANGE_PAGE as u32, (RANGE_PAGE >> 32) as u32, RANGE_4G as u32, (RANGE_4G >> 32) as u32];
    [(Wave::W32, 64), (Wave::W64, 128)]
        .into_iter()
        .map(|(wave, threads)| Case {
            pixel: None,
            name: format!("vector-loads-{}", if wave == Wave::W64 { 64 } else { 32 }),
            code: code.clone(),
            wave,
            threads,
            groups: 2,
            user_data: user_data.clone(),
            floats: vec![false; dump.len()],
            dump: dump.clone(),
            memory: ranges(),
            images: Vec::new(),
        })
        .collect()
}

/// Stores and atomics, a thread each to its own dwords but for atomics that don't depend on the order: dword stores
/// of each width across a page and across 4 GiB, a load after a store, stores dropped past a V#'s range, atomics with
/// and without GLC, and one compare-swap that only half the lanes win.
fn store_cases() -> Vec<Case> {
    use Operand::*;
    let (s, v) = (Sgpr, Vgpr);
    let mut a = Asm::new();
    let vsharp = |a: &mut Asm, at: u8, records: u32| {
        a.sop1("s_mov_b32", s(at), s(0));
        a.sop1("s_mov_b32", s(at + 1), s(1));
        a.sop1("s_mov_b32", s(at + 2), Literal(records));
        a.sop1("s_mov_b32", s(at + 3), Literal(3 << 28));
    };
    vsharp(&mut a, 8, 2048);
    vsharp(&mut a, 12, 1304);
    a.v("v_lshlrev_b32", 1, &[Int(2), v(0)]);
    a.v("v_mul_lo_u32", 2, &[v(0), Int(3)]);
    a.v("v_add_nc_u32", 2, &[Int(1), v(2)]);
    a.buffer("buffer_store_dword", 2, 1, 8, Null, 0, false, true);
    a.buffer("buffer_load_dword", 20, 1, 8, Null, 0, false, true);
    a.v("v_lshlrev_b32", 4, &[Int(3), v(0)]);
    a.v("v_not_b32", 3, &[v(0)]);
    a.buffer("buffer_store_dwordx2", 2, 4, 8, Null, 256, false, true);
    a.v("v_mul_lo_u32", 16, &[v(0), Literal(0x0101_0101)]);
    a.buffer("buffer_atomic_umin", 16, 1, 8, Null, 768, false, true);
    a.glc();
    a.v("v_add_nc_u32", 17, &[Int(7), v(0)]);
    a.v("v_and_b32", 19, &[Int(1), v(0)]);
    a.v("v_xor_b32", 19, &[Int(1), v(19)]);
    a.v("v_add_nc_u32", 18, &[Literal(0xA000_0100), v(0)]);
    a.v("v_xor_b32", 18, &[v(18), v(19)]);
    a.v("v_add_nc_u32", 21, &[Literal(1024), v(1)]);
    a.global("global_atomic_cmpswap", 17, 17, 21, Some(s(0)), 0);
    a.glc();
    a.v("v_add_nc_u32", 15, &[Int(1), v(0)]);
    a.v("v_mov_b32", 14, &[Literal(1280)]);
    a.buffer("buffer_atomic_add", 15, 14, 8, Null, 0, false, true);
    a.buffer("buffer_store_dword", 2, 1, 12, Null, 1296, false, true);
    a.v("v_mov_b32", 22, &[Int(1)]);
    a.v("v_mov_b32", 23, &[Literal(1600)]);
    a.global("global_atomic_sub", 0, 22, 23, Some(s(0)), 0);
    a.sop1("s_mov_b64", s(24), ExecLo);
    a.sop1("s_mov_b64", ExecLo, Int(15));
    a.v("v_lshlrev_b32", 9, &[Int(4), v(0)]);
    a.v("v_mov_b32", 10, &[v(0)]);
    a.v("v_add_nc_u32", 11, &[Literal(100), v(0)]);
    a.v("v_mov_b32", 12, &[Literal(0xDEAD_BEEF)]);
    a.v("v_not_b32", 13, &[v(0)]);
    a.global("global_store_dwordx4", 0, 10, 9, Some(s(2)), 0);
    a.sop1("s_mov_b64", ExecLo, s(24));
    let code = a.finish();
    let dump: Vec<Operand> = [16, 17, 20].into_iter().map(v).collect();
    let user_data = vec![RANGE_PAGE as u32, (RANGE_PAGE >> 32) as u32, RANGE_4G as u32, (RANGE_4G >> 32) as u32];
    [Wave::W32, Wave::W64]
        .into_iter()
        .map(|wave| Case {
            pixel: None,
            name: format!("stores-{}", if wave == Wave::W64 { 64 } else { 32 }),
            code: code.clone(),
            wave,
            threads: 64,
            groups: 1,
            user_data: user_data.clone(),
            floats: vec![false; dump.len()],
            dump: dump.clone(),
            memory: vec![(RANGE_PAGE, fill(512, 0xA000_0000)), (RANGE_4G, fill(16, 0xB000_0000))],
            images: Vec::new(),
        })
        .collect()
}

/// Byte and short loads and stores, each thread 3 bytes on from the last so that every alignment comes up, shorts cross
/// dwords and the 64 KiB page boundary in the range: global loads of each kind, the D16 ones into VGPRs holding other
/// data, buffer loads past a raw V#'s range (a short half in it included), and stores of each kind into dwords other
/// lanes write too, one through a V# whose range ends inside a short, one under an EXEC with gaps.
fn sub_dword_cases() -> Vec<Case> {
    use Operand::*;
    let (s, v) = (Sgpr, Vgpr);
    let mut a = Asm::new();
    a.sop1("s_mov_b32", s(8), s(0));
    a.sop1("s_mov_b32", s(9), s(1));
    a.sop1("s_mov_b32", s(10), Literal(100));
    a.sop1("s_mov_b32", s(11), Literal(3 << 28));
    a.v("v_mul_lo_u32", 1, &[v(0), Int(3)]);
    a.v("v_mul_lo_u32", 2, &[v(0), Literal(0x0003_0507)]);
    a.v("v_add_nc_u32", 2, &[Literal(0x8642_1357), v(2)]);
    for (name, r) in [("global_load_ubyte", 10), ("global_load_sbyte", 11), ("global_load_ushort", 12), ("global_load_sshort", 13)] {
        a.global(name, r, 0, 1, Some(s(0)), 0);
    }
    let d16 = ["global_load_short_d16", "global_load_short_d16_hi", "global_load_ubyte_d16", "global_load_sbyte_d16_hi"];
    for (k, name) in d16.into_iter().enumerate() {
        let r = 14 + k as u8;
        a.v("v_mov_b32", r, &[v(2)]);
        a.global(name, r, 0, 1, Some(s(0)), 1);
    }
    a.buffer("buffer_load_ushort", 20, 1, 8, Null, 0, false, true);
    a.buffer("buffer_load_sbyte", 21, 1, 8, Null, 0, false, true);
    a.v("v_mov_b32", 22, &[v(2)]);
    a.buffer("buffer_load_short_d16_hi", 22, 1, 8, Null, 0, false, true);
    a.v("v_mov_b32", 23, &[v(2)]);
    a.buffer("buffer_load_sbyte_d16", 23, 1, 8, Null, 0, false, true);
    a.v("v_add_nc_u32", 3, &[Literal(512), v(1)]);
    a.global("global_store_short", 0, 2, 3, Some(s(0)), 0);
    a.v("v_add_nc_u32", 3, &[Literal(704), v(1)]);
    a.global("global_store_byte_d16_hi", 0, 2, 3, Some(s(0)), 0);
    a.v("v_add_nc_u32", 3, &[Literal(896), v(1)]);
    a.global("global_store_short_d16_hi", 0, 2, 3, Some(s(0)), 0);
    a.sop1("s_mov_b32", s(10), Literal(1088 + 100));
    a.v("v_add_nc_u32", 3, &[Literal(1088), v(1)]);
    a.buffer("buffer_store_short", 2, 3, 8, Null, 0, false, true);
    a.sop1("s_mov_b64", s(24), ExecLo);
    a.sop1("s_mov_b32", ExecLo, Literal(0x6DB6_DB6D));
    a.v("v_add_nc_u32", 3, &[Literal(1280), v(1)]);
    a.global("global_store_byte", 0, 2, 3, Some(s(0)), 0);
    a.sop1("s_mov_b64", ExecLo, s(24));
    let code = a.finish();
    let dump: Vec<Operand> = (10..18).chain(20..24).map(v).collect();
    let bytes: Vec<u8> = (0..1536u32).map(|i| (i * 151 + 7) as u8).collect();
    [Wave::W32, Wave::W64]
        .into_iter()
        .map(|wave| Case {
            pixel: None,
            name: format!("sub-dword-{}", wave.lanes()),
            code: code.clone(),
            wave,
            threads: 64,
            groups: 1,
            user_data: vec![RANGE_PAGE as u32, (RANGE_PAGE >> 32) as u32],
            floats: vec![false; dump.len()],
            dump: dump.clone(),
            memory: vec![(RANGE_PAGE, bytes.clone())],
            images: Vec::new(),
        })
        .collect()
}

/// The fp32 minimum and maximum atomics, each thread on its own dwords, through a global address with GLC and through
/// a V#: every pairing of signs, zeros of both signs, infinities, NaN data, which leaves memory as it is, and NaNs in
/// memory, which the data replaces. Then 32 lanes at a time on one dword holding a NaN of either sign, whose result
/// doesn't depend on their order; it is checked in memory after the dispatch, since no lane may read it back before the
/// others have run.
fn float_atomic_cases() -> Vec<Case> {
    use Operand::*;
    const AT: u64 = 0x3_0000_0000;
    let specials: [u32; 12] = [
        0x3FC0_0000,
        0xC000_0000,
        0,
        0x8000_0000,
        0x5015_02F9,
        0xC0F0_0000,
        0x3F00_0000,
        0xBE80_0000,
        0x7F80_0000,
        0xFF80_0000,
        0x7FC0_0000,
        0xFFC0_0000,
    ];
    let targets: Vec<u8> = (0..3 * 64).flat_map(|i: usize| specials[(i * 5 + i / 64 * 3) % 12].to_le_bytes()).collect();
    let data: Vec<u8> = (0..64usize).flat_map(|t| specials[(t * 7) % 12].to_le_bytes()).collect();
    let (s, v) = (Sgpr, Vgpr);
    let mut a = Asm::new();
    a.v("v_lshlrev_b32", 1, &[Int(2), v(0)]);
    a.v("v_add_nc_u32", 3, &[Literal(1024), v(1)]);
    a.global("global_load_dword", 2, 0, 3, Some(s(0)), 0);
    a.global("global_atomic_fmin", 10, 2, 1, Some(s(0)), 0);
    a.glc();
    a.v("v_add_nc_u32", 4, &[Literal(256), v(1)]);
    a.global("global_atomic_fmax", 11, 2, 4, Some(s(0)), 0);
    a.glc();
    a.sop1("s_mov_b32", s(8), s(0));
    a.sop1("s_mov_b32", s(9), s(1));
    a.sop1("s_mov_b32", s(10), Literal(2048));
    a.sop1("s_mov_b32", s(11), Literal(3 << 28));
    a.buffer("buffer_atomic_fmin", 2, 1, 8, Null, 512, false, true);
    a.global("global_load_dword", 12, 0, 1, Some(s(0)), 0);
    a.global("global_load_dword", 13, 0, 1, Some(s(0)), 256);
    a.global("global_load_dword", 14, 0, 1, Some(s(0)), 512);
    a.v("v_lshrrev_b32", 5, &[Int(5), v(0)]);
    a.v("v_lshlrev_b32", 5, &[Int(3), v(5)]);
    a.global("global_atomic_fmax", 0, 2, 5, Some(s(0)), 768);
    a.global("global_atomic_fmin", 0, 2, 5, Some(s(0)), 772);
    let code = a.finish();
    let dump = vec![v(2), v(10), v(11), v(12), v(13), v(14)];
    let mut memory = targets;
    for nan in [0x7FC0_0000u32, 0xFFC0_0000, 0xFFC0_0000, 0x7FC0_0000] {
        memory.extend(nan.to_le_bytes());
    }
    memory.resize(1024, 0);
    memory.extend(data);
    [Wave::W32, Wave::W64]
        .into_iter()
        .map(|wave| Case {
            pixel: None,
            name: format!("float-atomics-{}", wave.lanes()),
            code: code.clone(),
            wave,
            threads: 64,
            groups: 1,
            user_data: vec![AT as u32, (AT >> 32) as u32],
            floats: vec![false; dump.len()],
            dump: dump.clone(),
            memory: vec![(AT, memory.clone())],
            images: Vec::new(),
        })
        .collect()
}

/// Typed loads: every buffer format through a V#, 16 bytes a lane with the last lane's element past the range for the
/// wider formats; then DST_SEL picking channels and constants, an instruction's format over the V#'s, elements of one
/// and two bytes at their own alignment, a structured buffer by index, and records of 16-bit channels 2 bytes into a
/// dword (strides of 6 and 10).
fn format_cases() -> Vec<Case> {
    use Operand::*;
    let (s, v) = (Sgpr, Vgpr);
    let identity = 4 | 5 << 3 | 6 << 6 | 7 << 9;
    let vsharp = |a: &mut Asm, at: u8, stride: u32, records: u32, word3: u32| {
        a.sop1("s_mov_b32", s(at), s(0));
        a.sop2("s_or_b32", s(at + 1), s(1), Literal(stride << 16));
        a.sop1("s_mov_b32", s(at + 2), Literal(records));
        a.sop1("s_mov_b32", s(at + 3), Literal(word3));
    };
    let mut r = generate::Rng::new(77);
    let memory = vec![(RANGE_PAGE, (0..1024).map(|_| r.word() as u8).collect::<Vec<u8>>())];
    let user_data = vec![RANGE_PAGE as u32, (RANGE_PAGE >> 32) as u32];
    let case = |name: String, wave, code: Vec<u32>, dump: Vec<Operand>| Case {
        pixel: None,
        name,
        code,
        wave,
        threads: 64,
        groups: 1,
        user_data: user_data.clone(),
        floats: vec![false; dump.len()],
        dump,
        memory: memory.clone(),
        images: Vec::new(),
    };
    let mut out = Vec::new();
    for (part, formats) in [(0, 1..=38u32), (1, 39..=77)] {
        let mut a = Asm::new();
        a.v("v_lshlrev_b32", 1, &[Int(4), v(0)]);
        let n = formats.clone().count() as u8;
        for (k, f) in formats.enumerate() {
            vsharp(&mut a, 8, 0, 1016, f << 12 | identity | 3 << 28);
            a.buffer("buffer_load_format_xyzw", 8 + 4 * k as u8, 1, 8, Null, 0, false, true);
        }
        let code = a.finish();
        let dump: Vec<Operand> = (8..8 + 4 * n).map(v).collect();
        for wave in [Wave::W32, Wave::W64] {
            out.push(case(format!("formats-{part}-{}", if wave == Wave::W64 { 64 } else { 32 }), wave, code.clone(), dump.clone()));
        }
    }
    let mut a = Asm::new();
    a.v("v_lshlrev_b32", 1, &[Int(4), v(0)]);
    a.v("v_lshlrev_b32", 2, &[Int(1), v(0)]);
    vsharp(&mut a, 8, 0, 1016, 7 | 6 << 3 | 1 << 6 | 56 << 12 | 3 << 28);
    a.buffer("buffer_load_format_xyzw", 8, 1, 8, Null, 0, false, true);
    vsharp(&mut a, 12, 0, 1016, identity | 3 << 28);
    a.buffer("tbuffer_load_format_xy", 12, 1, 12, Null, 4, false, true);
    a.format(29);
    a.buffer("tbuffer_load_format_x", 14, 0, 12, Null, 0, false, true);
    a.format(6);
    vsharp(&mut a, 16, 0, 1016, identity | 7 << 12 | 3 << 28);
    a.buffer("buffer_load_format_x", 15, 2, 16, Null, 0, false, true);
    vsharp(&mut a, 20, 12, 50, identity | 74 << 12 | 1 << 28);
    a.buffer("buffer_load_format_xyz", 16, 0, 20, Null, 0, true, false);
    vsharp(&mut a, 24, 0, 1016, 4 | 4 << 3 | 1 << 9 | 13 << 12 | 3 << 28);
    a.buffer("buffer_load_format_xyzw", 19, 1, 24, Null, 0, false, true);
    vsharp(&mut a, 28, 6, 100, identity | 27 << 12 | 1 << 28);
    a.buffer("buffer_load_format_xy", 23, 0, 28, Null, 0, true, false);
    vsharp(&mut a, 32, 10, 90, identity | 69 << 12 | 1 << 28);
    a.buffer("buffer_load_format_xyzw", 25, 0, 32, Null, 2, true, false);
    let code = a.finish();
    let dump: Vec<Operand> = (8..29).map(v).collect();
    for wave in [Wave::W32, Wave::W64] {
        out.push(case(format!("formats-picked-{}", if wave == Wave::W64 { 64 } else { 32 }), wave, code.clone(), dump.clone()));
    }
    let vsharps: [(u32, u32, u32); 5] = [
        (0, 1016, 7 | 6 << 3 | 1 << 6 | 56 << 12 | 3 << 28),
        (0, 1016, identity | 3 << 28),
        (12, 50, identity | 74 << 12 | 1 << 28),
        (6, 100, identity | 27 << 12 | 1 << 28),
        (0, 1016, 4 | 4 << 3 | 1 << 9 | 13 << 12 | 3 << 28),
    ];
    let table: Vec<u8> = vsharps
        .iter()
        .flat_map(|&(stride, records, word3)| [RANGE_PAGE as u32, (RANGE_PAGE >> 32) as u32 | stride << 16, records, word3])
        .flat_map(u32::to_le_bytes)
        .collect();
    let mut a = Asm::new();
    a.sop1("s_mov_b32", s(2), s(0));
    a.sop1("s_mov_b32", s(3), Literal((IMAGE_TABLE >> 32) as u32));
    for k in 0..5u8 {
        a.smem("s_load_dwordx4", 8 + 4 * k, 2, 16 * i32::from(k), None);
    }
    a.inst(op("s_waitcnt"), Fields::Sopp { simm16: 0 });
    a.v("v_lshlrev_b32", 1, &[Int(4), v(0)]);
    a.buffer("buffer_load_format_xyzw", 8, 1, 8, Null, 0, false, true);
    a.buffer("tbuffer_load_format_xy", 12, 1, 12, Null, 4, false, true);
    a.format(29);
    a.buffer("buffer_load_format_xyz", 14, 0, 16, Null, 0, true, false);
    a.buffer("buffer_load_format_xy", 17, 0, 20, Null, 0, true, false);
    a.buffer("buffer_load_format_xyzw", 19, 1, 24, Null, 0, false, true);
    a.buffer("buffer_load_dword", 23, 1, 12, Null, 8, false, true);
    let code = a.finish();
    let dump: Vec<Operand> = (8..24).map(v).collect();
    let mut memory = memory.clone();
    memory.push((IMAGE_TABLE, table));
    for wave in [Wave::W32, Wave::W64] {
        out.push(Case {
            name: format!("formats-from-a-table-{}", if wave == Wave::W64 { 64 } else { 32 }),
            user_data: vec![IMAGE_TABLE as u32],
            memory: memory.clone(),
            ..case(String::new(), wave, code.clone(), dump.clone())
        });
    }
    out.extend(norm_cases());
    out.extend(typed_store_cases());
    out.extend(typed_view_cases());
    out
}

/// Typed loads and stores through V#s a bind reads from a table that typed views stand for (`binding::TypedView`): by
/// index alone, in 8-, 16- and 32-bit formats of one, two and four channels, the last lanes past each V#'s records,
/// DST_SEL picking channels, constants and a missing alpha, D16 loads into VGPRs holding a marker, a range across a
/// page boundary, stores scattering channels, from halves and under a partial EXEC; and beside them V#s no view stands
/// for or no access at their place lets one: one read at a VGPR offset as well, one at an immediate offset, a raw one.
fn typed_view_cases() -> Vec<Case> {
    use Operand::*;
    let (s, v) = (Sgpr, Vgpr);
    let identity = 4 | 5 << 3 | 6 << 6 | 7 << 9;
    let mut r = generate::Rng::new(53);
    let mut memory: Vec<u8> = (0..0x2000).map(|_| r.word() as u8).collect();
    let mut floats: Vec<u32> = PACKED_FLOATS.to_vec();
    while floats.len() < 256 {
        let x = (r.word() % (1 << 24)) as f32 / (1 << 22) as f32 - 2.0;
        floats.push(x.to_bits());
    }
    memory[..0x400].copy_from_slice(&floats.iter().flat_map(|f| f.to_le_bytes()).collect::<Vec<u8>>());
    let mut halves: Vec<u16> = PACKED_HALVES.to_vec();
    while halves.len() < 256 {
        halves.push(r.word() as u16);
    }
    memory[0x1C00..0x1E00].copy_from_slice(&halves.iter().flat_map(|h| h.to_le_bytes()).collect::<Vec<u8>>());
    let case = |name: &str, wave: Wave, vsharps: &[(u32, u32, u32, u32)], body: &dyn Fn(&mut Asm), dump: Vec<Operand>| {
        let table: Vec<u8> = vsharps
            .iter()
            .flat_map(|&(at, stride, records, word3)| {
                let a = RANGE_PAGE + u64::from(at);
                [a as u32, (a >> 32) as u32 | stride << 16, records, word3]
            })
            .flat_map(u32::to_le_bytes)
            .collect();
        let mut a = Asm::new();
        a.sop1("s_mov_b32", s(2), s(0));
        a.sop1("s_mov_b32", s(3), Literal((IMAGE_TABLE >> 32) as u32));
        for k in 0..vsharps.len() as u8 {
            a.smem("s_load_dwordx4", 8 + 4 * k, 2, 16 * i32::from(k), None);
        }
        a.inst(op("s_waitcnt"), Fields::Sopp { simm16: 0 });
        a.v("v_lshlrev_b32", 1, &[Int(4), v(0)]);
        a.v("v_lshlrev_b32", 2, &[Int(3), v(0)]);
        a.sop1("s_mov_b32", s(4), Literal(RANGE_PAGE as u32));
        a.sop1("s_mov_b32", s(5), Literal((RANGE_PAGE >> 32) as u32));
        a.sop1("s_mov_b32", s(6), Literal(0x2000));
        a.sop1("s_mov_b32", s(7), Literal(identity | 3 << 28));
        body(&mut a);
        Case {
            name: format!("{name}-{}", wave.lanes()),
            code: a.finish(),
            pixel: None,
            wave,
            threads: 64,
            groups: 1,
            user_data: vec![IMAGE_TABLE as u32],
            floats: vec![false; dump.len()],
            dump,
            memory: vec![(RANGE_PAGE, memory.clone()), (IMAGE_TABLE, table)],
            images: Vec::new(),
        }
    };
    let loads = [
        (0x400, 4, 60, identity | 22 << 12),
        (0x500, 4, 50, 6 | 5 << 3 | 4 << 6 | 1 << 9 | 56 << 12 | 1 << 28),
        (0x600, 4, 64, identity | 57 << 12),
        (0, 16, 30, identity | 77 << 12 | 1 << 28),
        (0x700, 8, 40, 7 | 6 << 3 | 5 << 6 | 4 << 9 | 65 << 12),
        (0x800, 4, 64, 4 | 5 << 3 | 7 << 9 | 61 << 12),
        (0x902, 2, 50, identity | 13 << 12),
        (0x980, 2, 60, identity | 12 << 12 | 1 << 28),
    ];
    let load_body = |a: &mut Asm| {
        for r in [24, 25, 32] {
            a.v("v_add_nc_u32", r, &[Literal(0xA5A5_0000 | u32::from(r) << 8), v(0)]);
        }
        for (name, vdata, srsrc) in [
            ("buffer_load_format_xyzw", 8, 8),
            ("buffer_load_format_xyzw", 12, 12),
            ("buffer_load_format_xyzw", 16, 16),
            ("buffer_load_format_xyzw", 20, 20),
            ("buffer_load_format_d16_xyzw", 24, 24),
            ("buffer_load_format_xyzw", 26, 28),
            ("buffer_load_format_xy", 30, 32),
            ("buffer_load_format_d16_hi_x", 32, 36),
        ] {
            a.buffer(name, vdata, 0, srsrc, Null, 0, true, false);
        }
    };
    let stores = [
        (0x1000, 4, 48, 6 | 5 << 3 | 4 << 6 | 7 << 9 | 56 << 12),
        (0x1100, 16, 40, identity | 77 << 12 | 1 << 28),
        (0x1400, 2, 60, identity | 13 << 12),
        (0x1480, 4, 64, identity | 20 << 12 | 1 << 28),
        (0x1600, 4, 64, identity | 57 << 12),
        (0x1700, 8, 50, identity | 65 << 12),
        (0x1900, 4, 64, identity | 22 << 12),
        (0x1A00, 4, 60, 5 | 4 << 3 | 6 << 6 | 7 << 9 | 24 << 12 | 1 << 28),
    ];
    let store_body = |a: &mut Asm| {
        a.buffer("buffer_load_dwordx4", 4, 1, 4, Null, 0, false, true);
        a.sop1("s_mov_b32", s(40), Literal(0x1C00));
        a.buffer("buffer_load_dwordx2", 12, 2, 4, Sgpr(40), 0, false, true);
        for (name, vdata, srsrc) in [
            ("buffer_store_format_xyzw", 4, 8),
            ("buffer_store_format_xyzw", 4, 12),
            ("buffer_store_format_x", 5, 16),
            ("buffer_store_format_x", 6, 20),
            ("buffer_store_format_xy", 4, 24),
            ("buffer_store_format_d16_xyzw", 12, 28),
        ] {
            a.buffer(name, vdata, 0, srsrc, Null, 0, true, false);
        }
        a.sop1("s_mov_b64", s(42), ExecLo);
        a.sop1("s_mov_b32", ExecLo, Literal(0x5555_5555));
        a.sop1("s_mov_b32", ExecHi, Literal(0x0F0F_0F0F));
        a.buffer("buffer_store_format_x", 7, 0, 32, Null, 0, true, false);
        a.sop1("s_mov_b64", ExecLo, s(42));
        a.buffer("buffer_store_format_xy", 4, 0, 36, Null, 0, true, false);
    };
    let apart = [
        (0xA00, 4, 64, identity | 24 << 12),
        (0xB00, 8, 33, identity | 63 << 12 | 1 << 28),
        (0xC00, 2, 64, identity | 14 << 12),
        (0xC80, 2, 64, identity | 7 << 12 | 1 << 28),
        (0x400, 4, 60, identity | 22 << 12),
        (0x500, 4, 50, identity | 56 << 12 | 3 << 28),
        (0x600, 4, 64, identity | 57 << 12),
    ];
    let apart_body = |a: &mut Asm| {
        a.buffer("buffer_load_format_xy", 8, 0, 8, Null, 0, true, false);
        a.buffer("buffer_load_format_xyzw", 10, 0, 12, Null, 0, true, false);
        a.buffer("buffer_load_format_xy", 14, 0, 16, Null, 0, true, false);
        a.buffer("buffer_load_format_x", 16, 0, 20, Null, 0, true, false);
        a.buffer("buffer_load_format_x", 17, 0, 24, Null, 0, true, false);
        a.buffer("buffer_load_format_x", 18, 1, 24, Null, 0, false, true);
        a.buffer("buffer_load_format_xyzw", 19, 0, 28, Null, 0, true, false);
        a.buffer("buffer_load_format_xyzw", 23, 0, 32, Null, 4, true, false);
    };
    let mut out = Vec::new();
    for wave in [Wave::W32, Wave::W64] {
        out.push(case("typed-views-loads", wave, &loads, &load_body, (8..33).map(v).collect()));
        out.push(case("typed-views-stores", wave, &stores, &store_body, (4..8).chain(12..14).map(v).collect()));
        out.push(case("typed-views-apart", wave, &apart, &apart_body, (8..27).map(v).collect()));
    }
    out
}

/// fp32 values a typed store's packing turns on: zeros of both signs, ties of the scaled forms, the ends of each
/// range and past them, infinities, NaNs (one signalling), denormals of fp32 and of the small floats, and values just
/// under and at the largest finite half.
const PACKED_FLOATS: [u32; 34] = [
    0,
    0x8000_0000,
    0x3F00_0000,
    0x3F80_0000,
    0xBF80_0000,
    0x3FC0_0000,
    0xBFC0_0000,
    0x4020_0000,
    0x42FF_0000,
    0xC300_8000,
    0x437F_8000,
    0x477F_FF80,
    0x4788_B800,
    0xC788_B800,
    0x4E6E_6B28,
    0xCE6E_6B28,
    0x7F80_0000,
    0xFF80_0000,
    0x7FC0_0000,
    0xFFC0_0001,
    0x7F80_0001,
    0x3580_0000,
    0x3800_0000,
    0x387F_C000,
    0x477F_E000,
    0x477F_F000,
    0x477F_EFFF,
    0x3EAA_AAAB,
    0xBEAA_AAAB,
    0x3F7F_BE77,
    0x3B40_C0C1,
    0x3790_0000,
    0x0000_0001,
    0x4780_0000,
];

/// f16 values a D16 store widens: ones, infinities, NaNs (one signalling), denormals, the largest finite half and 255.
const PACKED_HALVES: [u16; 14] =
    [0x3C00, 0xBC00, 0x7C00, 0xFC00, 0x7E00, 0x7C01, 0x0001, 0x8001, 0x3800, 0x5BF8, 0x7BFF, 0x3555, 0, 0x8000];

/// Typed stores: every buffer format through a V#, from the same four channels in each lane (the values in
/// [`PACKED_FLOATS`], then random floats and random bits), 16 bytes a lane with the last lane's element past the range
/// for the wider formats; then elements of one and two bytes that share dwords with other lanes' (one across the page
/// boundary, one off a dword), a structured buffer with the instruction's format at a 2-byte alignment past its records,
/// DST_SEL scattering channels and leaving channels unwritten, fewer and more channels than the format has, D16 stores
/// of [`PACKED_HALVES`] and random halves into float, integer and scaled formats, and a store under a partial EXEC; and
/// D16 loads of float and integer formats into VGPRs holding a marker, the halves they don't write kept, past a V#'s
/// range, and with DST_SEL constants.
fn typed_store_cases() -> Vec<Case> {
    use Operand::*;
    let (s, v) = (Sgpr, Vgpr);
    let identity = 4 | 5 << 3 | 6 << 6 | 7 << 9;
    let vsharp = |a: &mut Asm, at: u8, stride: u32, records: u32, word3: u32| {
        a.sop1("s_mov_b32", s(at), s(0));
        a.sop2("s_or_b32", s(at + 1), s(1), Literal(stride << 16));
        a.sop1("s_mov_b32", s(at + 2), Literal(records));
        a.sop1("s_mov_b32", s(at + 3), Literal(word3));
    };
    let mut r = generate::Rng::new(91);
    let mut floats: Vec<u32> = PACKED_FLOATS.to_vec();
    while floats.len() < 160 {
        let x = (r.word() % (1 << 24)) as f32 / (1 << 22) as f32 - 2.0;
        floats.push(x.to_bits());
    }
    while floats.len() < 256 {
        floats.push(r.word() as u32);
    }
    let mut halves: Vec<u16> = PACKED_HALVES.to_vec();
    while halves.len() < 512 {
        halves.push(r.word() as u16);
    }
    let mut memory: Vec<u8> = (0..0x2000).map(|_| r.word() as u8).collect();
    memory[..1024].copy_from_slice(&floats.iter().flat_map(|f| f.to_le_bytes()).collect::<Vec<u8>>());
    let case = |name: String, wave, code: Vec<u32>, dump: Vec<Operand>, memory: Vec<u8>| Case {
        pixel: None,
        name,
        code,
        wave,
        threads: 64,
        groups: 1,
        user_data: vec![RANGE_PAGE as u32, (RANGE_PAGE >> 32) as u32],
        floats: vec![false; dump.len()],
        dump,
        memory: vec![(RANGE_PAGE, memory)],
        images: Vec::new(),
    };
    let mut out = Vec::new();
    for (part, formats) in [(0, 1..=38u32), (1, 39..=77)] {
        let mut a = Asm::new();
        a.v("v_lshlrev_b32", 1, &[Int(4), v(0)]);
        vsharp(&mut a, 8, 0, 1024, identity | 3 << 28);
        a.buffer("buffer_load_dwordx4", 4, 1, 8, Null, 0, false, true);
        for (k, f) in formats.enumerate() {
            let at = 1024 * (k as u32 + 1);
            a.sop1("s_mov_b32", s(10), Literal(at + 1016));
            a.sop1("s_mov_b32", s(11), Literal(f << 12 | identity | 3 << 28));
            a.sop1("s_mov_b32", s(12), Literal(at));
            a.buffer("buffer_store_format_xyzw", 4, 1, 8, Sgpr(12), 0, false, true);
        }
        let code = a.finish();
        let mut memory = memory.clone();
        memory.resize(1024 * 40, 0x5A);
        for wave in [Wave::W32, Wave::W64] {
            let name = format!("typed-stores-{part}-{}", wave.lanes());
            out.push(case(name, wave, code.clone(), (4..8).map(v).collect(), memory.clone()));
        }
    }
    memory[0x100..0x500].copy_from_slice(&floats.iter().flat_map(|f| f.to_le_bytes()).collect::<Vec<u8>>());
    memory[0xE00..0x1200].copy_from_slice(&halves.iter().flat_map(|h| h.to_le_bytes()).collect::<Vec<u8>>());
    let mut a = Asm::new();
    a.v("v_lshlrev_b32", 1, &[Int(4), v(0)]);
    vsharp(&mut a, 8, 0, 0x1200, identity | 3 << 28);
    a.buffer("buffer_load_dwordx4", 4, 1, 8, Null, 0x100, false, true);
    a.buffer("buffer_load_dwordx4", 12, 1, 8, Null, 0xE00, false, true);
    let raw = |a: &mut Asm, at: u32, records: u32, format: u32, sel: u32| {
        a.sop1("s_mov_b32", s(10), Literal(at + records));
        a.sop1("s_mov_b32", s(11), Literal(format << 12 | sel | 3 << 28));
        a.sop1("s_mov_b32", s(16), Literal(at));
    };
    let by = |a: &mut Asm, k: u32, add: u32| {
        a.v("v_mul_lo_u32", 2, &[v(0), Int(k as i8)]);
        if add != 0 {
            a.v("v_add_nc_u32", 2, &[Int(add as i8), v(2)]);
        }
    };
    by(&mut a, 1, 0);
    raw(&mut a, 0x20, 60, 1, identity);
    a.buffer("buffer_store_format_x", 4, 2, 8, Sgpr(16), 0, false, true);
    by(&mut a, 3, 1);
    raw(&mut a, 0x500, 190, 19, identity);
    a.buffer("buffer_store_format_xy", 5, 2, 8, Sgpr(16), 0, false, true);
    vsharp(&mut a, 20, 10, 50, identity | 1 << 28);
    a.sop1("s_mov_b32", s(16), Literal(0x600));
    a.buffer("tbuffer_store_format_xyzw", 4, 0, 20, Sgpr(16), 2, true, false);
    a.format(71);
    by(&mut a, 4, 0);
    raw(&mut a, 0x800, 0x100, 56, 6 | 5 << 3 | 4 << 6 | 7 << 9);
    a.buffer("buffer_store_format_xyzw", 4, 2, 8, Sgpr(16), 0, false, true);
    by(&mut a, 8, 0);
    raw(&mut a, 0x900, 0x200, 69, 4 | 1 << 3 | 5 << 9);
    a.buffer("buffer_store_format_xyzw", 4, 2, 8, Sgpr(16), 0, false, true);
    raw(&mut a, 0xB00, 0x200, 65, identity);
    a.buffer("buffer_store_format_xyz", 4, 2, 8, Sgpr(16), 0, false, true);
    raw(&mut a, 0x1200, 0x200, 65, identity);
    a.buffer("buffer_store_format_d16_xyzw", 12, 2, 8, Sgpr(16), 0, false, true);
    raw(&mut a, 0x1400, 0x200, 64, identity);
    a.buffer("buffer_store_format_d16_xy", 14, 2, 8, Sgpr(16), 0, false, true);
    by(&mut a, 4, 0);
    raw(&mut a, 0xD00, 0x100, 22, identity);
    a.buffer("buffer_store_format_xyzw", 6, 2, 8, Sgpr(16), 0, false, true);
    raw(&mut a, 0x1A00, 0x100, 0, identity);
    a.buffer("tbuffer_store_format_d16_xyzw", 12, 2, 8, Sgpr(16), 0, false, true);
    a.format(59);
    by(&mut a, 2, 0);
    raw(&mut a, 0x1600, 0x7E, 0, identity);
    a.buffer("tbuffer_store_format_d16_x", 15, 2, 8, Sgpr(16), 0, false, true);
    a.format(12);
    raw(&mut a, 0x1680, 0x80, 13, identity);
    a.buffer("buffer_store_format_d16_hi_x", 15, 2, 8, Sgpr(16), 0, false, true);
    by(&mut a, 12, 0);
    raw(&mut a, 0x1700, 0x300, 72, identity);
    a.buffer("buffer_store_format_d16_xyz", 12, 2, 8, Sgpr(16), 0, false, true);
    a.sop1("s_mov_b64", s(24), ExecLo);
    a.sop1("s_mov_b32", ExecLo, Literal(0x5555_5555));
    a.sop1("s_mov_b32", ExecHi, Literal(0x0F0F_0F0F));
    by(&mut a, 4, 0);
    raw(&mut a, 0x1B00, 0x100, 24, identity);
    a.buffer("buffer_store_format_xy", 6, 2, 8, Sgpr(16), 0, false, true);
    a.sop1("s_mov_b64", ExecLo, s(24));
    for r in 20..30 {
        a.v("v_add_nc_u32", r, &[Literal(0xA5A5_0000 | u32::from(r) << 8), v(0)]);
    }
    by(&mut a, 8, 0);
    raw(&mut a, 0x1C00, 480, 65, identity);
    a.buffer("buffer_load_format_d16_xyzw", 20, 2, 8, Sgpr(16), 0, false, true);
    by(&mut a, 4, 0);
    raw(&mut a, 0x1C00, 0x100, 61, identity);
    a.buffer("buffer_load_format_d16_xyz", 22, 2, 8, Sgpr(16), 0, false, true);
    raw(&mut a, 0x1C00, 0x100, 36, identity);
    a.buffer("buffer_load_format_d16_xy", 24, 2, 8, Sgpr(16), 0, false, true);
    raw(&mut a, 0x1C00, 0x100, 22, identity);
    a.buffer("buffer_load_format_d16_x", 25, 2, 8, Sgpr(16), 0, false, true);
    by(&mut a, 2, 0);
    raw(&mut a, 0x1C00, 0x80, 11, identity);
    a.buffer("buffer_load_format_d16_hi_x", 26, 2, 8, Sgpr(16), 0, false, true);
    by(&mut a, 16, 0);
    raw(&mut a, 0x1C00, 0x400, 0, 6 | 1 << 3 | 4 << 9);
    a.buffer("tbuffer_load_format_d16_xyzw", 27, 2, 8, Sgpr(16), 0, false, true);
    a.format(77);
    raw(&mut a, 0x1C00, 0x400, 0, 5 | 1 << 3);
    a.buffer("tbuffer_load_format_d16_xy", 29, 2, 8, Sgpr(16), 0, false, true);
    a.format(75);
    let code = a.finish();
    for wave in [Wave::W32, Wave::W64] {
        out.push(case(format!("typed-stores-picked-{}", wave.lanes()), wave, code.clone(), (20..30).map(v).collect(), memory.clone()));
    }
    out
}

/// Every 8- and 16-bit UNORM and SNORM value, and every even 10-bit one, through typed loads of 128 KiB of sequential
/// 16-bit words, four channels a thread over 256 groups: the conversion must be exact (a host's float division isn't,
/// on NVIDIA).
fn norm_cases() -> Vec<Case> {
    use Operand::*;
    let (s, v) = (Sgpr, Vgpr);
    let identity = 4 | 5 << 3 | 6 << 6 | 7 << 9;
    let bytes: Vec<u8> = (0..=u16::MAX).flat_map(u16::to_le_bytes).collect();
    let mut a = Asm::new();
    a.v("v_mov_b32", 3, &[s(2)]);
    a.v("v_lshlrev_b32", 3, &[Int(6), v(3)]);
    a.v("v_add_nc_u32", 3, &[v(3), v(0)]);
    a.v("v_lshlrev_b32", 1, &[Int(2), v(3)]);
    a.v("v_lshlrev_b32", 2, &[Int(3), v(3)]);
    let mut next = 8u8;
    // 8_8_8_8 and 10_10_10_2 over the first 64 KiB, 16_16_16_16 over all of it; UNORM, then SNORM.
    for (format, vaddr) in [(56, 1), (57, 1), (50, 1), (51, 1), (65, 2), (66, 2)] {
        a.sop1("s_mov_b32", s(8), s(0));
        a.sop1("s_mov_b32", s(9), s(1));
        a.sop1("s_mov_b32", s(10), Literal(bytes.len() as u32));
        a.sop1("s_mov_b32", s(11), Literal(format << 12 | identity | 3 << 28));
        a.buffer("buffer_load_format_xyzw", next, vaddr, 8, Null, 0, false, true);
        next += 4;
    }
    let code = a.finish();
    let dump: Vec<Operand> = (8..next).map(v).collect();
    [Wave::W32, Wave::W64]
        .into_iter()
        .map(|wave| Case {
            pixel: None,
            name: format!("norm-values-{}", if wave == Wave::W64 { 64 } else { 32 }),
            code: code.clone(),
            wave,
            threads: 64,
            groups: 256,
            user_data: vec![RANGE_PAGE as u32, (RANGE_PAGE >> 32) as u32],
            floats: vec![false; dump.len()],
            dump: dump.clone(),
            memory: vec![(RANGE_PAGE, bytes.clone())],
            images: Vec::new(),
        })
        .collect()
}

/// Every DPP16 control family and DPP8, with and without `bound_ctrl` and `fetch_inactive`, and row and bank masks,
/// under an EXEC of the lanes with `l % 3 != 1` (so some sources are inactive), over destinations that start as a
/// marker (so unwritten lanes show): in 32 lanes, 64 lanes in halves, and 64 lanes in pairs (a lane read across the
/// halves puts it there).
/// SDWA on VOP1, VOP2 and VOPC: every source selection, zero- and sign-extended, from VGPRs and an SGPR, and every
/// destination part with the rest zeroed, sign-extended or kept; a half read and written by the f16 conversions, and
/// compares into VCC and into an SGPR pair. The halves are ones every conversion holds exactly. No selection feeds an fp32 operation: a byte or word of a float's bits is
/// a denormal, which hosts flush or keep as they like.
fn sdwa_cases() -> Vec<Case> {
    use crate::isa::Sdwa;
    use Operand::*;
    let v = Vgpr;
    let sel = |src0_sel, src0_sext, src1_sel, src1_sext, dst_sel, dst_unused| Sdwa {
        dst_sel,
        dst_unused,
        src0_sel,
        src0_sext,
        src1_sel,
        src1_sext,
    };
    let src = |s0, x0| sel(s0, x0, 6, false, 6, 0);
    [Wave::W32, Wave::W64]
        .into_iter()
        .map(|wave| {
            let mut a = Asm::new();
            a.v("v_mul_lo_u32", 1, &[v(0), Literal(0x9E37_79B9)]);
            a.v("v_add_nc_u32", 2, &[Literal(7), v(0)]);
            a.v("v_mul_lo_u32", 2, &[v(2), Literal(0x85EB_CA6B)]);
            let mut dump = vec![v(1), v(2)];
            let mut floats = vec![false, false];
            let mut next = 10u8;
            let mut put = |dump: &mut Vec<Operand>, floats: &mut Vec<bool>, float| {
                let r = next;
                next += 1;
                dump.push(v(r));
                floats.push(float);
                r
            };
            for s in 0..7 {
                for sext in [false, true] {
                    let r = put(&mut dump, &mut floats, true);
                    a.sdwa("v_cvt_f32_i32", r, None, &[v(1)], src(s, sext));
                }
            }
            let r = put(&mut dump, &mut floats, true);
            a.sdwa("v_cvt_f32_u32", r, None, &[Sgpr(0)], src(1, false));
            let r = put(&mut dump, &mut floats, true);
            a.sdwa("v_cvt_f32_u32", r, None, &[v(2)], src(5, false));
            for dst_sel in 0..7 {
                for dst_unused in 0..3 {
                    let r = put(&mut dump, &mut floats, false);
                    a.v("v_mov_b32", r, &[v(2)]);
                    a.sdwa("v_add_nc_u32", r, None, &[v(1), v(2)], sel(2, true, 5, false, dst_sel, dst_unused));
                }
            }
            let r = put(&mut dump, &mut floats, false);
            a.sdwa("v_sub_nc_u32", r, None, &[Sgpr(0), v(1)], sel(0, false, 3, true, 6, 0));
            let r = put(&mut dump, &mut floats, false);
            a.v("v_mov_b32", r, &[v(1)]);
            a.sdwa("v_mov_b32", r, None, &[v(2)], sel(3, true, 6, false, 5, 1));
            a.v("v_cvt_f32_u32", 3, &[v(0)]);
            a.v("v_mul_f32", 4, &[Literal(0xBF40_0000), v(3)]);
            a.v("v_lshlrev_b32", 6, &[Int(17), v(0)]);
            a.v("v_or_b32", 6, &[v(6), v(0)]);
            a.v("v_add_nc_u32", 5, &[Literal(0x3C00_4400), v(6)]);
            for s in [4, 5] {
                let r = put(&mut dump, &mut floats, true);
                a.sdwa("v_cvt_f32_f16", r, None, &[v(5)], src(s, false));
            }
            let r = put(&mut dump, &mut floats, false);
            a.v("v_mov_b32", r, &[v(1)]);
            a.sdwa("v_cvt_f16_f32", r, None, &[v(4)], sel(6, false, 6, false, 5, 2));
            a.sdwa("v_cmp_gt_u32", 0, None, &[v(1), v(2)], sel(0, false, 1, false, 6, 0));
            let r = put(&mut dump, &mut floats, false);
            a.v3("v_cndmask_b32", r, None, &[Int(0), Int(1), VccLo], 0, 0);
            a.sdwa("v_cmp_ne_u32", 0, Some(Sgpr(20)), &[v(1), Sgpr(0)], sel(4, true, 1, false, 6, 0));
            let r = put(&mut dump, &mut floats, false);
            a.v3("v_cndmask_b32", r, None, &[Int(0), Int(1), Sgpr(20)], 0, 0);
            Case {
                pixel: None,
                name: format!("sdwa-{}", wave.lanes()),
                code: a.finish(),
                wave,
                threads: 64,
                groups: 2,
                user_data: vec![0x8A3C_F1E4],
                dump,
                floats,
                memory: Vec::new(),
                images: Vec::new(),
            }
        })
        .collect()
}

/// The 64-bit shifts by every amount (thread `t` shifts by `t`, and by `t + 64`, which wraps), of a VGPR pair, of an
/// SGPR pair, of an inline constant and of literals zero- and sign-extended.
fn shift64_cases() -> Vec<Case> {
    use Operand::*;
    let v = Vgpr;
    [Wave::W32, Wave::W64]
        .into_iter()
        .map(|wave| {
            let mut a = Asm::new();
            a.v("v_mul_lo_u32", 1, &[v(0), Literal(0x9E37_79B9)]);
            a.v("v_add_nc_u32", 2, &[Literal(7), v(0)]);
            a.v("v_mul_lo_u32", 2, &[v(2), Literal(0x85EB_CA6B)]);
            a.v("v_add_nc_u32", 3, &[Int(64), v(0)]);
            let shifts: [(&str, Operand, Operand); 8] = [
                ("v_lshlrev_b64", v(0), v(1)),
                ("v_lshrrev_b64", v(0), v(1)),
                ("v_ashrrev_i64", v(0), v(1)),
                ("v_ashrrev_i64", v(3), v(1)),
                ("v_lshrrev_b64", v(0), Sgpr(0)),
                ("v_lshrrev_b64", v(0), Int(-5)),
                ("v_lshlrev_b64", Int(4), Literal(0x8000_0001)),
                ("v_ashrrev_i64", Int(4), Literal(0x8000_0001)),
            ];
            for (k, (name, s, x)) in shifts.iter().enumerate() {
                a.v3(name, 10 + 2 * k as u8, None, &[*s, *x], 0, 0);
            }
            let dump: Vec<Operand> = (10..10 + 2 * shifts.len() as u8).map(v).collect();
            Case {
                pixel: None,
                name: format!("shift64-{}", wave.lanes()),
                code: a.finish(),
                wave,
                threads: 64,
                groups: 1,
                user_data: vec![0xF00D_CAFE, 0x8123_4567],
                floats: vec![false; dump.len()],
                dump,
                memory: Vec::new(),
                images: Vec::new(),
            }
        })
        .collect()
}

/// What the bit-scan cases scan: zero, all ones, each end and each side of the dword boundary, of either sign.
pub const BIT_SCAN_VALUES: [u64; 10] = [
    0,
    u64::MAX,
    0x8000_0000_0000_0000,
    0x0000_0001_0000_0000,
    0x0000_0000_8000_0000,
    0xFFFF_FFFF_7FFF_FFFF,
    0xFFFF_FFFE_FFFF_FFFF,
    1,
    0xFFFF_FFFF_FFFF_FFFE,
    0x7FFF_FFFF_FFFF_FFFF,
];

/// The constant sources the bit-scan cases scan after [`BIT_SCAN_VALUES`]: inline integers sign-extended, literals
/// sign-extended for `s_flbit_i32_i64` and zero-extended otherwise.
pub const BIT_SCAN_CONSTANTS: [(&str, Operand); 7] = [
    ("s_flbit_i32_i64", Operand::Int(-5)),
    ("s_flbit_i32_i64", Operand::Literal(0x4000_0000)),
    ("s_flbit_i32_i64", Operand::Literal(0x8000_0000)),
    ("s_ff0_i32_b64", Operand::Literal(0xFFFF_FFFF)),
    ("s_ff1_i32_b64", Operand::Int(-16)),
    ("s_flbit_i32_b64", Operand::Literal(0x8000_0000)),
    ("s_bitreplicate_b64_b32", Operand::Literal(0x0001_8000)),
];

/// The 64-bit scalar bit scans (`s_ff0_i32_b64`, `s_ff1_i32_b64`, `s_flbit_i32_b64`, `s_flbit_i32_i64`) and
/// `s_bitreplicate_b64_b32` of each of [`BIT_SCAN_VALUES`] in an SGPR pair (the low dword replicated), six dwords a
/// value, then each of [`BIT_SCAN_CONSTANTS`].
fn bit_scan_cases() -> Vec<Case> {
    use Operand::*;
    [Wave::W32, Wave::W64]
        .into_iter()
        .map(|wave| {
            let mut a = Asm::new();
            let mut n = 1u8;
            let mut out = |a: &mut Asm, count: u8| {
                for k in 0..count {
                    a.v("v_mov_b32", n + k, &[Sgpr(20 + k)]);
                }
                n += count;
            };
            for x in BIT_SCAN_VALUES {
                a.sop1("s_mov_b32", Sgpr(10), Literal(x as u32));
                a.sop1("s_mov_b32", Sgpr(11), Literal((x >> 32) as u32));
                for (k, name) in ["s_ff0_i32_b64", "s_ff1_i32_b64", "s_flbit_i32_b64", "s_flbit_i32_i64"].into_iter().enumerate() {
                    a.sop1(name, Sgpr(20 + k as u8), Sgpr(10));
                }
                a.sop1("s_bitreplicate_b64_b32", Sgpr(24), Sgpr(10));
                out(&mut a, 6);
            }
            for (name, x) in BIT_SCAN_CONSTANTS {
                a.sop1(name, Sgpr(20), x);
                out(&mut a, if name == "s_bitreplicate_b64_b32" { 2 } else { 1 });
            }
            let dump: Vec<Operand> = (1..n).map(Vgpr).collect();
            Case {
                pixel: None,
                name: format!("bit-scan-{}", wave.lanes()),
                code: a.finish(),
                wave,
                threads: 64,
                groups: 1,
                user_data: Vec::new(),
                floats: vec![false; dump.len()],
                dump,
                memory: Vec::new(),
                images: Vec::new(),
            }
        })
        .collect()
}

/// The sources of the `v_perm_b32` cases: `a`, `b`, a constant selector and one in an SGPR.
pub const PERM_SOURCES: [u32; 4] = [0x807F_01FE, 0x0FF0_8142, 0x0C0B_0804, 0x0705_0301];

/// `v_perm_b32` of [`PERM_SOURCES`]: by a selector per lane (thread `t`'s bytes `4t` to `4t + 3`, so every selector
/// byte comes up), by the constant one and by the one in an SGPR.
fn perm_cases() -> Vec<Case> {
    use Operand::*;
    let v = Vgpr;
    let [a_bits, b_bits, constant, scalar] = PERM_SOURCES;
    [Wave::W32, Wave::W64]
        .into_iter()
        .map(|wave| {
            let mut a = Asm::new();
            a.v("v_mov_b32", 1, &[Literal(a_bits)]);
            a.v("v_mov_b32", 2, &[Literal(b_bits)]);
            a.v3("v_mul_lo_u32", 3, None, &[Literal(0x0404_0404), v(0)], 0, 0);
            a.v("v_add_nc_u32", 3, &[Literal(0x0302_0100), v(3)]);
            a.sop1("s_mov_b32", Sgpr(4), Literal(scalar));
            a.v3("v_perm_b32", 10, None, &[v(1), v(2), v(3)], 0, 0);
            a.v3("v_perm_b32", 11, None, &[v(1), v(2), Literal(constant)], 0, 0);
            a.v3("v_perm_b32", 12, None, &[v(1), v(2), Sgpr(4)], 0, 0);
            let dump: Vec<Operand> = (10..13).map(v).collect();
            Case {
                pixel: None,
                name: format!("perm-{}", wave.lanes()),
                code: a.finish(),
                wave,
                threads: 64,
                groups: 1,
                user_data: Vec::new(),
                floats: vec![false; dump.len()],
                dump,
                memory: Vec::new(),
                images: Vec::new(),
            }
        })
        .collect()
}

/// The relative moves, `v10` to `v19` holding `16t + k` in thread `t`: `v_movrels_b32` in range and past the VGPR
/// allocation (reading v0), `v_movreld_b32` of a VGPR and of an SGPR, to v255 and past it (writing nothing), and
/// under an EXEC of every other lane, `v_movrelsd_b32` and `v_movrelsd_2_b32` (its source index M0's bits 0-9, so one
/// with bit 8 set reads past the allocation). Every destination starts as
/// `0xDEAD`.
fn relative_cases() -> Vec<Case> {
    use Operand::*;
    let v = Vgpr;
    [Wave::W32, Wave::W64]
        .into_iter()
        .map(|wave| {
            let mut a = Asm::new();
            a.v("v_lshlrev_b32", 1, &[Int(4), v(0)]);
            for k in 0..10u8 {
                a.v("v_add_nc_u32", 10 + k, &[Int(k as i8), v(1)]);
            }
            for d in [2, 3, 20, 21, 22, 23, 24, 31, 45, 55, 255] {
                a.v("v_mov_b32", d, &[Literal(0xDEAD)]);
            }
            let m0 = |a: &mut Asm, x: u32| a.sop1("s_mov_b32", M0, Literal(x));
            m0(&mut a, 3);
            a.v("v_movrels_b32", 2, &[v(10)]);
            m0(&mut a, 300);
            a.v("v_movrels_b32", 3, &[v(10)]);
            m0(&mut a, 2);
            a.v("v_movreld_b32", 20, &[v(12)]);
            a.sop1("s_mov_b32", Sgpr(5), Literal(0x1234));
            a.v("v_movreld_b32", 21, &[Sgpr(5)]);
            m0(&mut a, 234);
            a.v("v_movreld_b32", 21, &[v(15)]);
            m0(&mut a, 235);
            a.v("v_movreld_b32", 21, &[v(16)]);
            a.sop1("s_mov_b32", ExecLo, Literal(0x5555_5555));
            if wave == Wave::W64 {
                a.sop1("s_mov_b32", ExecHi, Literal(0x5555_5555));
            }
            m0(&mut a, 1);
            a.v("v_movreld_b32", 23, &[v(17)]);
            a.sop1("s_mov_b32", ExecLo, Int(-1));
            if wave == Wave::W64 {
                a.sop1("s_mov_b32", ExecHi, Int(-1));
            }
            a.v("v_movrelsd_b32", 30, &[v(10)]);
            m0(&mut a, 5 << 16 | 2);
            a.v("v_movrelsd_2_b32", 40, &[v(10)]);
            m0(&mut a, 5 << 16 | 0x102);
            a.v("v_movrelsd_2_b32", 50, &[v(10)]);
            let dump: Vec<Operand> = [2, 3, 20, 21, 22, 23, 24, 31, 45, 55, 255].into_iter().map(v).collect();
            Case {
                pixel: None,
                name: format!("relative-{}", wave.lanes()),
                code: a.finish(),
                wave,
                threads: 64,
                groups: 1,
                user_data: Vec::new(),
                floats: vec![false; dump.len()],
                dump,
                memory: Vec::new(),
                images: Vec::new(),
            }
        })
        .collect()
}

/// The T#s of the `image_get_resinfo` cases, with the MIMG dimension each is queried as: width, height, DEPTH (a 3D
/// image's depth or an array's last layer), BASE_ARRAY, BASE_LEVEL, LAST_LEVEL and TYPE. A 2D image from its second
/// level, a 3D image, a 2D array from its third layer, a 1D array, a cube, a null T# and a multisampled image.
pub const RESINFO_IMAGES: [(u8, [u32; 7]); 7] = [
    (1, [13, 7, 0, 0, 1, 3, 9]),
    (2, [9, 5, 3, 0, 0, 2, 10]),
    (5, [4, 4, 6, 2, 0, 0, 13]),
    (4, [16, 1, 3, 0, 0, 0, 12]),
    (3, [8, 8, 11, 0, 0, 0, 11]),
    (1, [0, 0, 0, 0, 0, 0, 0]),
    (6, [6, 6, 0, 0, 0, 2, 14]),
];

/// `image_get_resinfo` of each of [`RESINFO_IMAGES`] (T#s built in SGPRs, word 1 zero for the null one) at the level
/// `t & 7` in thread `t`, every channel, then the first one's width and depth alone.
fn resinfo_cases() -> Vec<Case> {
    use Operand::*;
    [Wave::W32, Wave::W64]
        .into_iter()
        .map(|wave| {
            let mut a = Asm::new();
            a.v("v_and_b32", 1, &[Int(7), Vgpr(0)]);
            let mut n = 10u8;
            for (k, (dim, [w, h, depth, base_array, base_level, last_level, kind])) in RESINFO_IMAGES.into_iter().enumerate() {
                let (w, h) = (w.saturating_sub(1), h.saturating_sub(1));
                let t = [
                    0x1000,
                    if kind == 0 { 0 } else { 56 << 20 | (w & 3) << 30 },
                    w >> 2 | h << 14,
                    4 | 5 << 3 | 6 << 6 | 7 << 9 | base_level << 12 | last_level << 16 | kind << 28,
                    depth | base_array << 16,
                    0,
                    0,
                    0,
                ];
                for (j, x) in t.into_iter().enumerate() {
                    a.sop1("s_mov_b32", Sgpr(8 + j as u8), Literal(x));
                }
                a.image("image_get_resinfo", n, 1, 8, 0, 0xF, dim);
                n += 4;
                if k == 0 {
                    a.image("image_get_resinfo", 50, 1, 8, 0, 0x5, dim);
                }
            }
            let dump: Vec<Operand> = (10..n).chain(50..52).map(Vgpr).collect();
            Case {
                pixel: None,
                name: format!("resinfo-{}", wave.lanes()),
                code: a.finish(),
                wave,
                threads: 64,
                groups: 1,
                user_data: Vec::new(),
                floats: vec![false; dump.len()],
                dump,
                memory: Vec::new(),
                images: Vec::new(),
            }
        })
        .collect()
}

/// What the cube cases take, each in every lane: (x, y, z) with each axis major, of each sign, ties (z over y over x),
/// zeros of both signs and a NaN.
pub const CUBE_DIRECTIONS: [[f32; 3]; 8] = [
    [1.0, 2.0, 3.0],
    [1.0, 2.0, -3.0],
    [3.0, -3.0, 1.0],
    [-3.0, 1.0, 3.0],
    [-4.0, 1.0, 2.0],
    [4.0, 1.0, 2.0],
    [0.0, 0.0, -0.0],
    [f32::NAN, 1.0, 2.0],
];

/// The cube-map operations, `v_cubeid_f32`, `v_cubesc_f32`, `v_cubetc_f32` and `v_cubema_f32` in that order: of each
/// of [`CUBE_DIRECTIONS`], then of a direction each lane hashes from whole numbers in [-4, 3] (so ties and zeros come
/// up), plain and with `neg` and `abs` on sources.
fn cube_cases() -> Vec<Case> {
    use Operand::*;
    let v = Vgpr;
    const CUBE: [&str; 4] = ["v_cubeid_f32", "v_cubesc_f32", "v_cubetc_f32", "v_cubema_f32"];
    [Wave::W32, Wave::W64]
        .into_iter()
        .map(|wave| {
            let mut a = Asm::new();
            let mut n = 10u8;
            for d in CUBE_DIRECTIONS {
                for (k, c) in d.into_iter().enumerate() {
                    a.v("v_mov_b32", 1 + k as u8, &[Literal(c.to_bits())]);
                }
                for name in CUBE {
                    a.v3(name, n, None, &[v(1), v(2), v(3)], 0, 0);
                    n += 1;
                }
            }
            a.v("v_mul_lo_u32", 4, &[v(0), Literal(0x9E37_79B9)]);
            for k in 0..3u8 {
                a.v3("v_bfe_i32", 1 + k, None, &[v(4), Int(20 + 3 * k as i8), Int(3)], 0, 0);
                a.v("v_cvt_f32_i32", 1 + k, &[v(1 + k)]);
            }
            for (neg, abs) in [(0, 0), (0b101, 0b010)] {
                for name in CUBE {
                    a.v3(name, n, None, &[v(1), v(2), v(3)], neg, abs);
                    n += 1;
                }
            }
            let dump: Vec<Operand> = (10..n).map(v).collect();
            Case {
                pixel: None,
                name: format!("cube-{}", wave.lanes()),
                code: a.finish(),
                wave,
                threads: 64,
                groups: 1,
                user_data: Vec::new(),
                floats: (10..n).map(|r| (r - 10) % 4 == 3).collect(),
                dump,
                memory: Vec::new(),
                images: Vec::new(),
            }
        })
        .collect()
}

/// LDS across the waves of a group, a barrier between each phase. Writes of every width, one under an EXEC with gaps,
/// bytes and 16-bit halves into shared dwords and one past the allocation; then every lane's 32-bit atomics on a few
/// dwords, whose results don't depend on their order; reads of other waves' data at every width, the `d16` forms, the
/// two-address forms, past the allocation and across its end; then each lane's own dwords through every returning
/// atomic in turn, the float ones on whole numbers. Every dword read has been written.
fn lds_cases() -> Vec<Case> {
    use Operand::*;
    let v = Vgpr;
    let build = |wave: Wave| {
        let mut a = Asm::new();
        let exec = |a: &mut Asm, lanes: u32| {
            a.sop1("s_mov_b32", ExecLo, Literal(lanes));
            if wave == Wave::W64 {
                a.sop1("s_mov_b32", ExecHi, Literal(lanes));
            }
        };
        a.v("v_lshlrev_b32", 1, &[Int(2), v(0)]);
        a.v("v_mul_lo_u32", 2, &[v(0), Literal(0x9E37_79B9)]);
        a.v("v_mul_lo_u32", 3, &[v(0), Literal(0x85EB_CA6B)]);
        a.v("v_lshlrev_b32", 4, &[Int(3), v(0)]);
        a.v("v_add_nc_u32", 5, &[Literal(2048), v(1)]);
        a.v("v_lshlrev_b32", 6, &[Int(1), v(0)]);
        a.v("v_add_nc_u32", 6, &[Literal(3456), v(6)]);
        a.v("v_add_nc_u32", 7, &[Literal(3072), v(0)]);
        a.v("v_lshlrev_b32", 8, &[Int(1), v(0)]);
        a.v("v_add_nc_u32", 8, &[Literal(3200), v(8)]);
        a.v("v_add_nc_u32", 9, &[Literal(4096), v(1)]);
        a.v("v_mov_b32", 10, &[Int(0)]);
        a.v("v_xor_b32", 11, &[v(2), v(3)]);
        a.v("v_add_nc_u32", 12, &[Int(7), v(2)]);
        a.v("v_mov_b32", 13, &[Literal(5)]);
        a.v("v_mov_b32", 14, &[Literal(0x7FFF_FFFF)]);
        a.v("v_mov_b32", 15, &[Literal(u32::MAX)]);
        a.v("v_mov_b32", 16, &[Literal(0x1234_5678)]);
        a.v("v_mov_b32", 19, &[Literal(3712)]);
        // Phase 1: writes.
        a.ds("ds_write_b32", 0, 1, 2, 0, 0);
        a.ds("ds_write_b32", 0, 1, 3, 0, 512);
        a.ds("ds_write_b64", 0, 4, 2, 0, 1024);
        a.ds("ds_write2_b32", 0, 5, 3, 2, 128 << 8);
        a.ds("ds_write_b8", 0, 7, 2, 0, 0);
        a.ds("ds_write_b16_d16_hi", 0, 8, 3, 0, 0);
        a.ds("ds_write_b32", 0, 9, 2, 0, 0);
        exec(&mut a, 0x5555_5555);
        a.ds("ds_write_b32", 0, 1, 11, 0, 0);
        exec(&mut a, 0x0101_0101);
        a.ds("ds_write_b128", 0, 6, 2, 0, 0);
        exec(&mut a, 1);
        a.ds("ds_write2_b32", 0, 19, 10, 13, 1 << 8);
        a.ds("ds_write2_b32", 0, 19, 14, 15, 3 << 8 | 2);
        a.ds("ds_write2_b32", 0, 19, 10, 16, 5 << 8 | 4);
        a.ds("ds_write_b32", 0, 19, 10, 0, 24);
        a.ds("ds_write_b32", 0, 10, 16, 0, 4092);
        exec(&mut a, u32::MAX);
        a.barrier();
        // Phase 2: every lane on a few dwords.
        a.ds("ds_add_u32", 0, 10, 2, 0, 3712);
        a.ds("ds_max_u32", 0, 10, 3, 0, 3716);
        a.ds("ds_min_i32", 0, 10, 2, 0, 3720);
        a.ds("ds_and_b32", 0, 10, 12, 0, 3724);
        a.ds("ds_or_b32", 0, 10, 3, 0, 3728);
        a.ds("ds_xor_b32", 0, 10, 2, 0, 3732);
        a.ds("ds_inc_u32", 0, 10, 15, 0, 3736);
        a.barrier();
        // Phase 3: reads.
        a.v("v_add_nc_u32", 17, &[Int(37), v(0)]);
        a.v("v_and_b32", 17, &[Literal(127), v(17)]);
        a.v("v_lshlrev_b32", 17, &[Int(2), v(17)]);
        a.ds("ds_read_b32", 20, 17, 0, 0, 0);
        a.v("v_lshlrev_b32", 18, &[Int(1), v(17)]);
        a.ds("ds_read_b64", 21, 18, 0, 0, 1024);
        a.v("v_add_nc_u32", 18, &[Literal(2048), v(17)]);
        a.ds("ds_read2_b32", 23, 18, 0, 0, 128 << 8);
        a.ds("ds_read2st64_b32", 25, 17, 0, 0, 12 << 8 | 1);
        a.v("v_xor_b32", 18, &[Int(3), v(7)]);
        a.ds("ds_read_u8", 27, 18, 0, 0, 0);
        a.ds("ds_read_i8", 28, 18, 0, 0, 0);
        a.v("v_xor_b32", 18, &[Int(2), v(8)]);
        a.ds("ds_read_u16", 29, 18, 0, 0, 0);
        a.ds("ds_read_i16", 30, 18, 0, 0, 1);
        a.v("v_mov_b32", 31, &[v(2)]);
        a.v("v_mov_b32", 32, &[v(3)]);
        a.v("v_mov_b32", 33, &[v(2)]);
        a.ds("ds_read_u8_d16", 31, 18, 0, 0, 0);
        a.ds("ds_read_i8_d16_hi", 32, 18, 0, 0, 1);
        a.ds("ds_read_u16_d16_hi", 33, 18, 0, 0, 0);
        a.v("v_and_b32", 18, &[Literal(!15), v(6)]);
        a.ds("ds_read_b128", 34, 18, 0, 0, 0);
        a.ds("ds_read_b96", 38, 17, 0, 0, 4);
        a.ds("ds_read_b32", 41, 9, 0, 0, 0);
        a.ds("ds_read_b64", 42, 10, 0, 0, 4092);
        a.ds("ds_read_b128", 44, 10, 0, 0, 3712);
        a.ds("ds_read2_b32", 48, 19, 0, 0, 5 << 8 | 4);
        a.ds("ds_read2_b64", 50, 4, 0, 0, 129 << 8 | 128);
        a.ds("ds_read2st64_b64", 54, 1, 0, 0, 4 << 8 | 2);
        a.ds("ds_read_b32", 58, 19, 0, 0, 24);
        a.v("v_mov_b32", 59, &[v(3)]);
        a.ds("ds_read_u16_d16", 59, 10, 0, 0, 3714);
        a.barrier();
        // Phase 4: each lane's own dwords.
        a.ds("ds_rsub_rtn_u32", 60, 1, 2, 0, 0);
        a.v("v_mov_b32", 18, &[Literal(7)]);
        a.ds("ds_inc_rtn_u32", 61, 1, 18, 0, 0);
        a.ds("ds_dec_rtn_u32", 62, 1, 18, 0, 0);
        a.ds("ds_mskor_rtn_b32", 63, 1, 3, 12, 0);
        a.ds("ds_cmpst_rtn_b32", 64, 1, 12, 11, 0);
        a.ds("ds_wrap_rtn_b32", 65, 1, 3, 2, 0);
        a.ds("ds_sub_u32", 0, 1, 11, 0, 0);
        a.ds("ds_wrxchg_rtn_b32", 66, 1, 2, 0, 0);
        a.v("v_cvt_f32_u32", 18, &[v(0)]);
        a.v("v_and_b32", 17, &[Int(7), v(0)]);
        a.v("v_cvt_f32_u32", 17, &[v(17)]);
        a.ds("ds_wrxchg_rtn_b32", 67, 1, 18, 0, 0);
        a.ds("ds_cmpst_rtn_f32", 68, 1, 18, 17, 0);
        a.ds("ds_max_rtn_f32", 69, 1, 18, 0, 0);
        a.ds("ds_min_rtn_f32", 70, 1, 17, 0, 0);
        a.ds("ds_add_rtn_f32", 71, 1, 17, 0, 0);
        a.ds("ds_add_f32", 0, 1, 18, 0, 0);
        a.ds("ds_min_f32", 0, 1, 18, 0, 0);
        a.ds("ds_rsub_u32", 0, 5, 2, 0, 0);
        a.ds("ds_wrxchg2_rtn_b32", 72, 5, 3, 12, 128 << 8);
        a.ds("ds_wrxchg2st64_rtn_b32", 74, 1, 11, 12, 10 << 8 | 2);
        a.ds("ds_cmpst_b32", 0, 4, 2, 3, 1024);
        a.ds("ds_read_b32", 76, 1, 0, 0, 0);
        a.ds("ds_read_b64", 77, 4, 0, 0, 1024);
        a.ds("ds_read_b32", 79, 1, 0, 0, 512);
        a.ds("ds_read2_b32", 80, 5, 0, 0, 128 << 8);
        a.finish()
    };
    [Wave::W32, Wave::W64]
        .into_iter()
        .map(|wave| {
            let dump: Vec<Operand> = (20..82).map(v).collect();
            Case {
                pixel: None,
                name: format!("lds-{}", wave.lanes()),
                code: build(wave),
                wave,
                threads: 128,
                groups: 2,
                user_data: Vec::new(),
                floats: vec![false; dump.len()],
                dump,
                memory: Vec::new(),
                images: Vec::new(),
            }
        })
        .collect()
}

/// `ds_append` and `ds_consume` on an LDS dword at M0 plus the offset, in groups of one wave: under an EXEC with gaps,
/// under all of EXEC, a consume, at M0 past the allocation (which changes nothing and gives 0), then the dword read
/// back. Lanes off in EXEC keep what their destination held.
fn counter_cases() -> Vec<Case> {
    use Operand::*;
    let v = Vgpr;
    [Wave::W32, Wave::W64]
        .into_iter()
        .map(|wave| {
            let mut a = Asm::new();
            let exec = |a: &mut Asm, lanes: u32| {
                a.sop1("s_mov_b32", ExecLo, Literal(lanes));
                if wave == Wave::W64 {
                    a.sop1("s_mov_b32", ExecHi, Literal(lanes));
                }
            };
            a.v("v_mov_b32", 1, &[Literal(256)]);
            a.v("v_mov_b32", 2, &[Literal(1000)]);
            for r in 20..24 {
                a.v("v_mov_b32", r, &[Int(7)]);
            }
            a.ds("ds_write_b32", 0, 1, 2, 0, 4);
            a.sop1("s_mov_b32", M0, Literal(256));
            exec(&mut a, 0x0F0F_0F0F);
            a.ds("ds_append", 20, 0, 0, 0, 4);
            exec(&mut a, u32::MAX);
            a.ds("ds_append", 21, 0, 0, 0, 4);
            exec(&mut a, 0x0000_FFFF);
            a.ds("ds_consume", 22, 0, 0, 0, 4);
            exec(&mut a, u32::MAX);
            a.sop1("s_mov_b32", M0, Literal(LDS_BYTES));
            a.ds("ds_append", 23, 0, 0, 0, 4);
            a.ds("ds_read_b32", 24, 1, 0, 0, 4);
            let dump: Vec<Operand> = (20..25).map(v).collect();
            Case {
                pixel: None,
                name: format!("counter-lds-{}", wave.lanes()),
                code: a.finish(),
                wave,
                threads: wave.lanes(),
                groups: 2,
                user_data: Vec::new(),
                floats: vec![false; dump.len()],
                dump,
                memory: Vec::new(),
                images: Vec::new(),
            }
        })
        .collect()
}

/// The f16 operations on hashed halves with every exponent but infinity's and NaN's, so denormals, zeros and results
/// past the largest half come up and no NaN is made: `opsel` on sources and destination, `abs`/`neg`, `clamp`, inline
/// float constants as halves, the `k` forms, conversions both ways (an fp32 spread across the half's whole range by
/// `v_ldexp_f32`), the packing ones, and compares (`class` too) read back per lane.
fn f16_cases() -> Vec<Case> {
    use crate::isa::InlineFloat::*;
    use Operand::*;
    let (s, v) = (Sgpr, Vgpr);
    let mut a = Asm::new();
    for (r, k) in [(1, 0x9E37_79B9u32), (2, 0x85EB_CA6B), (3, 0xC2B2_AE35)] {
        a.v("v_mul_lo_u32", r, &[v(0), Literal(k)]);
        a.v("v_and_b32", r, &[Literal(0xFBFF_FBFF), v(r)]);
    }
    a.v("v_subrev_nc_u32", 4, &[Int(32), v(0)]);
    a.v("v_cvt_f32_i32", 5, &[v(2)]);
    a.v("v_subrev_nc_u32", 6, &[Int(40), v(0)]);
    a.v("v_ldexp_f32", 5, &[v(5), v(6)]);
    let (x, y, z) = (v(1), v(2), v(3));
    let ops: [(&str, &[Operand], u8, u8, bool); 33] = [
        ("v_add_f16", &[x, y], 0, 0, false),
        ("v_add_f16", &[x, y], 0b1011, 0, true),
        ("v_sub_f16", &[x, y], 0b0001, 0b01, false),
        ("v_subrev_f16", &[x, Float(One)], 0, 0, false),
        ("v_mul_f16", &[x, y], 0b0110, 0, false),
        ("v_mul_f16", &[x, Float(InvTwoPi)], 0b1000, 0, false),
        ("v_fma_f16", &[x, y, z], 0, 0, false),
        ("v_fma_f16", &[x, y, z], 0b0101, 0b100, false),
        ("v_min_f16", &[x, y], 0b0011, 0, false),
        ("v_max_f16", &[x, Float(NegFour)], 0, 0b01, false),
        ("v_min3_f16", &[x, y, z], 0b0110, 0, false),
        ("v_max3_f16", &[x, y, z], 0b1001, 0, false),
        ("v_med3_f16", &[x, y, z], 0b0010, 0, false),
        ("v_ldexp_f16", &[x, v(4)], 0b0001, 0, false),
        ("v_floor_f16", &[x], 0, 0, false),
        ("v_ceil_f16", &[x], 0b0001, 0, false),
        ("v_trunc_f16", &[y], 0, 0, false),
        ("v_rndne_f16", &[y], 0b0001, 0, false),
        ("v_fract_f16", &[z], 0, 0, false),
        ("v_frexp_mant_f16", &[z], 0b0001, 0, false),
        ("v_frexp_exp_i16_f16", &[x], 0, 0, false),
        ("v_cvt_f16_u16", &[v(0)], 0, 0, false),
        ("v_cvt_f16_i16", &[x], 0b0001, 0, false),
        ("v_cvt_u16_f16", &[y], 0, 0, false),
        ("v_cvt_i16_f16", &[y], 0b0001, 0, false),
        ("v_cvt_norm_i16_f16", &[z], 0, 0, false),
        ("v_cvt_norm_u16_f16", &[z], 0b0001, 0, false),
        ("v_cvt_pknorm_i16_f16", &[x, y], 0b0010, 0, false),
        ("v_cvt_pknorm_u16_f16", &[x, y], 0, 0, false),
        ("v_pack_b32_f16", &[x, y], 0b0001, 0b10, false),
        ("v_cvt_f16_f32", &[v(5)], 0, 0, false),
        ("v_cvt_f16_f32", &[v(5)], 0b1000, 0b01, false),
        ("v_cvt_f32_f16", &[x], 0b0001, 0, false),
    ];
    let first = 10u8;
    for d in first..first + ops.len() as u8 + 6 {
        a.v("v_mov_b32", d, &[z]);
    }
    for (k, (name, src, opsel, neg, clamp)) in ops.iter().enumerate() {
        a.v3(name, first + k as u8, None, src, *neg, 0);
        a.opsel(*opsel, *clamp);
    }
    let mut d = first + ops.len() as u8;
    a.v("v_fmac_f16", d, &[x, y]);
    let k = |a: &mut Asm, name: &str, vdst: u8, k: u32| {
        let valu = Valu { enc: Some(ValuEnc::Vop2), vdst, src: [Some(x), Some(y), None], k: Some(k), ..Valu::default() };
        a.inst(op(name), Fields::Valu(valu));
    };
    k(&mut a, "v_fmamk_f16", d + 1, 0xBC00_3A00);
    k(&mut a, "v_fmaak_f16", d + 2, 0x0000_0201);
    d += 3;
    a.v3("v_cmp_lt_f16", 0, Some(s(20)), &[x, y], 0, 0);
    a.opsel(0b10, false);
    a.v3("v_cndmask_b32", d, None, &[Int(0), Int(1), s(20)], 0, 0);
    a.v3("v_cmp_class_f16", 0, Some(s(22)), &[x, Literal(0x2A5)], 0, 0);
    a.v3("v_cndmask_b32", d + 1, None, &[Int(0), Int(1), s(22)], 0, 0);
    a.sop1("s_mov_b64", s(24), Operand::ExecLo);
    a.v("v_cmpx_ngt_f16", 0, &[y, x]);
    a.v("v_mov_b32", d + 2, &[Int(7)]);
    a.sop1("s_mov_b64", Operand::ExecLo, s(24));
    let code = a.finish();
    let dump: Vec<Operand> = (first..d + 3).map(v).collect();
    [Wave::W32, Wave::W64]
        .into_iter()
        .map(|wave| Case {
            pixel: None,
            name: format!("f16-{}", wave.lanes()),
            code: code.clone(),
            wave,
            threads: 64,
            groups: 1,
            user_data: Vec::new(),
            floats: vec![false; dump.len()],
            dump: dump.clone(),
            memory: Vec::new(),
            images: Vec::new(),
        })
        .collect()
}

/// The transcendental f16 operations on inputs from title memory, each lane's chosen so the exact result is at least
/// 1/16 of a half's unit from a rounding midpoint (and, for the periodic and logarithmic ones, at least 1/16 from 0),
/// so a host's fp32 function, a few fp32 units off, narrows to the same half as the exact value does.
fn f16_transcendental_cases() -> Vec<Case> {
    use Operand::*;
    /// An operation, its exact value and the inputs it draws from a random number.
    type Transcendental = (&'static str, fn(f64) -> f64, fn(u32) -> f64);
    let ops: [Transcendental; 7] = [
        ("v_rcp_f16", |x| 1.0 / x, |h| f64::from(h % 4096) / 64.0 - 32.0),
        ("v_sqrt_f16", f64::sqrt, |h| f64::from(h % 60000) / 8.0),
        ("v_rsq_f16", |x| 1.0 / x.sqrt(), |h| f64::from(h % 60000 + 1) / 64.0),
        ("v_log_f16", f64::log2, |h| f64::from(h % 30000 + 1) / 256.0),
        ("v_exp_f16", f64::exp2, |h| f64::from(h % 3000) / 100.0 - 15.0),
        ("v_sin_f16", |x| (x * std::f64::consts::TAU).sin(), |h| f64::from(h % 4000) / 1000.0 - 2.0),
        ("v_cos_f16", |x| (x * std::f64::consts::TAU).cos(), |h| f64::from(h % 4000) / 1000.0 - 2.0),
    ];
    let mut inputs = vec![[0u16; 8]; 64];
    for (k, (_, exact, pick)) in ops.iter().enumerate() {
        let mut seed = 0x1234_5678u32.wrapping_add((k as u32).wrapping_mul(0x9E37_79B9));
        for lane in inputs.iter_mut() {
            lane[k] = loop {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let h = half_float::narrow(pick(seed >> 8));
                let r = exact(f64::from(half_float::widen(h)));
                if let Some(true) = clear_of_midpoints(r, k >= 3) {
                    break h;
                }
            };
        }
    }
    let memory: Vec<u8> = inputs.iter().flat_map(|l| l.iter().flat_map(|h| h.to_le_bytes())).collect();
    let mut a = Asm::new();
    a.v("v_lshlrev_b32", 1, &[Int(4), Vgpr(0)]);
    a.global("global_load_dwordx4", 2, 0, 1, Some(Sgpr(0)), 0);
    for (k, (name, _, _)) in ops.iter().enumerate() {
        a.v("v_mov_b32", 10 + k as u8, &[Literal(0xA5A5_0000)]);
        a.v3(name, 10 + k as u8, None, &[Vgpr(2 + k as u8 / 2)], 0, 0);
        a.opsel((k % 2) as u8, false);
    }
    let code = a.finish();
    let dump: Vec<Operand> = (10..17).map(Vgpr).collect();
    [Wave::W32, Wave::W64]
        .into_iter()
        .map(|wave| Case {
            pixel: None,
            name: format!("f16-transcendental-{}", wave.lanes()),
            code: code.clone(),
            wave,
            threads: 64,
            groups: 1,
            user_data: vec![RANGE_PAGE as u32, (RANGE_PAGE >> 32) as u32],
            floats: vec![false; dump.len()],
            dump: dump.clone(),
            memory: vec![(RANGE_PAGE, memory.clone())],
            images: Vec::new(),
        })
        .collect()
}

/// The packed operations on hashed halves of every exponent but infinity's: each f16 and 16-bit integer one, with
/// `opsel` and `opsel_hi` picking each source's halves, `neg` and `neg_hi`, `clamp`, inline and literal constants (an
/// inline float's high half 0), VOP2's `v_pk_fmac_f16`, the fma mix forms on fp32 and half sources, and min and max of
/// zeros of each sign, packed and not.
fn packed_cases() -> Vec<Case> {
    use crate::isa::InlineFloat::*;
    use Operand::*;
    let v = Vgpr;
    let mut a = Asm::new();
    for (r, k) in [(1, 0x9E37_79B9u32), (2, 0x85EB_CA6B), (3, 0xC2B2_AE35)] {
        a.v("v_mul_lo_u32", r, &[v(0), Literal(k)]);
        a.v("v_and_b32", r, &[Literal(0xFBFF_FBFF), v(r)]);
    }
    a.v("v_cvt_f32_i32", 5, &[v(2)]);
    a.v("v_subrev_nc_u32", 6, &[Int(40), v(0)]);
    a.v("v_ldexp_f32", 5, &[v(5), v(6)]);
    let (x, y, z, w) = (v(1), v(2), v(3), v(5));
    type Packed<'a> = (&'a str, &'a [Operand], u8, u8, u8, u8, bool);
    let ops: [Packed; 37] = [
        ("v_pk_add_f16", &[x, y], 0, 0b11, 0, 0, false),
        ("v_pk_add_f16", &[x, Float(One)], 0b01, 0b10, 0, 0b10, true),
        ("v_pk_mul_f16", &[x, y], 0b10, 0b01, 0b01, 0b10, false),
        ("v_pk_mul_f16", &[x, Float(InvTwoPi)], 0, 0b11, 0b10, 0, false),
        ("v_pk_fma_f16", &[x, y, z], 0, 0b111, 0, 0, false),
        ("v_pk_fma_f16", &[x, y, z], 0b101, 0b011, 0b100, 0b001, true),
        ("v_pk_min_f16", &[x, y], 0, 0b11, 0, 0, false),
        ("v_pk_min_f16", &[x, y], 0b11, 0, 0b10, 0b01, false),
        ("v_pk_max_f16", &[x, Float(NegFour)], 0, 0b11, 0, 0, false),
        ("v_pk_max_f16", &[x, y], 0b01, 0b10, 0b01, 0b11, true),
        ("v_pk_min_f16", &[Int(0), Int(0)], 0, 0b11, 0b10, 0b01, false),
        ("v_pk_max_f16", &[Int(0), Int(0)], 0, 0b11, 0b01, 0b10, false),
        ("v_pk_add_u16", &[x, y], 0, 0b11, 0, 0, false),
        ("v_pk_add_u16", &[x, y], 0b01, 0b10, 0, 0, true),
        ("v_pk_add_i16", &[x, y], 0, 0b11, 0, 0, true),
        ("v_pk_sub_u16", &[x, y], 0, 0b11, 0, 0, true),
        ("v_pk_sub_i16", &[x, y], 0b10, 0b11, 0, 0, true),
        ("v_pk_sub_i16", &[x, Int(-3)], 0, 0b11, 0, 0, false),
        ("v_pk_mul_lo_u16", &[x, y], 0, 0b11, 0, 0, false),
        ("v_pk_mul_lo_u16", &[x, Float(Two)], 0, 0b11, 0, 0, false),
        ("v_pk_mad_u16", &[x, y, z], 0, 0b111, 0, 0, false),
        ("v_pk_mad_i16", &[x, y, Literal(0x8001_7FFF)], 0b100, 0b011, 0, 0, false),
        ("v_pk_lshlrev_b16", &[x, y], 0, 0b11, 0, 0, false),
        ("v_pk_lshrrev_b16", &[y, z], 0b01, 0b10, 0, 0, false),
        ("v_pk_ashrrev_i16", &[z, x], 0, 0b11, 0, 0, false),
        ("v_pk_max_u16", &[x, y], 0, 0b11, 0, 0, false),
        ("v_pk_max_i16", &[x, Literal(0x0100_FF00)], 0, 0b11, 0, 0, false),
        ("v_pk_min_u16", &[x, y], 0b11, 0b00, 0, 0, false),
        ("v_pk_min_i16", &[x, Int(-16)], 0, 0b11, 0, 0, false),
        ("v_fma_mix_f32", &[x, y, z], 0, 0b111, 0, 0, false),
        ("v_fma_mix_f32", &[x, w, z], 0b101, 0b101, 0b010, 0b100, false),
        ("v_fma_mix_f32", &[w, Float(Half), y], 0b100, 0b100, 0b001, 0, true),
        ("v_fma_mixlo_f16", &[x, y, z], 0b011, 0b111, 0b100, 0b001, false),
        ("v_fma_mixhi_f16", &[w, x, Float(NegTwo)], 0b010, 0b010, 0, 0, true),
        ("v_fma_mix_f32", &[x, Float(Half), Float(One)], 0, 0b011, 0, 0, false),
        ("v_fma_mixlo_f16", &[Float(Two), y, Float(NegFour)], 0b010, 0b111, 0b001, 0, false),
        ("v_fma_mixhi_f16", &[x, Float(InvTwoPi), z], 0, 0b111, 0, 0b010, false),
    ];
    let first = 10u8;
    let d = first + ops.len() as u8;
    for r in first..d + 5 {
        a.v("v_mov_b32", r, &[z]);
    }
    for (k, (name, src, opsel, opsel_hi, neg, neg_hi, clamp)) in ops.iter().enumerate() {
        let mut valu = Valu {
            enc: Some(ValuEnc::Vop3p),
            vdst: first + k as u8,
            opsel: *opsel,
            opsel_hi: *opsel_hi,
            neg: *neg,
            neg_hi: *neg_hi,
            clamp: *clamp,
            ..Valu::default()
        };
        for (i, s) in src.iter().enumerate() {
            valu.src[i] = Some(*s);
        }
        a.inst(op(name), Fields::Valu(valu));
    }
    a.v("v_pk_fmac_f16", d, &[x, y]);
    a.v("v_pk_fmac_f16", d + 1, &[Float(NegHalf), y]);
    a.v3("v_min_f16", d + 2, None, &[Int(0), Int(0)], 0b01, 0);
    a.v3("v_max3_f16", d + 3, None, &[Int(0), Int(0), Int(0)], 0b011, 0);
    a.v3("v_med3_f16", d + 4, None, &[Int(0), Int(0), Int(0)], 0b101, 0);
    let code = a.finish();
    let dump: Vec<Operand> = (first..d + 5).map(v).collect();
    let floats = ops.iter().map(|o| o.0 == "v_fma_mix_f32").chain([false; 5]).collect::<Vec<_>>();
    [Wave::W32, Wave::W64]
        .into_iter()
        .map(|wave| Case {
            pixel: None,
            name: format!("packed-{}", wave.lanes()),
            code: code.clone(),
            wave,
            threads: 64,
            groups: 1,
            user_data: Vec::new(),
            floats: floats.clone(),
            dump: dump.clone(),
            memory: Vec::new(),
            images: Vec::new(),
        })
        .collect()
}

/// The f16 results that round, under each fp16 rounding `s_round_mode` sets ([`ROUNDINGS`], in that order): adds,
/// subtractions (an exact zero among them), a multiply, fused multiply-adds, conversions from fp32 and from integers,
/// `v_ldexp_f16`, `v_fma_mixlo_f16` and packed adds and fmas, on the hashed halves and spread fp32 values of
/// [`f16_cases`], and two mixes whose exact sum is just below 32768, which an fp32 sum would round to it: one of
/// halves (32768 * 1 - 2^-24) and one of fp32 values (32768 * 1 - 2^-30), and a mix of three fp32 sources of every
/// exponent (the hashed halves' dwords). Last, past a branch whose two paths both leave rounding toward zero, the first of them again.
fn rounding_cases() -> Vec<Case> {
    use Operand::*;
    let (s, v) = (Sgpr, Vgpr);
    let mut a = Asm::new();
    for (r, k) in [(1, 0x9E37_79B9u32), (2, 0x85EB_CA6B), (3, 0xC2B2_AE35)] {
        a.v("v_mul_lo_u32", r, &[v(0), Literal(k)]);
        a.v("v_and_b32", r, &[Literal(0xFBFF_FBFF), v(r)]);
    }
    a.v("v_subrev_nc_u32", 4, &[Int(32), v(0)]);
    a.v("v_cvt_f32_i32", 5, &[v(2)]);
    a.v("v_subrev_nc_u32", 6, &[Int(40), v(0)]);
    a.v("v_ldexp_f32", 5, &[v(5), v(6)]);
    for (r, k) in [(6, 0x4700_0000), (7, 0x7800), (8, 0x3C00), (9, 0x8001)] {
        a.v("v_mov_b32", r, &[Literal(k)]);
    }
    let (x, y, z, w) = (v(1), v(2), v(3), v(5));
    let first = 10u8;
    let last = first + (ROUNDINGS.len() * ROUNDED) as u8;
    for d in first..=last {
        a.v("v_mov_b32", d, &[z]);
    }
    let packed = |a: &mut Asm, name: &str, vdst: u8, src: &[Operand], opsel_hi: u8, neg: u8| {
        let mut valu = Valu { enc: Some(ValuEnc::Vop3p), vdst, opsel_hi, neg, neg_hi: neg, ..Valu::default() };
        for (i, s) in src.iter().enumerate() {
            valu.src[i] = Some(*s);
        }
        a.inst(op(name), Fields::Valu(valu));
    };
    let mut d = first;
    for mode in ROUNDINGS {
        a.inst(op("s_round_mode"), Fields::Sopp { simm16: mode });
        a.v("v_add_f16", d, &[x, y]);
        a.v("v_sub_f16", d + 1, &[x, y]);
        a.v("v_sub_f16", d + 2, &[x, x]);
        a.v("v_mul_f16", d + 3, &[x, y]);
        a.v3("v_fma_f16", d + 4, None, &[x, y, z], 0, 0);
        a.v("v_cvt_f16_f32", d + 5, &[w]);
        a.v("v_cvt_f16_i16", d + 6, &[x]);
        a.v3("v_ldexp_f16", d + 7, None, &[x, v(4)], 0, 0);
        packed(&mut a, "v_fma_mixlo_f16", d + 8, &[x, w, z], 0b101, 0);
        packed(&mut a, "v_pk_add_f16", d + 9, &[x, y], 0b11, 0);
        packed(&mut a, "v_pk_fma_f16", d + 10, &[x, y, z], 0b111, 0);
        packed(&mut a, "v_pk_add_f16", d + 11, &[x, x], 0b11, 0b10);
        packed(&mut a, "v_fma_mixlo_f16", d + 12, &[v(7), v(8), v(9)], 0b111, 0);
        packed(&mut a, "v_fma_mixlo_f16", d + 13, &[v(6), Float(crate::isa::InlineFloat::One), Literal(0xB080_0000)], 0, 0);
        packed(&mut a, "v_fma_mixhi_f16", d + 14, &[w, y, x], 0, 0);
        d += ROUNDED as u8;
    }
    let join = a.label();
    a.inst(op("s_round_mode"), Fields::Sopp { simm16: 0xC });
    a.sop1("s_mov_b32", s(20), Int(1));
    a.sopc("s_cmp_eq_u32", s(20), Int(1));
    a.branch("s_cbranch_scc1", join);
    a.inst(op("s_round_mode"), Fields::Sopp { simm16: 0xC });
    a.place(join);
    a.v("v_add_f16", last, &[x, y]);
    let code = a.finish();
    let dump: Vec<Operand> = (first..=last).map(v).collect();
    [Wave::W32, Wave::W64]
        .into_iter()
        .map(|wave| Case {
            pixel: None,
            name: format!("rounding-{}", wave.lanes()),
            code: code.clone(),
            wave,
            threads: 64,
            groups: 1,
            user_data: Vec::new(),
            floats: vec![false; dump.len()],
            dump: dump.clone(),
            memory: Vec::new(),
            images: Vec::new(),
        })
        .collect()
}

/// The `s_round_mode` values [`rounding_cases`] runs under: fp16 toward zero, toward +infinity, toward -infinity, to
/// nearest even (fp32 to nearest even in each).
pub const ROUNDINGS: [u16; 4] = [0xC, 0x4, 0x8, 0x0];

/// How many results [`rounding_cases`] has under each rounding.
pub const ROUNDED: usize = 15;

/// Whether exact `r` is at least 1/16 of a half's unit from the midpoints between halves (and, with `away_from_0`, at
/// least 1/16 from 0); `None` past the halves' range.
fn clear_of_midpoints(r: f64, away_from_0: bool) -> Option<bool> {
    let a = r.abs();
    if !r.is_finite() || a >= 65504.0 || (away_from_0 && a < 1.0 / 16.0) {
        return None;
    }
    let binade = ((a.to_bits() >> 52) & 0x7FF) as i32 - 1023;
    let unit = if a >= 2f64.powi(-14) { 2f64.powi(binade - 10) } else { 2f64.powi(-24) };
    let frac = (a / unit).fract();
    Some((frac - 0.5).abs() >= 1.0 / 16.0)
}

/// The 32-bit operations that pack two 16-bit results, on hashed lanes: `v_cvt_pknorm_i16_f32` and
/// `v_cvt_pknorm_u16_f32` of the hashes as floats (NaNs, infinities and values far outside [-1, 1] among them) and of
/// floats in [-1.5, 1.5], and `v_cvt_pk_u16_u32` and `v_cvt_pk_i16_i32` of the hashes and of small signed values.
fn pack16_cases() -> Vec<Case> {
    use Operand::*;
    let v = Vgpr;
    let mut a = Asm::new();
    a.v("v_mul_lo_u32", 1, &[v(0), Literal(0x9E37_79B9)]);
    a.v("v_mul_lo_u32", 2, &[v(0), Literal(0x85EB_CA6B)]);
    a.v("v_cvt_f32_i32", 3, &[v(0)]);
    a.v("v_mul_f32", 3, &[Literal(0.05f32.to_bits()), v(3)]);
    a.v("v_subrev_f32", 3, &[Literal(1.5f32.to_bits()), v(3)]);
    a.v("v_sub_f32", 4, &[Literal(1.5f32.to_bits()), v(3)]);
    a.v("v_lshlrev_b32", 5, &[Int(10), v(0)]);
    a.v("v_subrev_nc_u32", 5, &[Literal(32000), v(5)]);
    a.v("v_sub_nc_u32", 6, &[Literal(40000), v(5)]);
    let (x, y) = (v(1), v(2));
    let ops: [(&str, [Operand; 2]); 8] = [
        ("v_cvt_pknorm_i16_f32", [x, y]),
        ("v_cvt_pknorm_u16_f32", [x, y]),
        ("v_cvt_pknorm_i16_f32", [v(3), v(4)]),
        ("v_cvt_pknorm_u16_f32", [v(3), v(4)]),
        ("v_cvt_pk_u16_u32", [x, y]),
        ("v_cvt_pk_i16_i32", [x, y]),
        ("v_cvt_pk_u16_u32", [v(5), v(6)]),
        ("v_cvt_pk_i16_i32", [v(5), v(6)]),
    ];
    for (k, (name, src)) in ops.iter().enumerate() {
        a.v3(name, 10 + k as u8, None, src, 0, 0);
    }
    let code = a.finish();
    let dump: Vec<Operand> = (10..18).map(v).collect();
    [Wave::W32, Wave::W64]
        .into_iter()
        .map(|wave| Case {
            pixel: None,
            name: format!("pack16-{}", wave.lanes()),
            code: code.clone(),
            wave,
            threads: 64,
            groups: 1,
            user_data: Vec::new(),
            floats: vec![false; dump.len()],
            dump: dump.clone(),
            memory: Vec::new(),
            images: Vec::new(),
        })
        .collect()
}

/// The 16-bit integer operations on hashed lanes, with `opsel` picking each source's half and the destination's, which
/// keeps its other half; the adds and subtractions with `clamp` too, inline and literal constants, the SADs, and the 16-bit
/// compares into SGPRs (read back per lane), VCC and EXEC.
fn int16_cases() -> Vec<Case> {
    use Operand::*;
    let (s, v) = (Sgpr, Vgpr);
    let mut a = Asm::new();
    a.v("v_mul_lo_u32", 1, &[v(0), Literal(0x9E37_79B9)]);
    a.v("v_mul_lo_u32", 2, &[v(0), Literal(0x85EB_CA6B)]);
    a.v("v_mul_lo_u32", 3, &[v(0), Literal(0xC2B2_AE35)]);
    a.v("v_and_b32", 4, &[Int(3), v(0)]);
    let (x, y, z) = (v(1), v(2), v(3));
    let ops: [(&str, &[Operand], u8, bool); 28] = [
        ("v_add_nc_u16", &[x, y], 0, false),
        ("v_add_nc_u16", &[x, y], 0, true),
        ("v_add_nc_i16", &[x, y], 0b1011, true),
        ("v_sub_nc_u16", &[x, y], 0b0001, true),
        ("v_sub_nc_i16", &[x, Int(-7)], 0b0001, true),
        ("v_sub_nc_i16", &[x, y], 0b0110, false),
        ("v_mul_lo_u16", &[x, y], 0b0010, false),
        ("v_lshlrev_b16", &[y, x], 0b1000, false),
        ("v_lshrrev_b16", &[Int(19), x], 0b0010, false),
        ("v_ashrrev_i16", &[y, x], 0b0011, false),
        ("v_max_u16", &[x, y], 0, false),
        ("v_max_i16", &[x, y], 0b0011, false),
        ("v_min_u16", &[x, Literal(0x1234_8000)], 0, false),
        ("v_min_i16", &[x, Int(-16)], 0b1000, false),
        ("v_min_u16", &[x, Float(crate::isa::InlineFloat::NegTwo)], 0b0010, false),
        ("v_max3_u16", &[x, y, z], 0b0101, false),
        ("v_max3_i16", &[x, y, z], 0, false),
        ("v_min3_u16", &[x, y, z], 0b0011, false),
        ("v_min3_i16", &[x, y, z], 0b1110, false),
        ("v_med3_u16", &[x, y, z], 0b0010, false),
        ("v_med3_i16", &[x, y, z], 0b1001, false),
        ("v_mad_u16", &[x, y, z], 0b0111, false),
        ("v_mad_i16", &[x, y, Literal(0xFFFF_8001)], 0, false),
        ("v_mad_u32_u16", &[x, y, z], 0b0011, false),
        ("v_mad_i32_i16", &[x, y, z], 0b0001, false),
        ("v_sad_u16", &[x, y, z], 0, false),
        ("v_sad_u8", &[x, Int(5), Int(-1)], 0, false),
        ("v_sad_hi_u8", &[x, y, z], 0, false),
    ];
    let first = 10u8;
    for d in first..first + ops.len() as u8 + 1 {
        a.v("v_mov_b32", d, &[z]);
    }
    for (k, (name, src, opsel, clamp)) in ops.iter().enumerate() {
        a.v3(name, first + k as u8, None, src, 0, 0);
        a.opsel(*opsel, *clamp);
    }
    a.v3("v_cmp_lt_i16", 0, Some(s(20)), &[x, y], 0, 0);
    a.opsel(0b11, false);
    a.v3("v_cmp_ge_u16", 0, Some(s(22)), &[x, Literal(0x7000)], 0, 0);
    a.v3("v_cndmask_b32", 51, None, &[Int(0), Int(1), s(20)], 0, 0);
    a.v3("v_cndmask_b32", 52, None, &[Int(0), Int(1), s(22)], 0, 0);
    a.v("v_cmp_eq_u16", 0, &[Int(1), v(4)]);
    a.v3("v_cndmask_b32", 50, None, &[Int(0), Int(9), Operand::VccLo], 0, 0);
    a.sop1("s_mov_b64", s(24), Operand::ExecLo);
    a.v("v_cmpx_ne_u16", 0, &[Int(2), v(4)]);
    let last = first + ops.len() as u8;
    a.v("v_mov_b32", last, &[Int(7)]);
    a.sop1("s_mov_b64", Operand::ExecLo, s(24));
    let code = a.finish();
    let dump: Vec<Operand> = (first..=last).chain(50..53).map(v).collect();
    [Wave::W32, Wave::W64]
        .into_iter()
        .map(|wave| Case {
            pixel: None,
            name: format!("int16-{}", wave.lanes()),
            code: code.clone(),
            wave,
            threads: 64,
            groups: 1,
            user_data: Vec::new(),
            floats: vec![false; dump.len()],
            dump: dump.clone(),
            memory: Vec::new(),
            images: Vec::new(),
        })
        .collect()
}

/// The 32-bit adds and subtractions with `clamp` on hashed lanes, which saturate: unsigned to 0 and 2^32 - 1, signed to
/// -2^31 and 2^31 - 1; and one without, which wraps.
fn clamped_int_cases() -> Vec<Case> {
    use Operand::*;
    let v = Vgpr;
    let mut a = Asm::new();
    a.v("v_mul_lo_u32", 1, &[v(0), Literal(0x9E37_79B9)]);
    a.v("v_mul_lo_u32", 2, &[v(0), Literal(0x85EB_CA6B)]);
    let ops = ["v_add_nc_u32", "v_add_nc_i32", "v_sub_nc_u32", "v_sub_nc_i32", "v_subrev_nc_u32"];
    for (k, name) in ops.iter().enumerate() {
        a.v3(name, 10 + k as u8, None, &[v(1), v(2)], 0, 0);
        a.opsel(0, true);
    }
    a.v3("v_add_nc_i32", 15, None, &[v(1), v(2)], 0, 0);
    let code = a.finish();
    let dump: Vec<Operand> = (10..16).map(v).collect();
    [Wave::W32, Wave::W64]
        .into_iter()
        .map(|wave| Case {
            pixel: None,
            name: format!("int32-clamped-{}", wave.lanes()),
            code: code.clone(),
            wave,
            threads: 64,
            groups: 1,
            user_data: Vec::new(),
            floats: vec![false; dump.len()],
            dump: dump.clone(),
            memory: Vec::new(),
            images: Vec::new(),
        })
        .collect()
}

/// The DS lane operations on hashed lanes under an EXEC with gaps: `ds_swizzle_b32` in each of its modes (FFT, rotate
/// both ways with and without a mask, quads, the bitmask forms), `ds_bpermute_b32` and `ds_permute_b32` from hashed
/// addresses with an offset, several lanes naming the same one.
fn lane_permute_cases() -> Vec<Case> {
    use Operand::*;
    let v = Vgpr;
    let build = |wave: Wave| {
        let mut a = Asm::new();
        a.v("v_mul_lo_u32", 1, &[v(0), Literal(0x9E37_79B9)]);
        a.v("v_mul_lo_u32", 2, &[v(0), Literal(0x2545_F491)]);
        a.v("v_lshrrev_b32", 2, &[Int(20), v(2)]);
        let swizzles =
            [0xE000, 0xE010, 0xC000 | 3 << 5, 0xC400 | 5 << 5 | 2, 0x8000 | 0x1B, 0x10 << 10 | 0x1F, 5 << 5 | 0x18, 0x1F << 10 | 0x1F];
        for k in 0..swizzles.len() as u8 + 3 {
            a.v("v_mov_b32", 10 + k, &[Literal(0xDEAD_0000)]);
        }
        let exec: u64 = (0..64).filter(|l| l % 7 != 3).map(|l| 1u64 << l).sum();
        a.sop1("s_mov_b32", ExecLo, Literal(exec as u32));
        if wave == Wave::W64 {
            a.sop1("s_mov_b32", ExecHi, Literal((exec >> 32) as u32));
        }
        for (k, &offset) in swizzles.iter().enumerate() {
            a.ds("ds_swizzle_b32", 10 + k as u8, 0, 1, 0, offset);
        }
        let n = swizzles.len() as u8;
        a.ds("ds_bpermute_b32", 10 + n, 2, 1, 0, 0);
        a.ds("ds_bpermute_b32", 11 + n, 2, 1, 0, 12);
        a.ds("ds_permute_b32", 12 + n, 2, 1, 0, 4);
        a.finish()
    };
    [Wave::W32, Wave::W64]
        .into_iter()
        .map(|wave| {
            let dump: Vec<Operand> = (10..21).map(v).collect();
            Case {
                pixel: None,
                name: format!("lane-permutes-{}", wave.lanes()),
                code: build(wave),
                wave,
                threads: 128,
                groups: 1,
                user_data: Vec::new(),
                floats: vec![false; dump.len()],
                dump,
                memory: Vec::new(),
                images: Vec::new(),
            }
        })
        .collect()
}

/// The integer dot products on hashed lanes: `v_dot4c_i32_i8` accumulating into its destination from VGPRs, an SGPR and
/// a literal; the VOP3P ones with the identity halves and with `opsel`/`opsel_hi` picking halves of a VGPR and of a
/// literal, and an SGPR accumulator.
fn dot_cases() -> Vec<Case> {
    use Operand::*;
    let mut a = Asm::new();
    a.v("v_mul_lo_u32", 1, &[Vgpr(0), Literal(0x9E37_79B9)]);
    a.v("v_mul_lo_u32", 2, &[Vgpr(0), Literal(0x85EB_CA6B)]);
    a.v("v_mul_lo_u32", 3, &[Vgpr(0), Literal(0xC2B2_AE35)]);
    a.sop1("s_mov_b32", Sgpr(4), Literal(0x80FF_7F01));
    for d in 10..13 {
        a.v("v_mov_b32", d, &[Vgpr(3)]);
    }
    a.v("v_dot4c_i32_i8", 10, &[Vgpr(1), Vgpr(2)]);
    a.v("v_dot4c_i32_i8", 11, &[Sgpr(4), Vgpr(2)]);
    a.v("v_dot4c_i32_i8", 12, &[Literal(0x7F80_01FF), Vgpr(1)]);
    let mut d = 13;
    for (name, src, opsel, opsel_hi) in [
        ("v_dot4_i32_i8", [Vgpr(1), Vgpr(2), Vgpr(3)], 0, 7),
        ("v_dot4_i32_i8", [Vgpr(1), Literal(0x0102_FF80), Vgpr(3)], 2, 5),
        ("v_dot4_i32_i8", [Vgpr(1), Literal(0x0102_FF80), Vgpr(3)], 0, 5),
        ("v_dot4_i32_i8", [Vgpr(1), Vgpr(2), Vgpr(3)], 5, 2),
        ("v_dot4_i32_i8", [Vgpr(1), Sgpr(4), Sgpr(4)], 0, 7),
        ("v_dot4_u32_u8", [Vgpr(1), Vgpr(2), Vgpr(3)], 0, 7),
        ("v_dot2_i32_i16", [Vgpr(1), Vgpr(2), Vgpr(3)], 0, 7),
        ("v_dot2_u32_u16", [Vgpr(1), Vgpr(2), Vgpr(3)], 1, 6),
        ("v_dot8_i32_i4", [Vgpr(1), Vgpr(2), Vgpr(3)], 0, 7),
        ("v_dot8_u32_u4", [Vgpr(1), Vgpr(2), Vgpr(3)], 0, 7),
    ] {
        a.vp(name, d, &src, opsel, opsel_hi);
        d += 1;
    }
    let code = a.finish();
    let dump: Vec<Operand> = (10..d).map(Vgpr).collect();
    [Wave::W32, Wave::W64]
        .into_iter()
        .map(|wave| Case {
            pixel: None,
            name: format!("dots-{}", wave.lanes()),
            code: code.clone(),
            wave,
            threads: 64,
            groups: 1,
            user_data: Vec::new(),
            floats: vec![false; dump.len()],
            dump: dump.clone(),
            memory: Vec::new(),
            images: Vec::new(),
        })
        .collect()
}

/// `v_permlane16_b32` and `v_permlanex16_b32` under an EXEC with gaps, with every `fetch_inactive` and `bound_ctrl`,
/// a reserved `op_sel` bit set, selectors from SGPRs and from a literal, in each layout.
fn permlane_cases() -> Vec<Case> {
    use Operand::*;
    let exec: u64 = (0..64).filter(|l| l % 5 != 2).map(|l| 1u64 << l).sum();
    [(Wave::W32, "permlane-32", false), (Wave::W64, "permlane-64", false), (Wave::W64, "permlane-64-pairs", true)]
        .into_iter()
        .map(|(wave, name, pairs)| {
            let mut a = Asm::new();
            a.v("v_mul_lo_u32", 1, &[Vgpr(0), Literal(0x9E37_79B9)]);
            a.sop1("s_mov_b32", Sgpr(4), Literal(0x7F3A_2C91));
            a.sop1("s_mov_b32", Sgpr(5), Literal(0x0E5B_D468));
            let forms = [("v_permlane16_b32", false), ("v_permlanex16_b32", true)];
            for k in 0..6 * forms.len() as u8 {
                a.v("v_mov_b32", 2 + k, &[Literal(0xDEAD_0000)]);
            }
            a.sop1("s_mov_b32", ExecLo, Literal(exec as u32));
            if wave == Wave::W64 {
                a.sop1("s_mov_b32", ExecHi, Literal((exec >> 32) as u32));
            }
            let mut k = 0u8;
            for (op_name, _) in forms {
                for (opsel, hi) in [(0, Sgpr(5)), (1, Sgpr(5)), (2, Sgpr(5)), (3, Sgpr(5)), (2, Literal(0x1032_5476)), (9, Sgpr(5))] {
                    let mut v = Valu { enc: Some(ValuEnc::Vop3), vdst: 2 + k, opsel, ..Valu::default() };
                    v.src = [Some(Vgpr(1)), Some(Sgpr(4)), Some(hi)];
                    a.inst(op(op_name), Fields::Valu(v));
                    k += 1;
                }
            }
            if pairs {
                a.v("v_readlane_b32", 30, &[Vgpr(1), Int(40)]);
            }
            let dump: Vec<Operand> = (1..2 + k).map(Vgpr).collect();
            Case {
                pixel: None,
                name: name.into(),
                code: a.finish(),
                wave,
                threads: 128,
                groups: 1,
                user_data: Vec::new(),
                floats: vec![false; dump.len()],
                dump,
                memory: Vec::new(),
                images: Vec::new(),
            }
        })
        .collect()
}

fn dpp_cases() -> Vec<Case> {
    use crate::isa::Dpp;
    use Operand::*;
    let row = |ctrl, fetch_inactive, bound_ctrl, row_mask, bank_mask| Dpp::Row { ctrl, fetch_inactive, bound_ctrl, bank_mask, row_mask };
    let dpps = [
        row(0x1B, false, false, 0xF, 0xF),
        row(0x103, false, true, 0xF, 0xF),
        row(0x115, false, false, 0xF, 0xF),
        row(0x127, true, false, 0xF, 0xF),
        row(0x140, false, true, 0xF, 0xF),
        row(0x141, true, false, 0xF, 0xF),
        row(0x159, false, false, 0xF, 0xF),
        row(0x166, false, true, 0xF, 0xF),
        row(0x111, true, false, 0b0101, 0b1010),
        Dpp::Lanes { selectors: 0x5F_A0C6, fetch_inactive: false },
        Dpp::Lanes { selectors: 0x05_39BE, fetch_inactive: true },
    ];
    let exec: u64 = (0..64).filter(|l| l % 3 != 1).map(|l| 1u64 << l).sum();
    [(Wave::W32, "dpp-32", false), (Wave::W64, "dpp-64", false), (Wave::W64, "dpp-64-pairs", true)]
        .into_iter()
        .map(|(wave, name, pairs)| {
            let mut a = Asm::new();
            a.v("v_mul_lo_u32", 1, &[Vgpr(0), Literal(0x0101_0101)]);
            for k in 0..dpps.len() as u8 + 2 {
                a.v("v_mov_b32", 2 + k, &[Literal(0xDEAD_0000)]);
            }
            a.sop1("s_mov_b32", ExecLo, Literal(exec as u32));
            if wave == Wave::W64 {
                a.sop1("s_mov_b32", ExecHi, Literal((exec >> 32) as u32));
            }
            for (k, d) in dpps.iter().enumerate() {
                a.dpp("v_mov_b32", 2 + k as u8, &[Vgpr(1)], *d);
            }
            let (compared, kept) = (2 + dpps.len() as u8, 3 + dpps.len() as u8);
            a.dpp("v_cmp_lt_f32", 0, &[Vgpr(1), Vgpr(1)], row(0x1B, false, false, 0b0101, 0b1010));
            a.v3("v_cndmask_b32", compared, None, &[Int(0), Int(1), VccLo], 0, 0);
            let b = if wave == Wave::W64 { "b64" } else { "b32" };
            a.sop1(&format!("s_mov_{b}"), Sgpr(40), ExecLo);
            a.dpp("v_cmpx_lt_f32", 0, &[Vgpr(1), Vgpr(1)], row(0x103, false, true, 0xF, 0xF));
            a.v("v_mov_b32", kept, &[Int(1)]);
            a.sop1(&format!("s_mov_{b}"), ExecLo, Sgpr(40));
            if pairs {
                a.v("v_readlane_b32", 30, &[Vgpr(1), Int(40)]);
            }
            let dump: Vec<Operand> = (1..4 + dpps.len() as u8).map(Vgpr).collect();
            Case {
                pixel: None,
                name: name.into(),
                code: a.finish(),
                wave,
                threads: 128,
                groups: 1,
                user_data: Vec::new(),
                floats: vec![false; dump.len()],
                dump,
                memory: Vec::new(),
                images: Vec::new(),
            }
        })
        .collect()
}

/// Exports through render targets in both waves: every component of `mrt0`; `x` and `z` of `mrt1` under an EXEC of
/// the pixels with `x % 4 != 0`; depth, out of the viewport's range at both ends, with the valid-mask bit under an EXEC
/// of the pixels with `x % 8 != 1`, which discards the rest.
fn exports() -> Vec<Case> {
    use Operand::*;
    let exp = |a: &mut Asm, target, enable, src: [u8; 4], last| {
        let e = crate::isa::Exp { enable, target, compr: false, done: last, valid_mask: last, src };
        a.inst(op("exp"), Fields::Exp(e));
    };
    [Wave::W32, Wave::W64]
        .into_iter()
        .map(|wave| {
            let (b, exec, vcc) = (if wave == Wave::W64 { "b64" } else { "b32" }, ExecLo, VccLo);
            let mut a = Asm::new();
            a.v("v_cvt_f32_u32", 1, &[Vgpr(0)]);
            a.v("v_mul_f32", 2, &[Literal(0.25f32.to_bits()), Vgpr(1)]);
            a.v("v_add_f32", 3, &[Literal((-3.5f32).to_bits()), Vgpr(1)]);
            a.v("v_mul_f32", 4, &[Literal((-1e30f32).to_bits()), Vgpr(1)]);
            a.v("v_mov_b32", 5, &[Literal(1.5f32.to_bits())]);
            a.v("v_mul_f32", 6, &[Literal(0.05f32.to_bits()), Vgpr(1)]);
            a.v("v_add_f32", 6, &[Literal((-1.0f32).to_bits()), Vgpr(6)]);
            exp(&mut a, 0, 0xF, [1, 2, 3, 4], false);
            a.sop1(&format!("s_mov_{b}"), Sgpr(20), exec);
            a.v("v_and_b32", 7, &[Int(3), Vgpr(0)]);
            a.v("v_cmp_ne_u32", 0, &[Int(0), Vgpr(7)]);
            a.sop2(&format!("s_and_{b}"), exec, exec, vcc);
            exp(&mut a, 1, 0b0101, [3, 0, 5, 0], false);
            a.sop1(&format!("s_mov_{b}"), exec, Sgpr(20));
            a.v("v_and_b32", 8, &[Int(7), Vgpr(0)]);
            a.v("v_cmp_ne_u32", 0, &[Int(1), Vgpr(8)]);
            a.sop2(&format!("s_and_{b}"), exec, exec, vcc);
            exp(&mut a, 8, 1, [6, 0, 0, 0], true);
            let dump: Vec<Operand> = (0..9).map(Vgpr).collect();
            Case {
                pixel: Some(Pixels { input_addr: 1 << 15, ..Default::default() }),
                name: format!("exports-{}", if wave == Wave::W64 { 64 } else { 32 }),
                code: a.finish(),
                wave,
                threads: crate::translate::PIXEL_DUMP_WIDTH,
                groups: 1,
                user_data: Vec::new(),
                floats: dump.iter().map(|o| matches!(o, Vgpr(1..=6))).collect(),
                dump,
                memory: Vec::new(),
                images: Vec::new(),
            }
        })
        .flat_map(|case| {
            let mut rect = case.clone();
            rect.name = format!("{}-rect", case.name);
            rect.pixel.as_mut().expect("a pixel case").rect = true;
            [case, rect]
        })
        .collect()
}

/// Compressed (16-bit) exports of code finalized for its targets' formats, in both waves: FP16 to `mrt0` (infinities
/// and NaNs included), UNORM16 to three components of `mrt1`, SNORM16 to `mrt2` (-32768 clamped to -1).
fn compressed_exports() -> Vec<Case> {
    use crate::container::native::ExportFormat::{Abgr32, Fp16, Snorm16, Unorm16};
    use Operand::*;
    let exp = |a: &mut Asm, target, enable, src: [u8; 2], last| {
        let e = crate::isa::Exp { enable, target, compr: true, done: last, valid_mask: last, src: [src[0], src[1], 0, 0] };
        a.inst(op("exp"), Fields::Exp(e));
    };
    [Wave::W32, Wave::W64]
        .into_iter()
        .map(|wave| {
            let mut a = Asm::new();
            a.v("v_add_nc_u32", 10, &[Literal(0x3C00_BC00), Vgpr(0)]);
            a.v("v_lshlrev_b32", 1, &[Int(16), Vgpr(0)]);
            a.v("v_add_nc_u32", 11, &[Literal(0x7BFF_0001), Vgpr(1)]);
            a.v("v_mul_u32_u24", 2, &[Literal(0x0101), Vgpr(0)]);
            a.v("v_lshlrev_b32", 3, &[Int(16), Vgpr(2)]);
            a.v("v_or_b32", 12, &[Vgpr(2), Vgpr(3)]);
            a.v("v_add_nc_u32", 13, &[Literal(0xFFFF_0000), Vgpr(0)]);
            a.v("v_xor_b32", 14, &[Literal(0x8000_7FFF), Vgpr(0)]);
            a.v("v_add_nc_u32", 15, &[Literal(0xFFFF_8001), Vgpr(0)]);
            exp(&mut a, 0, 0xF, [10, 11], false);
            exp(&mut a, 1, 0b1011, [12, 13], false);
            exp(&mut a, 2, 0xF, [14, 15], true);
            let dump: Vec<Operand> = (10..16).map(Vgpr).collect();
            let mut exports = [Abgr32; 8];
            exports[..3].copy_from_slice(&[Fp16, Unorm16, Snorm16]);
            Case {
                pixel: Some(Pixels { input_addr: 1 << 15, exports, ..Default::default() }),
                name: format!("compressed-exports-{}", if wave == Wave::W64 { 64 } else { 32 }),
                code: a.finish(),
                wave,
                threads: crate::translate::PIXEL_DUMP_WIDTH,
                groups: 1,
                user_data: Vec::new(),
                floats: vec![false; dump.len()],
                dump,
                memory: Vec::new(),
                images: Vec::new(),
            }
        })
        .collect()
}

/// Scalar loads offset by lane masks a compare wrote: the whole 64-lane mask is data, so the wave runs in pairs.
/// Interpolation in both waves: two attributes through `v_interp_p1`/`p2` on the perspective and the linear
/// barycentrics and `v_interp_mov` of `P0`, `P10` and `P20`, after an `s_wqm` that isn't compared (which pixels share a
/// wave is the host's). The barycentrics and the fixed-point position are seeded, and checked against the triangle's.
/// Drawn with the host's vertex shader, a console vertex program of the other wave size, and console vertex programs
/// of both sizes that load the vertices and attributes through their fetch from vertex buffers, with the second
/// attribute shaded flat (the provoking vertex's at all three).
fn interpolation() -> Vec<Case> {
    use Operand::*;
    let attributes = vec![
        [[1.0, 2.0, -3.0, 0.25], [5.0, -6.0, 7.5, 8.0], [-9.0, 10.0, 11.0, -12.5]],
        [[0.5, 100.0, 3.0, -1.0], [2.5, 50.0, -3.0, 1.0], [4.5, 25.0, 9.0, 0.0]],
    ];
    let vertices = [(None, false), (Some(Wave::W64), false), (Some(Wave::W32), false), (Some(Wave::W64), true), (Some(Wave::W32), true)];
    [Wave::W32, Wave::W64]
        .into_iter()
        .flat_map(|wave| vertices.map(|(vs, fetched)| (wave, vs, fetched)))
        .filter(|&(wave, vs, fetched)| fetched || vs != Some(wave))
        .map(|(wave, console_vertex, fetched)| {
            let mut a = Asm::new();
            let interp = |a: &mut Asm, name: &str, vdst, vsrc, attr, chan| {
                a.inst(op(name), Fields::Vintrp { vdst, vsrc, attr, chan });
            };
            let exec = if wave == Wave::W64 { "s_wqm_b64" } else { "s_wqm_b32" };
            a.sop1(exec, Sgpr(20), ExecLo);
            for (k, chan) in (0..4).enumerate() {
                let (vdst, attr) = (8 + 2 * k as u8, (k % 2) as u8);
                interp(&mut a, "v_interp_p1_f32", vdst, 0, attr, chan);
                interp(&mut a, "v_interp_p2_f32", vdst, 1, attr, chan);
                interp(&mut a, "v_interp_p1_f32", vdst + 1, 2, attr, chan);
                interp(&mut a, "v_interp_p2_f32", vdst + 1, 3, attr, chan);
            }
            for (k, param) in (0..3).enumerate() {
                interp(&mut a, "v_interp_mov_f32", 16 + k as u8, param, 1, (k + 1) as u8);
            }
            let dump: Vec<Operand> = (0..5).chain(8..19).map(Vgpr).collect();
            Case {
                pixel: Some(Pixels {
                    input_addr: 1 << 1 | 1 << 5 | 1 << 15,
                    attributes: attributes.clone(),
                    seeded: (0..5).collect(),
                    console_vertex,
                    fetched,
                    flat: if fetched { 0b10 } else { 0 },
                    ..Default::default()
                }),
                name: match (console_vertex, fetched) {
                    (Some(vs), true) => format!("interpolation-{}-vs{}-fetched", wave.lanes(), vs.lanes()),
                    (Some(vs), false) => format!("interpolation-{}-vs{}", wave.lanes(), vs.lanes()),
                    (None, _) => format!("interpolation-{}", wave.lanes()),
                },
                code: a.finish(),
                wave,
                threads: crate::translate::PIXEL_DUMP_WIDTH,
                groups: 1,
                user_data: Vec::new(),
                floats: dump.iter().map(|o| matches!(o, Vgpr(8..=18))).collect(),
                dump,
                memory: if fetched {
                    draw::fetch_buffers(&attributes).into_iter().map(|b| (b.address, b.bytes)).collect()
                } else {
                    Vec::new()
                },
                images: Vec::new(),
            }
        })
        .collect()
}

/// The system values the console hands a pixel program besides the barycentrics and positions: the line stipple
/// coordinate, clip-space W, the front face's sign and the ancillary word, each seeded and checked against the
/// triangle's, then read: W scaled, the face's sign multiplied in, and the stipple and
/// ancillary words added as integers.
fn system_values() -> Vec<Case> {
    use Operand::*;
    [Wave::W32, Wave::W64]
        .into_iter()
        .map(|wave| {
            let mut a = Asm::new();
            a.v("v_mul_f32", 8, &[Literal(2.0f32.to_bits()), Vgpr(3)]);
            a.v("v_mul_f32", 9, &[Vgpr(4), Vgpr(8)]);
            a.v("v_add_nc_u32", 10, &[Vgpr(2), Vgpr(5)]);
            let dump: Vec<Operand> = (0..7).chain(8..11).map(Vgpr).collect();
            Case {
                pixel: Some(Pixels {
                    input_addr: 1 << 1 | 1 << 7 | 1 << 11 | 1 << 12 | 1 << 13 | 1 << 15,
                    seeded: (0..7).collect(),
                    ..Default::default()
                }),
                name: format!("system-values-{}", wave.lanes()),
                code: a.finish(),
                wave,
                threads: crate::translate::PIXEL_DUMP_WIDTH,
                groups: 1,
                user_data: Vec::new(),
                floats: dump.iter().map(|o| matches!(o, Vgpr(0 | 1 | 3 | 4 | 8 | 9))).collect(),
                dump,
                memory: Vec::new(),
                images: Vec::new(),
            }
        })
        .collect()
}

/// The thread-group info SGPR (`s1`, after the group id) in every wave of groups with a whole and a partial last wave,
/// and in a 64-lane program that reads across its halves (so runs in pairs).
fn group_info_cases() -> Vec<Case> {
    let mut a = Asm::new();
    a.v("v_mov_b32", 1, &[Operand::Sgpr(1)]);
    a.v("v_mov_b32", 2, &[Operand::Sgpr(0)]);
    let mut whole = a.clone();
    whole.v("v_readfirstlane_b32", 20, &[Operand::Vgpr(0)]);
    whole.v("v_mov_b32", 3, &[Operand::Sgpr(20)]);
    let (code, whole) = (a.finish(), whole.finish());
    [(Wave::W32, 256, false), (Wave::W32, 100, false), (Wave::W64, 256, false), (Wave::W64, 100, false), (Wave::W64, 100, true)]
        .into_iter()
        .map(|(wave, threads, pairs)| Case {
            pixel: None,
            name: format!("group-info-{}-{threads}{}", if wave == Wave::W64 { 64 } else { 32 }, if pairs { "-whole-wave" } else { "" }),
            code: if pairs { whole.clone() } else { code.clone() },
            wave,
            threads,
            groups: 2,
            user_data: Vec::new(),
            floats: vec![false; 3],
            dump: vec![Operand::Vgpr(1), Operand::Vgpr(2), Operand::Vgpr(if pairs { 3 } else { 1 })],
            memory: Vec::new(),
            images: Vec::new(),
        })
        .collect()
}

fn mask_offsets() -> Case {
    use Operand::*;
    let (s, v) = (Sgpr, Vgpr);
    let mut a = Asm::new();
    a.v3("v_cmp_eq_u32", 0, Some(s(4)), &[v(0), Int(2)], 0, 0);
    a.v3("v_cmp_eq_u32", 0, Some(s(6)), &[v(0), Literal(35)], 0, 0);
    a.smem("s_load_dword", 8, 0, 0, Some(s(4)));
    a.smem("s_load_dword", 9, 0, 0, Some(s(7)));
    a.smem("s_load_dwordx2", 10, 0, 0, Some(s(5)));
    let dump: Vec<Operand> = (4..12).map(s).collect();
    Case {
        pixel: None,
        name: "scalar-loads-mask-offsets-64".into(),
        code: a.finish(),
        wave: Wave::W64,
        threads: 64,
        groups: 1,
        user_data: vec![RANGE_PAGE as u32, (RANGE_PAGE >> 32) as u32],
        floats: vec![false; dump.len()],
        dump,
        memory: ranges(),
        images: Vec::new(),
    }
}

/// The hand-written cases.
pub fn cases() -> Vec<Case> {
    use Operand::*;
    let v = Vgpr;
    let s = Sgpr;
    let mut out = Vec::new();

    // First-lane reads of a 64-lane wave under each kind of EXEC: the lower half empty and the upper not reads the upper
    // half's first lane, an empty EXEC reads lane 0.
    let mut a = Asm::new();
    a.v("v_add_nc_u32", 1, &[Literal(1000), v(0)]);
    a.sop1("s_mov_b64", s(10), ExecLo);
    let reads: [(u32, u32); 6] = [(0, 0xFFFF_FFFF), (0, 0x0100_0000), (0xF0, 0), (0, 0), (0x8000_0000, 1), (0xFFFF_FFFF, 0xFFFF_FFFF)];
    for (i, &(lo, hi)) in reads.iter().enumerate() {
        a.sop1("s_mov_b32", ExecLo, Literal(lo));
        a.sop1("s_mov_b32", ExecHi, Literal(hi));
        a.v("v_readfirstlane_b32", 20 + i as u8, &[v(1)]);
    }
    a.sop1("s_mov_b64", ExecLo, s(10));
    for i in 0..reads.len() as u8 {
        a.v("v_mov_b32", 2 + i, &[s(20 + i)]);
    }
    out.push(Case {
        pixel: None,
        name: "readfirstlane-exec".into(),
        code: a.finish(),
        wave: Wave::W64,
        threads: 128,
        groups: 2,
        user_data: Vec::new(),
        dump: (2..8).map(v).collect(),
        floats: vec![false; 6],
        memory: Vec::new(),
        images: Vec::new(),
    });

    // Lane reads and writes across the halves, by a constant lane and by a lane in an SGPR, and v_mbcnt over a mask.
    let mut a = Asm::new();
    a.v("v_mul_lo_u32", 1, &[v(0), Literal(0x9E37_79B9)]);
    a.v("v_readlane_b32", 10, &[v(1), Int(37)]);
    a.v("v_readlane_b32", 11, &[v(1), Int(5)]);
    a.sop1("s_mov_b32", s(12), s(0));
    a.v("v_readlane_b32", 13, &[v(1), s(12)]);
    a.v("v_mov_b32", 2, &[v(0)]);
    a.v("v_writelane_b32", 2, &[s(10), Int(3)]);
    a.v("v_writelane_b32", 2, &[s(11), Int(40)]);
    a.v("v_mov_b32", 3, &[s(10)]);
    a.v("v_mov_b32", 4, &[s(13)]);
    a.v3("v_cmp_gt_u32", 0, Some(s(20)), &[v(1), Literal(0x8000_0000)], 0, 0);
    a.v("v_mbcnt_lo_u32_b32", 5, &[s(20), Int(0)]);
    a.v("v_mbcnt_hi_u32_b32", 5, &[s(21), v(5)]);
    out.push(Case {
        pixel: None,
        name: "lanes-across-halves".into(),
        code: a.finish(),
        wave: Wave::W64,
        threads: 64,
        groups: 3,
        user_data: vec![50, 0, 0, 0],
        dump: (2..6).map(v).collect(),
        floats: vec![false; 4],
        memory: Vec::new(),
        images: Vec::new(),
    });

    // A partial last wave in each wave size: threads past the group's end never run, and EXEC starts without them.
    for (wave, threads) in [(Wave::W32, 40), (Wave::W64, 96), (Wave::W64, 40)] {
        let mut a = Asm::new();
        let all = if wave == Wave::W64 { "s_bcnt1_i32_b64" } else { "s_bcnt1_i32_b32" };
        a.sop1(all, s(10), ExecLo);
        a.v("v_mov_b32", 1, &[s(10)]);
        a.v("v_mbcnt_lo_u32_b32", 2, &[ExecLo, Int(0)]);
        if wave == Wave::W64 {
            a.v("v_mbcnt_hi_u32_b32", 2, &[ExecHi, v(2)]);
        }
        a.v("v_add_nc_u32", 3, &[s(4), v(0)]);
        out.push(Case {
            pixel: None,
            name: format!("partial-wave{}-{threads}", if wave == Wave::W64 { 64 } else { 32 }),
            code: a.finish(),
            wave,
            threads,
            groups: 2,
            user_data: vec![7, 0, 0, 0],
            dump: vec![v(1), v(2), v(3)],
            floats: vec![false; 3],
            memory: Vec::new(),
            images: Vec::new(),
        });
    }
    // A whole-wave section in a partial last wave, as a wave reduction starts one: what the section writes reaches the
    // lanes past the group's end, where a DPP read finds it, and writes outside it don't.
    for (wave, threads) in [(Wave::W32, 40), (Wave::W64, 96), (Wave::W64, 40)] {
        let b = if wave == Wave::W64 { "b64" } else { "b32" };
        let shl = crate::isa::Dpp::Row { ctrl: 0x101, fetch_inactive: false, bound_ctrl: true, bank_mask: 0xF, row_mask: 0xF };
        let mut a = Asm::new();
        a.v("v_add_nc_u32", 1, &[Int(1), v(0)]);
        a.sop1(&format!("s_or_saveexec_{b}"), s(10), Int(-1));
        a.v("v_mov_b32", 2, &[Literal(0xDEAD)]);
        a.sop1(&format!("s_mov_{b}"), ExecLo, s(10));
        a.v("v_mov_b32", 2, &[v(1)]);
        a.sop1(&format!("s_or_saveexec_{b}"), s(12), Int(-1));
        a.dpp("v_mov_b32", 3, &[v(2)], shl);
        a.sop1(&format!("s_mov_{b}"), ExecLo, s(12));
        a.v("v_add_nc_u32", 4, &[v(3), v(1)]);
        out.push(Case {
            pixel: None,
            name: format!("section-partial{}-{threads}", if wave == Wave::W64 { 64 } else { 32 }),
            code: a.finish(),
            wave,
            threads,
            groups: 2,
            user_data: vec![0; 4],
            dump: vec![v(2), v(3), v(4)],
            floats: vec![false; 3],
            memory: Vec::new(),
            images: Vec::new(),
        });
    }
    out.extend(memory_cases());
    out.extend(image_cases());
    out.extend(pc_relative());
    out.extend(mode_cases());
    out.extend(clock_cases());
    out
}

/// `s_memtime` and `s_memrealtime`: a loop that waits for the clock to pass its start by ten steps
/// ([`crate::binding::CLOCK_STEP`]) turns ten times, and the reference clock is the same time at its rate. The harness
/// records its dispatch at clock 0.
fn clock_cases() -> Vec<Case> {
    use Operand::*;
    let mut out = Vec::new();
    for wave in [Wave::W32, Wave::W64] {
        let mut a = Asm::new();
        a.smem("s_memtime", 10, 0, 0, None);
        a.sop1("s_mov_b32", Sgpr(12), Int(0));
        let turn = a.label();
        a.place(turn);
        a.sop2("s_add_u32", Sgpr(12), Sgpr(12), Int(1));
        a.smem("s_memtime", 14, 0, 0, None);
        a.sop2("s_sub_u32", Sgpr(16), Sgpr(14), Sgpr(10));
        a.sopc("s_cmp_lt_u32", Sgpr(16), Literal(10 * crate::binding::CLOCK_STEP as u32));
        a.branch("s_cbranch_scc1", turn);
        a.smem("s_memrealtime", 18, 0, 0, None);
        for (k, s) in [10, 11, 12, 16, 18, 19].into_iter().enumerate() {
            a.v("v_mov_b32", k as u8 + 1, &[Sgpr(s)]);
        }
        out.push(Case {
            pixel: None,
            name: format!("clock-{}", wave.lanes()),
            code: a.finish(),
            wave,
            threads: 64,
            groups: 2,
            user_data: Vec::new(),
            dump: (1..7).map(Vgpr).collect(),
            floats: vec![false; 6],
            memory: Vec::new(),
            images: Vec::new(),
        });
    }
    out
}

/// A hardware register field as `simm16` names it.
pub fn hwreg(id: u16, offset: u16, size: u16) -> u16 {
    id | offset << 6 | (size - 1) << 11
}

/// The float mode set in the prologue, by `s_setreg_imm32_b32` and by `s_denorm_mode`, and read back by
/// `s_getreg_b32`: fp32 denormals made by a multiply and an add, and read by both, flush to zero or stay as the mode
/// says, accumulators and constants included. The flat scratch base is set as consoles' compilers do, which nothing here reads. No multiply is by 1: the
/// RTX 3080's driver drops it under `ftz` and passes the denormal through.
fn mode_cases() -> Vec<Case> {
    use Operand::*;
    let v = Vgpr;
    let mut out = Vec::new();
    for (name, wave, flush, by_denorm_mode) in [
        ("ftz-setreg", Wave::W32, true, false),
        ("ftz-denorm-mode", Wave::W64, true, true),
        ("preserve-setreg", Wave::W64, false, false),
        ("preserve-denorm-mode", Wave::W32, false, true),
    ] {
        let mut a = Asm::new();
        let setreg = |a: &mut Asm, simm16: u16, value: u32| {
            a.inst(op("s_setreg_imm32_b32"), Fields::Sopk { sdst: Sgpr(0), simm16, imm32: Some(value) });
        };
        setreg(&mut a, hwreg(20, 0, 32), 0);
        setreg(&mut a, hwreg(21, 0, 32), 0x400);
        let denorm = if flush { 0xC } else { 0xF };
        if by_denorm_mode {
            a.inst(op("s_denorm_mode"), Fields::Sopp { simm16: denorm });
            a.inst(op("s_round_mode"), Fields::Sopp { simm16: 0 });
        } else {
            setreg(&mut a, hwreg(1, 0, 8), u32::from(denorm) << 4);
        }
        a.sopk("s_getreg_b32", Sgpr(10), hwreg(1, 0, 8));
        a.sopk("s_getreg_b32", Sgpr(11), hwreg(1, 4, 2));
        a.v("v_mov_b32", 1, &[Sgpr(10)]);
        a.v("v_mov_b32", 2, &[Sgpr(11)]);
        a.v("v_lshlrev_b32", 3, &[Int(4), v(0)]);
        a.v("v_mul_f32", 4, &[Literal(0x4040_0000), v(3)]);
        a.v("v_add_f32", 5, &[v(3), v(3)]);
        a.v("v_or_b32", 6, &[Literal(0x0080_0000), v(0)]);
        a.v("v_mul_f32", 7, &[Literal(0x3F00_0000), v(6)]);
        a.v("v_mov_b32", 8, &[Literal(0x0040_0000)]);
        a.v("v_mov_b32", 9, &[Literal(0x4000_0000)]);
        a.v("v_fmac_f32", 8, &[Literal(0x0080_0000), v(9)]);
        a.v("v_mov_b32", 11, &[Literal(0x0080_0000)]);
        a.inst(
            op("v_fmaak_f32"),
            Fields::Valu(Valu {
                enc: Some(ValuEnc::Vop2),
                vdst: 10,
                src: [Some(v(11)), Some(v(9)), None],
                k: Some(0x0040_0000),
                ..Valu::default()
            }),
        );
        out.push(Case {
            pixel: None,
            name: format!("mode-{name}"),
            code: a.finish(),
            wave,
            threads: 64,
            groups: 1,
            user_data: Vec::new(),
            dump: vec![v(1), v(2), v(4), v(5), v(7), v(8), v(10)],
            floats: vec![false, false, true, true, true, true, true],
            memory: Vec::new(),
            images: Vec::new(),
        });
    }
    out
}

/// A case of the images `images`: their T#s in a table at [`IMAGE_TABLE`], whose address is `s0`, and their texels after
/// it, each texel's bytes a pattern with no float NaNs or infinities.
fn image_case(name: String, wave: Wave, code: Vec<u32>, images: Vec<Image>, dump: Vec<Operand>, floats: Vec<bool>) -> Case {
    let table: Vec<u8> = images.iter().flat_map(|i| i.descriptor()).flat_map(u32::to_le_bytes).collect();
    let mut memory = vec![(IMAGE_TABLE, table)];
    for (k, image) in images.iter().enumerate() {
        let texels = (0..image.bytes()).map(|b| texel_byte(k as u32, b as u32)).collect();
        memory.push((image.address, texels));
    }
    Case { name, code, pixel: None, wave, threads: 64, groups: 1, user_data: vec![IMAGE_TABLE as u32], dump, floats, memory, images }
}

/// Byte `b` of image `k`'s texels in an [`image_case`]: 0x20 to 0x5F, so no float is a NaN or an infinity, and
/// different at the same place of another 64, 1024 or 4096 bytes, so a test tells rows, slices and faces apart.
pub fn texel_byte(k: u32, b: u32) -> u8 {
    (b * 37 + (b >> 6) * 23 + (b >> 10) * 41 + (b >> 12) * 13 + k * 11 + 5) as u8 & 0x3F | 0x20
}

/// Image `k` of a case, its texels at [`IMAGE_TEXELS`] plus `k` times 64 KiB.
fn image(k: u64, format: u32, dim: u8, size: [u32; 3], written: bool) -> Image {
    Image { format, dim, size, address: IMAGE_TEXELS + k * 0x1_0000, written }
}

/// Loads and stores of images of each dimension, the coordinates `v1 = t & 7`, `v2 = t >> 3` and `v3 = t >> 4` for
/// thread `t`, so some fall outside each image; the T#s come from the table at `s0` through a copy of the address. Then
/// loads from images the program stores to (typed UAV loads), each lane reading its own texel before and after its
/// store, and one outside the image; the first image's T# picks Z, Y, X and 1, which a write view leaves to the shader.
/// Then the same through T#s read at SGPR offsets, which the translation tells apart from the store's as it runs: one
/// names the stored image, one an image only read; and mip loads through each at level `v3` (0 for the first 16
/// lanes, past the images' one mip for the rest), the stored image's at level 0 through its write view (its X, Y and
/// Z only: past the level, a host read view gives 0 where the T#'s swizzle asks for 1). Then samples with static samplers (built as compilers build them:
/// `s_movk_i32`, `s_bfm_b32`, `s_mov_b64` and `s_mov_b32` of constants) at texel centres, inside and
/// outside the images: point with wrap, mirror and clamp, bilinear with clamp and an opaque white border, of 2D, 1D and
/// 2D array images of float formats, at level 0 and at a level past the image's one mip, and of an integer format.
/// Then samples like them in a pixel program at the level the derivatives pick (the images have one): `image_sample`
/// (also of the integer image), `image_sample_b` and `image_sample_d` of the 2D array; and `image_sample` and
/// `image_sample_b` (at levels -1 and 0.5: a constant V and half the U above) beside a store (out of the image) through
/// a T# read at an SGPR offset that names the stored image, filtered in the shader through its write view (bilinear
/// either way, as the reference has no derivatives to pick a level with); then the first three again with A16
/// addresses (the bias a half in its own VGPR, the derivatives 32-bit); last, `image_sample_d` beside the store at
/// the beside-store `image_sample`'s coordinates, its derivatives a sixteenth of a texel step (magnified) in even lanes
/// and four steps (minified) in odd ones, bilinear on the one level either way.
/// Then D16 and A16 loads and stores (of fewer than four channels, the rest written as 0) of unorm, uint and float
/// images. Then samples through T#s read at SGPR offsets beside a store (out of the image, so the texels stay as filled):
/// one names the stored image, filtered in the shader through its write view (bilinear with clamp, point with wrap,
/// bilinear with mirror and an opaque white border, and point when magnifying and bilinear when minifying, also by
/// `image_sample_l` at level 0 and 2.5, inside and outside the image), and one an image only read (point sampled: the
/// host's bilinear weights off texel centres round its own way); then gathers through the stored image's write view,
/// gathered in the shader: with clamp, with mirror and the border, and compared (less); and, by one lane in each wave
/// alone, four texels of a third image stored and then gathered through another T# of it, which only the write view
/// sees (a read view needn't see a store from the same dispatch), and compared samples of them filtered in the shader
/// (bilinear with clamp and less, off the texels' centres so each weight shows, at level 0, at the level 0 and from the
/// quad's derivatives, which pick nothing else as the image has one level and both filters are bilinear; point
/// with an opaque white border and less or equal, outside the image and on a texel equal to the reference); then,
/// through another T# of a fourth image (R16 UNORM) stored to outside it, compared samples that show the reference
/// clamped to [0, 1] (at an opaque white and an opaque black border) and both it and the texels compared as the
/// format's integers (equal to a texel's value plus 0.3 of a step), and a bilinear one; last, through a fifth image
/// (R16 UNORM, one texel 1.0) only read, the host's own compared sample and gather of its read view, equal to a texel
/// plus 0.3 of a step and less or equal from 1.5 to the 1.0 texel, which the reference models as D3D quantizes and
/// clamps the reference. Then each
/// 32-bit image atomic, returning the value before it and not, on uint, sint and float images (a
/// float image's in compare-exchange loops), one with A16, each lane at its own texel. Gathers come before the atomics:
/// one channel of an RGBA8 unorm and an RGBA8 uint image with wrap and with mirror and clamp, and of an R32 float 2D
/// array, plain and compared (less, and never) with a reference per lane, at coordinates inside and outside the images.
/// Then samples of two cubes (RGBA8 unorm and R32 float) at the face and coordinates `v_cubeid`, `v_cubesc` and
/// `v_cubetc` give each thread's [`cube_sample_directions`] entry, at texel centres: point and bilinear at level 0, at a
/// level, from the quad's and from given derivatives (a compute program's quads), and compared (less, and less or
/// equal) at level 0, at a level and from the quad's derivatives, eight lanes to a layer, so most layers are past the
/// last cube and read its last slice, face 5. Then samples of two cubes the program stores to (an R32 float one, by one
/// lane in each 32 at [`CUBE_STORES`] through its T# as a 2D array, and an RGBA8 unorm one out of it), through T#s read
/// at SGPR offsets, at [`cube_beside_store_coordinates`], off texel centres, at the faces' edges and corners and beside
/// them: filtered in the shader through the write views across the faces (bilinear, ignoring the S#'s border modes,
/// point, and point when magnifying and bilinear when minifying by `image_sample_l` at 0 and 2.5, and bilinear from the
/// quad's derivatives, plain and biased: a compute program's quads, the cube one level, and from given derivatives,
/// magnified in even lanes and minified in odd ones; and compared with 1.0, less, at
/// level 0, at a level and from the quad's derivatives, and less or equal point), and each face alone
/// where the S# disables the cube wrap (with clamp, with wrap and mirror, with an opaque white border); and of a third
/// cube only read, through the read view, point at texel centres. Then gathers with 6-bit texel offsets over the whole range (wrapping), at
/// level 0 and at a level the program sets to the constant 0, plain and compared, and compared samples of a 2D array;
/// then a compared gather with offsets, a compared sample at a level and a gather with offsets at level 0 again with A16
/// addresses, the offsets and the reference still 32-bit.
/// Last, in two groups, T#s loaded on paths each group takes differently ([`descriptor_paths`]), a load's and a store's,
/// and one split across two loads; then T#s spilled to VGPR lanes and read back, one loaded once and one on each path.
/// Then `image_get_lod` in a compute program's quads, each quad's coordinates a texel step of 0.5, 1, 2 or 4 apart: of a
/// 2D image of four levels and a 1D image with BASE_LEVEL 1, through an S# clamping to [0.5, 2.25]; of the 2D image
/// with the steps half as far in y, through that S# and an anisotropic one (2x, so the level drops by 1); of a 2D
/// array through an S# that forces unnormalized coordinates and has no mip filter; through an S# with a LOD bias of
/// -1; and with the steps a quarter as far in y through a 16x anisotropic S# (a ratio of exactly 4); then three of
/// those again with A16 coordinates.
/// Last, loads whose results only integer to float conversions read, so each takes the views its conversions name
/// (RGBA8 SINT through `_i32` ones, RGBA8 UINT through `_u32` ones, and two channels of the SINT one through a byte's
/// and an `_i32` one, which leave either), and a store of `v_cvt_f32_u32` results to an RGBA32 float image, which
/// takes the float view alone.
fn image_cases() -> Vec<Case> {
    use Operand::*;
    let v = Vgpr;
    let prologue = |a: &mut Asm, n: u8| {
        a.sop1("s_mov_b32", Sgpr(2), Sgpr(0));
        a.sop1("s_mov_b32", Sgpr(3), Literal((IMAGE_TABLE >> 32) as u32));
        for k in 0..n {
            a.smem("s_load_dwordx8", 8 + 8 * k, 2, 32 * i32::from(k), None);
        }
        a.inst(op("s_waitcnt"), Fields::Sopp { simm16: 0 });
        a.v("v_and_b32", 1, &[Int(7), v(0)]);
        a.v("v_lshrrev_b32", 2, &[Int(3), v(0)]);
        a.v("v_lshrrev_b32", 3, &[Int(4), v(0)]);
    };
    let pack = |a: &mut Asm, d: u8, x: Operand, y: Operand| {
        a.v("v_cvt_f16_f32", 254, &[x]);
        a.v("v_cvt_f16_f32", 255, &[y]);
        a.v("v_pack_b32_f16", d, &[v(254), v(255)]);
    };
    let mut out = Vec::new();
    for wave in [Wave::W32, Wave::W64] {
        let images = vec![
            image(0, 56, 1, [5, 3, 1], false),
            image(1, 20, 5, [4, 2, 3], false),
            image(2, 71, 0, [6, 1, 1], false),
            image(3, 64, 2, [3, 2, 2], false),
            image(4, 60, 4, [4, 1, 2], false),
        ];
        let mut a = Asm::new();
        prologue(&mut a, 5);
        a.image("image_load", 4, 1, 8, 0, 0xF, 1);
        a.image("image_load", 8, 1, 16, 0, 0x9, 5);
        a.image("image_load", 10, 1, 24, 0, 0xF, 0);
        a.image("image_load", 14, 1, 32, 0, 0x3, 2);
        a.image("image_load", 16, 1, 40, 0, 0xC, 4);
        a.image("image_load_mip", 18, 1, 8, 0, 0x1, 1);
        let floats = [true, true, true, true, false, false, true, true, true, true, true, true, false, false, true];
        out.push(image_case(format!("image-loads-{wave:?}"), wave, a.finish(), images, (4..19).map(v).collect(), floats.to_vec()));

        let images = vec![
            image(0, 75, 1, [4, 4, 1], true),
            image(1, 60, 5, [4, 2, 2], true),
            image(2, 22, 2, [2, 2, 2], true),
            image(3, 20, 0, [8, 1, 1], true),
        ];
        let mut a = Asm::new();
        prologue(&mut a, 4);
        a.v("v_mov_b32", 4, &[v(0)]);
        a.v("v_xor_b32", 5, &[Literal(0x5555), v(0)]);
        a.v("v_or_b32", 6, &[Literal(0x8000_0000), v(0)]);
        a.v("v_mov_b32", 7, &[Literal(0xABCD)]);
        a.v("v_add_nc_u32", 8, &[Literal(100), v(0)]);
        a.v("v_mov_b32", 9, &[Int(7)]);
        a.v("v_mov_b32", 10, &[Literal(200)]);
        a.v("v_mov_b32", 11, &[v(0)]);
        a.v("v_cvt_f32_u32", 12, &[v(0)]);
        a.image("image_store", 4, 1, 8, 0, 0xF, 1);
        a.image("image_store", 8, 1, 16, 0, 0xF, 5);
        a.image("image_store", 12, 1, 24, 0, 0xF, 2);
        a.image("image_store", 4, 0, 32, 0, 0xF, 0);
        out.push(image_case(format!("image-stores-{wave:?}"), wave, a.finish(), images, vec![v(4)], vec![false]));

        let images = vec![image(0, 60, 1, [8, 8, 1], true), image(1, 20, 1, [8, 8, 1], true), image(2, 75, 0, [64, 1, 1], true)];
        let mut a = Asm::new();
        prologue(&mut a, 3);
        a.image("image_load", 4, 1, 8, 0, 0xF, 1);
        for (d, s) in [(8, 5), (9, 6), (10, 7), (11, 4)] {
            a.v("v_mov_b32", d, &[v(s)]);
        }
        a.image("image_store", 8, 1, 8, 0, 0xF, 1);
        a.image("image_load", 12, 1, 8, 0, 0xF, 1);
        a.image("image_load", 16, 1, 16, 0, 0x1, 1);
        a.v("v_add_nc_u32", 17, &[v(16), v(0)]);
        for d in 18..21 {
            a.v("v_mov_b32", d, &[v(17)]);
        }
        a.image("image_store", 17, 1, 16, 0, 0xF, 1);
        a.image("image_load", 21, 1, 16, 0, 0x1, 1);
        a.image("image_load", 22, 0, 24, 0, 0xF, 0);
        for c in 0..4 {
            a.v("v_mul_f32", 26 + c, &[Float(crate::isa::InlineFloat::Two), v(22 + c)]);
        }
        a.image("image_store", 26, 0, 24, 0, 0xF, 0);
        a.image("image_load", 30, 0, 24, 0, 0xF, 0);
        a.v("v_add_nc_u32", 34, &[Int(8), v(1)]);
        a.v("v_mov_b32", 35, &[v(2)]);
        a.image("image_load", 36, 34, 8, 0, 0x1, 1);
        let dump: Vec<Operand> = [4, 5, 6, 7, 12, 13, 14, 15, 16, 21, 22, 23, 24, 25, 30, 31, 32, 33, 36].into_iter().map(v).collect();
        let floats = dump.iter().map(|o| matches!(o, Vgpr(22..=33))).collect();
        let mut case = image_case(format!("image-loads-of-stored-{wave:?}"), wave, a.finish(), images, dump, floats);
        case.memory[0].1[12..16].copy_from_slice(&(6u32 | 5 << 3 | 4 << 6 | 1 << 9 | 9 << 28).to_le_bytes());
        out.push(case);

        let images = vec![image(0, 60, 1, [8, 8, 1], true), image(1, 20, 1, [8, 8, 1], false)];
        let mut a = Asm::new();
        prologue(&mut a, 1);
        a.sop1("s_mov_b32", Sgpr(4), Int(0));
        a.sop1("s_mov_b32", Sgpr(5), Int(32));
        a.smem("s_load_dwordx8", 16, 2, 0, Some(Sgpr(4)));
        a.smem("s_load_dwordx8", 24, 2, 0, Some(Sgpr(5)));
        a.inst(op("s_waitcnt"), Fields::Sopp { simm16: 0 });
        a.image("image_load", 4, 1, 16, 0, 0xF, 1);
        for (d, s) in [(8, 5), (9, 6), (10, 7), (11, 4)] {
            a.v("v_mov_b32", d, &[v(s)]);
        }
        a.image("image_store", 8, 1, 8, 0, 0xF, 1);
        a.image("image_load", 12, 1, 16, 0, 0xF, 1);
        a.image("image_load", 16, 1, 24, 0, 0x1, 1);
        a.image("image_load_mip", 37, 1, 16, 0, 0x7, 1);
        a.image("image_load_mip", 41, 1, 24, 0, 0x1, 1);
        let dump: Vec<Operand> = [4, 5, 6, 7, 12, 13, 14, 15, 16, 37, 38, 39, 41].into_iter().map(v).collect();
        let floats = vec![false; dump.len()];
        let mut case = image_case(format!("image-loads-beside-stores-{wave:?}"), wave, a.finish(), images, dump, floats);
        case.memory[0].1[12..16].copy_from_slice(&(6u32 | 5 << 3 | 4 << 6 | 1 << 9 | 9 << 28).to_le_bytes());
        out.push(case);

        let images = vec![
            image(0, 56, 1, [4, 4, 1], false),
            image(1, 22, 0, [8, 1, 1], false),
            image(2, 71, 5, [4, 4, 2], false),
            image(3, 60, 1, [4, 4, 1], false),
        ];
        let mut a = Asm::new();
        prologue(&mut a, 4);
        a.sopk("s_movk_i32", Sgpr(48), 1 << 3 | 2 << 6);
        a.sop2("s_bfm_b32", Sgpr(49), Int(12), Int(12));
        a.sop1("s_mov_b64", Sgpr(50), Int(0));
        let bilinear = [2 | 6 << 3, 0xFFF << 12, 1 << 20 | 1 << 22, 2 << 30];
        for (k, x) in bilinear.into_iter().enumerate() {
            a.sop1("s_mov_b32", Sgpr(52 + k as u8), Literal(x));
        }
        a.v("v_and_b32", 40, &[Int(15), v(0)]);
        a.v("v_add_nc_u32", 40, &[Int(-4), v(40)]);
        a.v("v_lshrrev_b32", 41, &[Int(4), v(0)]);
        a.v("v_add_nc_u32", 41, &[Int(-1), v(41)]);
        for (d, s, scale) in [(42, 40, 0.25f32), (43, 41, 0.25), (44, 40, 0.125)] {
            a.v("v_cvt_f32_i32", d, &[v(s)]);
            a.v("v_add_f32", d, &[Float(crate::isa::InlineFloat::Half), v(d)]);
            a.v("v_mul_f32", d, &[Literal(scale.to_bits()), v(d)]);
        }
        a.v("v_mov_b32", 45, &[Float(crate::isa::InlineFloat::One)]);
        a.v("v_mov_b32", 46, &[v(42)]);
        a.v("v_mov_b32", 47, &[v(43)]);
        a.v("v_and_b32", 48, &[Int(1), v(0)]);
        a.v("v_cvt_f32_u32", 48, &[v(48)]);
        a.v("v_add_f32", 48, &[Literal(0.4f32.to_bits()), v(48)]);
        a.image("image_sample_lz", 4, 42, 8, 48, 0xF, 1);
        a.image("image_sample_lz", 8, 42, 8, 52, 0xF, 1);
        a.image("image_sample_l", 12, 44, 16, 48, 0x1, 0);
        a.image("image_sample_lz", 13, 46, 24, 52, 0xF, 5);
        a.image("image_sample_lz", 17, 42, 32, 48, 0xF, 1);
        let dump: Vec<Operand> = (4..21).map(v).collect();
        let floats = (4..21).map(|r| r < 17).collect();
        out.push(image_case(format!("image-samples-{wave:?}"), wave, a.finish(), images, dump, floats));
        let images = vec![
            image(0, 56, 1, [4, 4, 1], false),
            image(1, 22, 0, [8, 1, 1], false),
            image(2, 71, 5, [4, 4, 2], false),
            image(3, 60, 1, [4, 4, 1], false),
            image(4, 22, 1, [4, 4, 1], true),
        ];
        let mut a = Asm::new();
        prologue(&mut a, 5);
        a.sop1("s_mov_b32", Sgpr(6), Literal(128));
        a.smem("s_load_dwordx8", 64, 2, 0, Some(Sgpr(6)));
        a.inst(op("s_waitcnt"), Fields::Sopp { simm16: 0 });
        a.sopk("s_movk_i32", Sgpr(48), 1 << 3 | 2 << 6);
        a.sop2("s_bfm_b32", Sgpr(49), Int(12), Int(12));
        a.sop1("s_mov_b64", Sgpr(50), Int(0));
        let bilinear = [2 | 6 << 3, 0xFFF << 12, 1 << 20 | 1 << 22, 2 << 30];
        for (k, x) in bilinear.into_iter().enumerate() {
            a.sop1("s_mov_b32", Sgpr(52 + k as u8), Literal(x));
        }
        a.v("v_and_b32", 40, &[Int(15), v(0)]);
        a.v("v_add_nc_u32", 40, &[Int(-4), v(40)]);
        a.v("v_lshrrev_b32", 41, &[Int(4), v(0)]);
        a.v("v_add_nc_u32", 41, &[Int(-1), v(41)]);
        for (d, s, scale) in [(42, 40, 0.25f32), (43, 41, 0.25), (44, 40, 0.125)] {
            a.v("v_cvt_f32_i32", d, &[v(s)]);
            a.v("v_add_f32", d, &[Float(crate::isa::InlineFloat::Half), v(d)]);
            a.v("v_mul_f32", d, &[Literal(scale.to_bits()), v(d)]);
        }
        a.v("v_mov_b32", 45, &[Float(crate::isa::InlineFloat::One)]);
        a.v("v_mov_b32", 46, &[v(42)]);
        a.v("v_mov_b32", 47, &[v(43)]);
        a.v("v_and_b32", 48, &[Int(1), v(0)]);
        a.v("v_cvt_f32_u32", 48, &[v(48)]);
        a.v("v_add_f32", 48, &[Literal(0.4f32.to_bits()), v(48)]);
        a.v("v_mov_b32", 60, &[Literal(1.5f32.to_bits())]);
        a.v("v_mov_b32", 61, &[v(42)]);
        a.v("v_mov_b32", 62, &[v(43)]);
        for (k, x) in [0.25f32, 0.0, -0.125, 0.5].into_iter().enumerate() {
            a.v("v_mov_b32", 64 + k as u8, &[Literal(x.to_bits())]);
        }
        a.v("v_mov_b32", 68, &[v(46)]);
        a.v("v_mov_b32", 69, &[v(47)]);
        a.v("v_mov_b32", 70, &[v(48)]);
        a.image("image_sample", 4, 42, 8, 48, 0xF, 1);
        a.image("image_sample_b", 8, 60, 8, 52, 0xF, 1);
        a.image("image_sample_d", 12, 64, 24, 52, 0xF, 5);
        a.image("image_sample", 16, 42, 32, 48, 0xF, 1);
        a.v("v_mov_b32", 76, &[Literal(100)]);
        a.v("v_mov_b32", 77, &[Int(0)]);
        a.image("image_store", 76, 76, 40, 0, 0x1, 1);
        a.v("v_mul_f32", 81, &[Float(crate::isa::InlineFloat::Half), v(42)]);
        a.v("v_mov_b32", 82, &[Literal(0.375f32.to_bits())]);
        a.v("v_mov_b32", 80, &[Literal(1.5f32.to_bits())]);
        a.image("image_sample", 72, 81, 64, 52, 0xF, 1);
        a.image("image_sample_b", 76, 80, 64, 52, 0xF, 1);
        pack(&mut a, 84, v(42), v(43));
        a.v("v_mov_b32", 86, &[Literal(0x3E00)]);
        a.v("v_mov_b32", 87, &[v(84)]);
        for k in 0..4 {
            a.v("v_mov_b32", 88 + k, &[v(64 + k)]);
        }
        a.v("v_mov_b32", 92, &[v(84)]);
        pack(&mut a, 93, v(48), Int(0));
        a.image_a16("image_sample", 100, 84, 8, 48, 0xF, 1);
        a.image_a16("image_sample_b", 104, 86, 8, 52, 0xF, 1);
        a.image_a16("image_sample_d", 108, 88, 24, 52, 0xF, 5);
        a.v("v_and_b32", 146, &[Int(1), v(0)]);
        a.v("v_cvt_f32_u32", 146, &[v(146)]);
        a.v("v_mul_f32", 140, &[Literal(0.9375f32.to_bits()), v(146)]);
        a.v("v_add_f32", 140, &[Literal(0.0625f32.to_bits()), v(140)]);
        a.v("v_mov_b32", 141, &[Int(0)]);
        a.v("v_mov_b32", 142, &[Int(0)]);
        a.v("v_mov_b32", 143, &[v(140)]);
        a.v("v_mov_b32", 144, &[v(81)]);
        a.v("v_mov_b32", 145, &[v(82)]);
        a.image("image_sample_d", 112, 140, 64, 52, 0xF, 1);
        a.v("v_mov_b32", 44, &[Literal(2.0f32.to_bits())]);
        a.v("v_mov_b32", 71, &[Literal(0.5f32.to_bits())]);
        a.image("image_sample_cl", 120, 42, 8, 48, 0xF, 1);
        a.image("image_sample_d_cl", 124, 64, 24, 52, 0xF, 5);
        let dump: Vec<Operand> = (4..20).chain(72..80).chain(100..116).chain(120..128).map(v).collect();
        let floats = (4..20).map(|r| r < 16).chain([true; 32]).collect();
        let mut case = image_case(format!("image-samples-derived-{wave:?}"), wave, a.finish(), images, dump, floats);
        case.pixel = Some(Pixels { input_addr: 1 << 15, ..Default::default() });
        case.threads = crate::translate::PIXEL_DUMP_WIDTH;
        out.push(case);

        let images = vec![
            image(0, 56, 1, [8, 8, 1], false),
            image(1, 60, 1, [8, 8, 1], false),
            image(2, 22, 1, [8, 8, 1], true),
            image(3, 75, 1, [8, 8, 1], true),
        ];
        let mut a = Asm::new();
        prologue(&mut a, 4);
        a.v("v_lshlrev_b32", 50, &[Int(16), v(2)]);
        a.v("v_or_b32", 50, &[v(1), v(50)]);
        let d16 = |a: &mut Asm, name: &str, vdata: u8, srsrc: u8, dmask: u8, d16: bool| {
            let m = crate::isa::Mimg {
                dmask,
                dim: 1,
                unorm: false,
                glc: false,
                dlc: false,
                slc: false,
                r128: false,
                tfe: false,
                lwe: false,
                a16: true,
                d16,
                vaddr: vec![50],
                nsa: false,
                vdata,
                srsrc,
                ssamp: 0,
            };
            a.inst(op(name), Fields::Mimg(m));
        };
        d16(&mut a, "image_load", 4, 8, 0x7, true);
        d16(&mut a, "image_load", 6, 16, 0xB, true);
        d16(&mut a, "image_store", 4, 24, 0x1, true);
        d16(&mut a, "image_store", 6, 32, 0x9, true);
        d16(&mut a, "image_load", 12, 32, 0xF, false);
        d16(&mut a, "image_load", 16, 24, 0x1, false);
        let dump: Vec<Operand> = [4, 5, 6, 7, 12, 13, 14, 15, 16].into_iter().map(v).collect();
        let floats = dump.iter().map(|o| *o == v(16)).collect();
        out.push(image_case(format!("image-d16-a16-{wave:?}"), wave, a.finish(), images, dump, floats));

        let images = vec![
            image(0, 22, 1, [4, 4, 1], true),
            image(1, 56, 1, [4, 4, 1], false),
            image(2, 22, 1, [4, 4, 1], true),
            image(3, 7, 1, [4, 4, 1], true),
            image(4, 7, 1, [4, 4, 1], false),
        ];
        let mut a = Asm::new();
        prologue(&mut a, 1);
        a.sop1("s_mov_b32", Sgpr(4), Int(0));
        a.sop1("s_mov_b32", Sgpr(5), Int(32));
        a.smem("s_load_dwordx8", 16, 2, 0, Some(Sgpr(4)));
        a.smem("s_load_dwordx8", 24, 2, 0, Some(Sgpr(5)));
        a.inst(op("s_waitcnt"), Fields::Sopp { simm16: 0 });
        let samplers = [
            [2 | 2 << 3, 0xFFF << 12, 1 << 20 | 1 << 22, 0],
            [0, 0xFFF << 12, 0, 0],
            [1 | 6 << 3, 0xFFF << 12, 1 << 20 | 1 << 22, 2 << 30],
            [2 | 2 << 3, 0xFFF << 12, 1 << 22, 0],
        ];
        for (k, x) in samplers.into_iter().flatten().enumerate() {
            a.sop1("s_mov_b32", Sgpr(48 + k as u8), Literal(x));
        }
        a.v("v_mov_b32", 40, &[Literal(100)]);
        a.v("v_mov_b32", 41, &[Int(0)]);
        a.image("image_store", 40, 40, 8, 0, 0x1, 1);
        a.v("v_and_b32", 42, &[Int(7), v(0)]);
        a.v("v_add_nc_u32", 42, &[Int(-2), v(42)]);
        a.v("v_lshrrev_b32", 43, &[Int(3), v(0)]);
        a.v("v_and_b32", 43, &[Int(3), v(43)]);
        a.v("v_add_nc_u32", 43, &[Int(-1), v(43)]);
        for (d, scale) in [(42, 0.375f32), (43, 0.3125)] {
            a.v("v_cvt_f32_i32", d, &[v(d)]);
            a.v("v_mul_f32", d, &[Literal(scale.to_bits()), v(d)]);
        }
        a.image("image_sample_lz", 4, 42, 16, 48, 0xF, 1);
        a.image("image_sample_lz", 8, 42, 16, 52, 0xF, 1);
        a.image("image_sample_lz", 12, 42, 16, 56, 0xF, 1);
        a.image("image_sample_lz", 16, 42, 24, 52, 0x7, 1);
        for (d, lod) in [(20u8, 0.0f32), (24, 2.5)] {
            a.v("v_mov_b32", 46, &[v(42)]);
            a.v("v_mov_b32", 47, &[v(43)]);
            a.v("v_mov_b32", 48, &[Literal(lod.to_bits())]);
            a.image("image_sample_l", d, 46, 16, 60, 0xF, 1);
        }
        a.image("image_sample_l", 28, 46, 24, 52, 0xF, 1);
        a.image("image_gather4_lz", 32, 42, 16, 48, 0x1, 1);
        a.image("image_gather4_lz", 36, 42, 16, 56, 0x2, 1);
        for (k, x) in [2 | 2 << 3 | 1 << 12, 0xFFF << 12, 0, 0].into_iter().enumerate() {
            a.sop1("s_mov_b32", Sgpr(64 + k as u8), Literal(x));
        }
        a.v("v_mov_b32", 69, &[Literal(0.2f32.to_bits())]);
        a.v("v_mov_b32", 70, &[v(42)]);
        a.v("v_mov_b32", 71, &[v(43)]);
        a.image("image_gather4_c_lz", 64, 69, 16, 64, 0x1, 1);
        a.sop1("s_mov_b32", Sgpr(6), Literal(64));
        a.smem("s_load_dwordx8", 72, 2, 0, Some(Sgpr(6)));
        a.smem("s_load_dwordx8", 80, 2, 64, None);
        a.inst(op("s_waitcnt"), Fields::Sopp { simm16: 0 });
        for r in (72..76).chain(100..109) {
            a.v("v_mov_b32", r, &[Literal((-1.0f32).to_bits())]);
        }
        let exec = if wave == Wave::W32 { "s_mov_b32" } else { "s_mov_b64" };
        a.sop1(exec, Sgpr(88), ExecLo);
        a.sop1(exec, ExecLo, Int(1));
        for (k, (x, y)) in [(0, 0), (1, 0), (0, 1), (1, 1)].into_iter().enumerate() {
            a.v("v_mov_b32", 76, &[Int(x)]);
            a.v("v_mov_b32", 77, &[Int(y)]);
            a.v("v_mov_b32", 78, &[Literal((k as f32 + 1.5).to_bits())]);
            a.image("image_store", 78, 76, 80, 0, 0x1, 1);
        }
        a.v("v_mov_b32", 76, &[Literal(0.25f32.to_bits())]);
        a.v("v_mov_b32", 77, &[Literal(0.25f32.to_bits())]);
        a.image("image_gather4_lz", 72, 76, 72, 48, 0x1, 1);
        let compared = [
            (92, [2 | 2 << 3 | 1 << 12, 0xFFF << 12, 1 << 20 | 1 << 22, 0]),
            (96, [6 | 2 << 3 | 3 << 12, 0xFFF << 12, 0, 2 << 30]),
            (100, [6 | 2 << 3 | 6 << 12, 0xFFF << 12, 0, 1 << 30]),
            (64, [2 | 2 << 3 | 2 << 12, 0xFFF << 12, 0, 0]),
        ];
        for (at, words) in compared {
            for (k, x) in words.into_iter().enumerate() {
                a.sop1("s_mov_b32", Sgpr(at + k as u8), Literal(x));
            }
        }
        let sample = |a: &mut Asm, name: &str, vdst: u8, ssamp: u8, reference: f32, x: f32, y: f32| {
            for (r, value) in [(90, reference), (91, x), (92, y), (93, 0.0)] {
                a.v("v_mov_b32", r, &[Literal(value.to_bits())]);
            }
            a.image(name, vdst, 90, 72, ssamp, 0x1, 1);
        };
        sample(&mut a, "image_sample_c_lz", 100, 92, 3.0, 0.3, 0.2);
        sample(&mut a, "image_sample_c_l", 101, 92, 2.0, 0.3, 0.2);
        sample(&mut a, "image_sample_c_lz", 102, 96, 1.0, -0.1, 0.2);
        sample(&mut a, "image_sample_c_l", 103, 96, 2.5, 0.3, 0.2);
        sample(&mut a, "image_sample_c", 108, 92, 3.0, 0.3, 0.2);
        a.smem("s_load_dwordx8", 80, 2, 96, None);
        a.inst(op("s_waitcnt"), Fields::Sopp { simm16: 0 });
        a.image("image_store", 78, 40, 80, 0, 0x1, 1);
        a.sop1("s_mov_b32", Sgpr(6), Literal(96));
        a.smem("s_load_dwordx8", 72, 2, 0, Some(Sgpr(6)));
        a.inst(op("s_waitcnt"), Fields::Sopp { simm16: 0 });
        let (row, _) = linear_pitches(4, 4, 2);
        let texel = u32::from(texel_byte(3, row + 2)) | u32::from(texel_byte(3, row + 3)) << 8;
        sample(&mut a, "image_sample_c_lz", 104, 96, 1.5, -0.1, 0.2);
        sample(&mut a, "image_sample_c_lz", 105, 100, -0.5, -0.1, 0.2);
        sample(&mut a, "image_sample_c_lz", 106, 64, (texel as f32 + 0.3) / 65535.0, 0.375, 0.375);
        sample(&mut a, "image_sample_c_l", 107, 92, 0.16, 0.3, 0.2);
        a.sop1(exec, ExecLo, Sgpr(88));
        a.smem("s_load_dwordx8", 72, 2, 128, None);
        a.inst(op("s_waitcnt"), Fields::Sopp { simm16: 0 });
        let texel = u32::from(texel_byte(4, row + 2)) | u32::from(texel_byte(4, row + 3)) << 8;
        let step = (texel as f32 + 0.3) / 65535.0;
        sample(&mut a, "image_sample_c_lz", 109, 64, step, 0.375, 0.375);
        sample(&mut a, "image_sample_c_lz", 110, 96, 1.5, 0.625, 0.375);
        sample(&mut a, "image_gather4_c_lz", 111, 64, step, 0.5, 0.5);
        sample(&mut a, "image_gather4_c_lz", 115, 96, 1.5, 0.5, 0.5);
        let dump: Vec<Operand> = (4..19).chain(20..40).chain(64..68).chain(72..76).chain(100..119).map(v).collect();
        let floats = vec![true; dump.len()];
        let mut case = image_case(format!("image-samples-beside-stores-{wave:?}"), wave, a.finish(), images, dump, floats);
        let four = case.memory.iter_mut().find(|(at, _)| *at == IMAGE_TEXELS + 4 * 0x1_0000).expect("the fourth image's texels");
        four.1[row as usize + 4..row as usize + 6].fill(0xFF);
        out.push(case);

        let images = vec![image(0, 56, 1, [4, 4, 1], false), image(1, 60, 1, [4, 4, 1], false), image(2, 22, 5, [4, 4, 2], false)];
        let mut a = Asm::new();
        prologue(&mut a, 3);
        let samplers = [
            [0, 0xFFF << 12, 0, 0],
            [1 | 2 << 3, 0xFFF << 12, 0, 0],
            [2 | 2 << 3 | 1 << 12, 0xFFF << 12, 0, 0],
            [2 | 2 << 3, 0xFFF << 12, 0, 0],
        ];
        for (k, x) in samplers.into_iter().flatten().enumerate() {
            a.sop1("s_mov_b32", Sgpr(48 + k as u8), Literal(x));
        }
        a.v("v_and_b32", 42, &[Int(7), v(0)]);
        a.v("v_add_nc_u32", 42, &[Int(-2), v(42)]);
        a.v("v_lshrrev_b32", 43, &[Int(3), v(0)]);
        a.v("v_and_b32", 43, &[Int(3), v(43)]);
        a.v("v_add_nc_u32", 43, &[Int(-1), v(43)]);
        for d in [42, 43] {
            a.v("v_cvt_f32_i32", d, &[v(d)]);
            a.v("v_add_f32", d, &[Literal(0.25f32.to_bits()), v(d)]);
            a.v("v_mul_f32", d, &[Literal(0.25f32.to_bits()), v(d)]);
        }
        a.v("v_lshrrev_b32", 45, &[Int(1), v(0)]);
        a.v("v_and_b32", 45, &[Int(3), v(45)]);
        a.v("v_cvt_f32_u32", 45, &[v(45)]);
        a.v("v_mul_f32", 45, &[Literal(0.25f32.to_bits()), v(45)]);
        a.v("v_mov_b32", 46, &[v(42)]);
        a.v("v_mov_b32", 47, &[v(43)]);
        a.v("v_and_b32", 48, &[Int(1), v(0)]);
        a.v("v_cvt_f32_u32", 48, &[v(48)]);
        a.image("image_gather4_lz", 4, 42, 8, 48, 0x1, 1);
        a.image("image_gather4_lz", 8, 42, 8, 52, 0x4, 1);
        a.image("image_gather4_lz", 12, 42, 16, 48, 0x2, 1);
        a.image("image_gather4_c_lz", 16, 45, 24, 56, 0x1, 5);
        a.image("image_gather4_lz", 20, 46, 24, 52, 0x1, 5);
        a.image("image_gather4_c_lz", 24, 45, 24, 60, 0x1, 5);
        a.v("v_mov_b32", 50, &[v(42)]);
        a.v("v_mov_b32", 51, &[v(43)]);
        a.v("v_mov_b32", 52, &[Literal(2.5f32.to_bits())]);
        a.image("image_gather4_l", 28, 50, 8, 48, 0x1, 1);
        a.image("image_gather4_l", 32, 50, 8, 52, 0x2, 1);
        a.v("v_mov_b32", 49, &[Literal(1.5f32.to_bits())]);
        a.image("image_gather4_c_l", 36, 45, 24, 56, 0x1, 5);
        for (k, x) in [6 | 6 << 3, 0xFFF << 12, 0, 2 << 30].into_iter().enumerate() {
            a.sop1("s_mov_b32", Sgpr(64 + k as u8), Literal(x));
        }
        a.image("image_gather4_l", 40, 50, 8, 64, 0x1, 1);
        a.v("v_mov_b32", 53, &[Literal(0x3F | 2 << 8)]);
        a.v("v_mov_b32", 54, &[v(42)]);
        a.v("v_mov_b32", 55, &[v(43)]);
        a.v("v_mov_b32", 56, &[Literal(2.5f32.to_bits())]);
        a.image("image_gather4_l_o", 44, 53, 8, 52, 0x1, 1);
        a.image("image_gather4_l_o", 48, 53, 8, 64, 0x2, 1);
        let dump: Vec<Operand> = (4..52).map(v).collect();
        let floats = (4..52).map(|r| !(12..16).contains(&r)).collect();
        out.push(image_case(format!("image-gathers-{wave:?}"), wave, a.finish(), images, dump, floats));

        let images = vec![image(0, 56, 3, [4, 4, 12], false), image(1, 22, 3, [4, 4, 12], false)];
        let mut a = Asm::new();
        prologue(&mut a, 2);
        let samplers = [
            [2 | 2 << 3 | 2 << 6, 0xFFF << 12, 0, 0],
            [2 | 2 << 3 | 2 << 6, 0xFFF << 12, 1 << 20 | 1 << 22, 0],
            [2 | 2 << 3 | 2 << 6 | 1 << 12, 0xFFF << 12, 0, 0],
            [2 | 2 << 3 | 2 << 6 | 3 << 12, 0xFFF << 12, 1 << 20 | 1 << 22, 0],
        ];
        for (k, x) in samplers.into_iter().flatten().enumerate() {
            a.sop1("s_mov_b32", Sgpr(48 + k as u8), Literal(x));
        }
        a.v("v_lshlrev_b32", 25, &[Int(4), v(0)]);
        a.v("v_add_nc_u32", 25, &[Literal(CUBE_TABLE_OFFSET), v(25)]);
        a.global("global_load_dwordx3", 20, 0, 25, Some(Sgpr(2)), 0);
        a.inst(op("s_waitcnt"), Fields::Sopp { simm16: 0 });
        for (k, name) in ["v_cubeid_f32", "v_cubesc_f32", "v_cubetc_f32"].into_iter().enumerate() {
            a.v3(name, 26 + k as u8, None, &[v(20), v(21), v(22)], 0, 0);
        }
        for (d, s) in [(30, 27), (31, 28)] {
            a.v("v_mul_f32", d, &[Literal(0.25f32.to_bits()), v(s)]);
            a.v("v_add_f32", d, &[Literal(1.5f32.to_bits()), v(d)]);
        }
        a.v("v_lshrrev_b32", 33, &[Int(3), v(0)]);
        a.v("v_lshlrev_b32", 33, &[Int(3), v(33)]);
        a.v("v_cvt_f32_u32", 33, &[v(33)]);
        a.v("v_add_f32", 32, &[v(26), v(33)]);
        a.v("v_mov_b32", 33, &[Literal(0.75f32.to_bits())]);
        a.v("v_lshlrev_b32", 29, &[Int(20), v(0)]);
        a.v("v_add_nc_u32", 29, &[Literal(0x2C00_0000), v(29)]);
        for (k, x) in [0.01f32, -0.02, 0.03, 0.01].into_iter().enumerate() {
            a.v("v_mov_b32", 40 + k as u8, &[Literal(x.to_bits())]);
        }
        for k in 0..3 {
            a.v("v_mov_b32", 44 + k, &[v(30 + k)]);
        }
        a.image("image_sample_lz", 4, 30, 8, 48, 0xF, 3);
        a.image("image_sample_lz", 8, 30, 8, 52, 0xF, 3);
        a.image("image_sample_l", 12, 30, 8, 52, 0x1, 3);
        a.image("image_sample_c_lz", 13, 29, 16, 56, 0x1, 3);
        a.image("image_sample_c_l", 14, 29, 16, 60, 0x1, 3);
        a.image("image_sample", 15, 30, 8, 52, 0x2, 3);
        a.image("image_sample_d", 16, 40, 8, 52, 0x4, 3);
        a.image("image_sample_c", 17, 29, 16, 60, 0x1, 3);
        let dump: Vec<Operand> = (4..18).map(v).collect();
        let floats = vec![true; dump.len()];
        let mut case = image_case(format!("image-cubes-{wave:?}"), wave, a.finish(), images, dump, floats);
        let directions: Vec<u8> =
            cube_sample_directions().into_iter().flat_map(|d| [d[0], d[1], d[2], 0.0]).flat_map(f32::to_le_bytes).collect();
        case.memory.push((IMAGE_TABLE + u64::from(CUBE_TABLE_OFFSET), directions));
        out.push(case);

        let images = vec![image(0, 22, 3, [4, 4, 12], true), image(1, 56, 3, [4, 4, 12], true), image(2, 56, 3, [4, 4, 6], false)];
        let mut a = Asm::new();
        prologue(&mut a, 3);
        for (k, offset) in [0, 32, 64].into_iter().enumerate() {
            a.sop1("s_mov_b32", Sgpr(4 + k as u8), Literal(offset));
            a.smem("s_load_dwordx8", 32 + 8 * k as u8, 2, 0, Some(Sgpr(4 + k as u8)));
        }
        let samplers = [
            [6 | 6 << 3 | 6 << 6, 0xFFF << 12, 1 << 20 | 1 << 22, 2 << 30],
            [0, 0xFFF << 12, 0, 0],
            [2 | 2 << 3 | 2 << 6 | 1 << 28, 0xFFF << 12, 1 << 20 | 1 << 22, 0],
            [1 << 3 | 2 << 6 | 1 << 28, 0xFFF << 12, 1 << 20 | 1 << 22, 0],
            [6 | 6 << 3 | 1 << 28, 0xFFF << 12, 1 << 20 | 1 << 22, 2 << 30],
            [2 | 2 << 3 | 2 << 6, 0xFFF << 12, 1 << 22, 0],
            [6 | 6 << 3 | 1 << 12, 0xFFF << 12, 1 << 20 | 1 << 22, 2 << 30],
            [3 << 12, 0xFFF << 12, 0, 0],
        ];
        for (k, x) in samplers.into_iter().flatten().enumerate() {
            a.sop1("s_mov_b32", Sgpr(64 + k as u8), Literal(x));
        }
        a.v("v_lshlrev_b32", 59, &[Int(5), v(0)]);
        a.v("v_add_nc_u32", 59, &[Literal(CUBE_TABLE_OFFSET), v(59)]);
        a.global("global_load_dwordx4", 60, 0, 59, Some(Sgpr(2)), 0);
        a.global("global_load_dwordx4", 64, 0, 59, Some(Sgpr(2)), 16);
        a.inst(op("s_waitcnt"), Fields::Sopp { simm16: 0 });
        let exec = if wave == Wave::W32 { "s_mov_b32" } else { "s_mov_b64" };
        a.sop1(exec, Sgpr(96), ExecLo);
        a.sop1("s_mov_b32", ExecLo, Int(1));
        if wave == Wave::W64 {
            a.sop1("s_mov_b32", ExecHi, Int(1));
        }
        for (k, (x, y, slice)) in CUBE_STORES.into_iter().enumerate() {
            a.v("v_mov_b32", 76, &[Int(x)]);
            a.v("v_mov_b32", 77, &[Int(y)]);
            a.v("v_mov_b32", 78, &[Int(slice)]);
            a.v("v_mov_b32", 79, &[Literal((k as f32 * 0.75 - 2.0).to_bits())]);
            a.image("image_store", 79, 76, 8, 0, 0x1, 5);
        }
        a.v("v_mov_b32", 76, &[Literal(100)]);
        for r in 80..84 {
            a.v("v_mov_b32", r, &[Int(0)]);
        }
        a.image("image_store", 80, 76, 16, 0, 0xF, 5);
        a.sop1(exec, ExecLo, Sgpr(96));
        a.image("image_sample_lz", 4, 60, 32, 64, 0x1, 3);
        a.image("image_sample_lz", 5, 60, 32, 68, 0x1, 3);
        a.image("image_sample_l", 6, 60, 40, 84, 0xF, 3);
        a.image("image_sample_lz", 10, 60, 40, 72, 0xF, 3);
        a.image("image_sample_lz", 14, 60, 40, 76, 0xF, 3);
        a.image("image_sample_lz", 18, 60, 40, 80, 0xF, 3);
        a.image("image_sample_lz", 22, 60, 40, 64, 0xF, 3);
        a.image("image_sample_lz", 26, 64, 48, 68, 0xF, 3);
        a.image("image_sample_l", 30, 60, 32, 64, 0x1, 3);
        a.v("v_mov_b32", 59, &[Float(crate::isa::InlineFloat::Half)]);
        a.image("image_sample", 31, 60, 32, 64, 0x1, 3);
        a.image("image_sample_b", 32, 59, 32, 64, 0x1, 3);
        a.v("v_mov_b32", 59, &[Float(crate::isa::InlineFloat::One)]);
        a.image("image_sample_c_lz", 33, 59, 32, 88, 0x1, 3);
        a.image("image_sample_c_l", 34, 59, 32, 88, 0x1, 3);
        a.image("image_sample_c", 35, 59, 32, 88, 0x1, 3);
        a.image("image_sample_c_lz", 36, 59, 32, 92, 0x1, 3);
        a.v("v_and_b32", 107, &[Int(1), v(0)]);
        a.v("v_cvt_f32_u32", 107, &[v(107)]);
        a.v("v_mul_f32", 100, &[Literal(1.984375f32.to_bits()), v(107)]);
        a.v("v_add_f32", 100, &[Literal(0.015625f32.to_bits()), v(100)]);
        a.v("v_mov_b32", 101, &[Int(0)]);
        a.v("v_mov_b32", 102, &[Int(0)]);
        a.v("v_mov_b32", 103, &[v(100)]);
        for k in 0..3 {
            a.v("v_mov_b32", 104 + k, &[v(60 + k)]);
        }
        a.image("image_sample_d", 37, 100, 32, 64, 0x1, 3);
        let dump: Vec<Operand> = (4..38).map(v).collect();
        let floats = vec![true; dump.len()];
        let mut case = image_case(format!("image-written-cubes-{wave:?}"), wave, a.finish(), images, dump, floats);
        let coordinates: Vec<u8> = cube_beside_store_coordinates().into_iter().flatten().flat_map(f32::to_le_bytes).collect();
        case.memory.push((IMAGE_TABLE + u64::from(CUBE_TABLE_OFFSET), coordinates));
        out.push(case);

        let images = vec![image(0, 56, 1, [4, 4, 1], false), image(1, 22, 5, [4, 4, 2], false)];
        let mut a = Asm::new();
        prologue(&mut a, 2);
        let samplers = [
            [0, 0xFFF << 12, 0, 0],
            [1 | 2 << 3, 0xFFF << 12, 0, 0],
            [2 | 2 << 3 | 1 << 12, 0xFFF << 12, 0, 0],
            [2 | 2 << 3 | 3 << 12, 0xFFF << 12, 1 << 20 | 1 << 22, 0],
        ];
        for (k, x) in samplers.into_iter().flatten().enumerate() {
            a.sop1("s_mov_b32", Sgpr(48 + k as u8), Literal(x));
        }
        a.v("v_and_b32", 41, &[Int(63), v(0)]);
        a.v("v_add_nc_u32", 41, &[Literal(-32i32 as u32), v(41)]);
        a.v("v_and_b32", 41, &[Literal(0x3F), v(41)]);
        a.v("v_lshrrev_b32", 42, &[Int(3), v(0)]);
        a.v("v_add_nc_u32", 42, &[Int(-4), v(42)]);
        a.v("v_and_b32", 42, &[Literal(0x3F), v(42)]);
        a.v("v_lshlrev_b32", 42, &[Int(8), v(42)]);
        a.v("v_or_b32", 40, &[v(41), v(42)]);
        a.v("v_lshlrev_b32", 41, &[Int(20), v(0)]);
        a.v("v_add_nc_u32", 41, &[Literal(0x2C00_0000), v(41)]);
        a.v("v_and_b32", 42, &[Int(7), v(0)]);
        a.v("v_cvt_f32_u32", 42, &[v(42)]);
        a.v("v_add_f32", 42, &[Float(crate::isa::InlineFloat::Half), v(42)]);
        a.v("v_mul_f32", 42, &[Literal(0.125f32.to_bits()), v(42)]);
        a.v("v_lshrrev_b32", 43, &[Int(3), v(0)]);
        a.v("v_and_b32", 43, &[Int(7), v(43)]);
        a.v("v_cvt_f32_u32", 43, &[v(43)]);
        a.v("v_add_f32", 43, &[Float(crate::isa::InlineFloat::Half), v(43)]);
        a.v("v_mul_f32", 43, &[Literal(0.125f32.to_bits()), v(43)]);
        a.v("v_and_b32", 44, &[Int(1), v(0)]);
        a.v("v_cvt_f32_u32", 44, &[v(44)]);
        for (d, s) in [(50, 40), (51, 41), (52, 42), (53, 43), (54, 44)] {
            a.v("v_mov_b32", d, &[v(s)]);
        }
        for (d, s) in [(56, 41), (57, 42), (58, 43), (59, 44), (70, 40), (71, 42), (72, 43), (74, 41), (75, 42), (76, 43), (77, 44)] {
            a.v("v_mov_b32", d, &[v(s)]);
        }
        a.v("v_mov_b32", 60, &[Int(0)]);
        a.v("v_mov_b32", 73, &[Literal(0x8000_0000)]);
        a.v("v_mov_b32", 78, &[Literal(2.5f32.to_bits())]);
        a.image("image_gather4_lz_o", 4, 70, 8, 48, 0x1, 1);
        a.image("image_gather4_lz_o", 8, 70, 8, 52, 0x4, 1);
        a.image("image_gather4_l", 12, 71, 8, 48, 0x2, 1);
        a.image("image_gather4_l_o", 16, 70, 8, 52, 0x8, 1);
        a.image("image_gather4_c_lz_o", 20, 50, 16, 56, 0x1, 5);
        a.image("image_gather4_c_l", 24, 56, 16, 60, 0x1, 5);
        a.image("image_sample_c_lz", 28, 56, 16, 56, 0x1, 5);
        a.image("image_sample_c_l", 29, 74, 16, 60, 0x1, 5);
        a.image("image_sample_c", 30, 56, 16, 60, 0x1, 5);
        a.image("image_sample", 31, 42, 8, 52, 0xF, 1);
        a.v("v_mov_b32", 114, &[v(40)]);
        a.v("v_mov_b32", 115, &[v(41)]);
        pack(&mut a, 116, v(42), v(43));
        pack(&mut a, 117, v(44), Int(0));
        a.v("v_mov_b32", 124, &[v(41)]);
        a.v("v_mov_b32", 125, &[v(116)]);
        pack(&mut a, 126, v(44), Literal(2.5f32.to_bits()));
        a.v("v_mov_b32", 128, &[v(40)]);
        a.v("v_mov_b32", 129, &[v(116)]);
        a.v("v_mov_b32", 130, &[Literal(0x8000)]);
        a.image_a16("image_gather4_c_lz_o", 120, 114, 16, 56, 0x1, 5);
        a.image_a16("image_sample_c_l", 127, 124, 16, 60, 0x1, 5);
        a.image_a16("image_gather4_l_o", 132, 128, 8, 52, 0x8, 1);
        let dump: Vec<Operand> = (4..35).chain(120..124).chain([127]).chain(132..136).map(v).collect();
        let floats = vec![true; dump.len()];
        out.push(image_case(format!("image-offsets-and-compares-{wave:?}"), wave, a.finish(), images, dump, floats));

        let images = vec![image(0, 56, 1, [16, 16, 1], false), image(1, 56, 0, [32, 1, 1], false)];
        let mut a = Asm::new();
        prologue(&mut a, 2);
        a.sop2("s_or_b32", Sgpr(11), Sgpr(11), Literal(3 << 16));
        a.sop2("s_or_b32", Sgpr(19), Sgpr(19), Literal(1 << 12 | 3 << 16));
        let linear = 1 << 20 | 1 << 22 | 2 << 26;
        let samplers = [
            [0, 128 | 576 << 12, linear, 0],
            [1 << 9, 0xFFF << 12, 3 << 20 | 3 << 22 | 2 << 26, 0],
            [1 << 15, 0xFFF << 12, 0, 0],
            [0, 0xFFF << 12, linear | 0x3F00, 0],
            [4 << 9, 0xFFF << 12, 3 << 20 | 3 << 22 | 2 << 26, 0],
        ];
        for (n, words) in samplers.into_iter().enumerate() {
            for (k, x) in words.into_iter().enumerate() {
                a.sop1("s_mov_b32", Sgpr(48 + 4 * n as u8 + k as u8), Literal(x));
            }
        }
        a.v("v_and_b32", 20, &[Int(1), v(0)]);
        a.v("v_bfe_u32", 21, &[v(0), Int(1), Int(1)]);
        a.v("v_bfe_u32", 22, &[v(0), Int(2), Int(2)]);
        for (r, from, step) in [(20, 20, 1.0f32 / 32.0), (23, 21, 1.0 / 64.0), (28, 21, 1.0 / 128.0), (21, 21, 1.0 / 32.0)] {
            a.v("v_lshlrev_b32", r, &[v(22), v(from)]);
            a.v("v_cvt_f32_u32", r, &[v(r)]);
            a.v("v_mul_f32", r, &[Literal(step.to_bits()), v(r)]);
            a.v("v_add_f32", r, &[Literal(0.3125f32.to_bits()), v(r)]);
        }
        a.v("v_mov_b32", 24, &[v(20)]);
        a.v("v_mov_b32", 25, &[v(23)]);
        a.v("v_mov_b32", 27, &[v(20)]);
        a.image("image_get_lod", 4, 20, 8, 48, 0x3, 1);
        a.image("image_get_lod", 6, 20, 16, 48, 0x3, 0);
        a.image("image_get_lod", 8, 24, 8, 52, 0x3, 1);
        a.image("image_get_lod", 10, 24, 8, 48, 0x2, 1);
        a.image("image_get_lod", 11, 20, 8, 56, 0x3, 5);
        a.image("image_get_lod", 13, 20, 8, 60, 0x3, 1);
        a.image("image_get_lod", 15, 27, 8, 64, 0x2, 1);
        pack(&mut a, 30, v(20), v(21));
        pack(&mut a, 31, v(24), v(25));
        a.image_a16("image_get_lod", 32, 30, 8, 48, 0x3, 1);
        a.image_a16("image_get_lod", 34, 31, 8, 52, 0x3, 1);
        a.image_a16("image_get_lod", 36, 30, 8, 56, 0x3, 5);
        let dump: Vec<Operand> = (4..16).chain(32..38).map(v).collect();
        out.push(image_case(format!("image-lod-queries-{wave:?}"), wave, a.finish(), images, dump, vec![true; 18]));

        let images = vec![image(0, 20, 1, [8, 8, 1], true), image(1, 21, 1, [8, 8, 1], true), image(2, 22, 1, [8, 8, 1], true)];
        let mut a = Asm::new();
        prologue(&mut a, 3);
        a.v("v_lshlrev_b32", 50, &[Int(16), v(2)]);
        a.v("v_or_b32", 50, &[v(1), v(50)]);
        let atomic = |a: &mut Asm, name: &str, vdata: u8, srsrc: u8, glc: bool, a16: bool| {
            let m = crate::isa::Mimg {
                dmask: if name.ends_with("cmpswap") { 0x3 } else { 0x1 },
                dim: 1,
                unorm: true,
                glc,
                dlc: false,
                slc: false,
                r128: false,
                tfe: false,
                lwe: false,
                a16,
                d16: false,
                vaddr: vec![if a16 { 50 } else { 1 }],
                nsa: false,
                vdata,
                srsrc,
                ssamp: 0,
            };
            a.inst(op(name), Fields::Mimg(m));
        };
        a.v("v_add_nc_u32", 4, &[Int(5), v(0)]);
        a.v("v_mov_b32", 5, &[Int(3)]);
        a.v("v_mov_b32", 6, &[Literal(0xF0F0_F0F0)]);
        a.v("v_mov_b32", 7, &[Literal(0x0F0)]);
        a.v("v_mov_b32", 8, &[v(0)]);
        a.v("v_mov_b32", 9, &[Int(7)]);
        a.v("v_mov_b32", 10, &[Literal(0x4000_0000)]);
        a.v("v_mul_u32_u24", 11, &[Int(3), v(0)]);
        a.v("v_mov_b32", 12, &[v(0)]);
        a.v("v_mov_b32", 13, &[v(11)]);
        a.v("v_mov_b32", 24, &[Int(1)]);
        for r in 4..14 {
            a.v("v_mov_b32", r + 26, &[v(r)]);
        }
        for (name, vdata) in
            [("add", 4), ("sub", 5), ("and", 6), ("or", 7), ("xor", 8), ("umin", 9), ("umax", 10), ("swap", 11), ("cmpswap", 12)]
        {
            atomic(&mut a, &format!("image_atomic_{name}"), vdata, 8, true, false);
        }
        atomic(&mut a, "image_atomic_add", 24, 8, false, false);
        a.image("image_load", 14, 1, 8, 0, 0x1, 1);
        a.v("v_mov_b32", 20, &[Int(-5)]);
        a.v("v_mov_b32", 21, &[Literal(100)]);
        a.v("v_mov_b32", 22, &[Int(9)]);
        atomic(&mut a, "image_atomic_smin", 20, 16, true, false);
        atomic(&mut a, "image_atomic_smax", 21, 16, true, false);
        atomic(&mut a, "image_atomic_add", 22, 16, true, true);
        a.image("image_load", 23, 1, 16, 0, 0x1, 1);
        a.v("v_mov_b32", 40, &[Int(-5)]);
        a.v("v_mov_b32", 41, &[Literal(100)]);
        a.v("v_mov_b32", 42, &[Literal(1.5f32.to_bits())]);
        for (name, vdata) in [
            ("add", 30),
            ("sub", 31),
            ("and", 32),
            ("or", 33),
            ("xor", 34),
            ("umin", 35),
            ("umax", 36),
            ("swap", 37),
            ("cmpswap", 38),
            ("smin", 40),
            ("smax", 41),
            ("swap", 42),
        ] {
            atomic(&mut a, &format!("image_atomic_{name}"), vdata, 24, true, false);
        }
        a.image("image_load", 43, 1, 24, 0, 0x1, 1);
        let dump: Vec<Operand> = (4..15).chain(20..24).chain(30..39).chain(40..44).map(v).collect();
        let floats = vec![false; dump.len()];
        out.push(image_case(format!("image-atomics-{wave:?}"), wave, a.finish(), images, dump, floats));

        let images = vec![
            image(0, 56, 1, [4, 4, 1], false),
            image(1, 56, 1, [4, 4, 1], false),
            image(2, 20, 1, [8, 8, 1], true),
            image(3, 20, 1, [8, 8, 1], true),
            image(4, 22, 0, [8, 1, 1], false),
        ];
        let mut a = Asm::new();
        prologue(&mut a, 0);
        descriptor_paths(&mut a);
        a.inst(op("s_waitcnt"), Fields::Sopp { simm16: 0 });
        a.image("image_load", 4, 1, 8, 0, 0xF, 1);
        a.v("v_add_nc_u32", 8, &[Literal(1000), v(0)]);
        a.image("image_store", 8, 1, 16, 0, 0x1, 1);
        a.smem("s_load_dwordx4", 24, 2, 128, None);
        a.smem("s_load_dwordx4", 28, 2, 144, None);
        a.inst(op("s_waitcnt"), Fields::Sopp { simm16: 0 });
        a.image("image_load", 12, 1, 24, 0, 0x1, 0);
        let dump: Vec<Operand> = (4..8).chain([12]).map(v).collect();
        let floats = vec![true; dump.len()];
        let mut case = image_case(format!("image-descriptor-paths-{wave:?}"), wave, a.finish(), images, dump, floats);
        case.groups = 2;
        out.push(case.clone());

        let images = case.images.clone();
        let mut a = Asm::new();
        prologue(&mut a, 0);
        a.smem("s_load_dwordx8", 32, 2, 0, None);
        descriptor_paths(&mut a);
        a.inst(op("s_waitcnt"), Fields::Sopp { simm16: 0 });
        for k in 0..8u8 {
            a.v("v_writelane_b32", 60, &[Sgpr(32 + k), Int(k as i8)]);
            a.v("v_writelane_b32", 61, &[Sgpr(8 + k), Int(k as i8 + 8)]);
        }
        for k in (0..8u8).step_by(2) {
            a.sop1("s_mov_b64", Sgpr(32 + k), Int(0));
            a.sop1("s_mov_b64", Sgpr(8 + k), Int(0));
        }
        for k in 0..8u8 {
            a.v("v_readlane_b32", 40 + k, &[v(60), Int(k as i8)]);
            a.v("v_readlane_b32", 48 + k, &[v(61), Int(k as i8 + 8)]);
        }
        a.sop1("s_mov_b64", Sgpr(56), Sgpr(48));
        a.sop1("s_mov_b64", Sgpr(58), Sgpr(50));
        a.sop1("s_mov_b64", Sgpr(60), Sgpr(52));
        a.sop1("s_mov_b64", Sgpr(62), Sgpr(54));
        a.image("image_load", 4, 1, 40, 0, 0xF, 1);
        a.image("image_load", 8, 1, 56, 0, 0xF, 1);
        a.v("v_add_nc_u32", 12, &[Literal(2000), v(0)]);
        a.image("image_store", 12, 1, 16, 0, 0x1, 1);
        let dump: Vec<Operand> = (4..12).map(v).collect();
        let floats = vec![true; dump.len()];
        let mut case = image_case(format!("image-descriptor-spills-{wave:?}"), wave, a.finish(), images, dump, floats);
        case.groups = 2;
        out.push(case);

        let images = vec![image(0, 61, 1, [8, 8, 1], false), image(1, 60, 1, [8, 8, 1], false), image(2, 77, 1, [8, 8, 1], true)];
        let mut a = Asm::new();
        prologue(&mut a, 3);
        a.image("image_load", 4, 1, 8, 0, 0xF, 1);
        a.image("image_load", 8, 1, 16, 0, 0xF, 1);
        a.image("image_load", 12, 1, 8, 0, 0x3, 1);
        for c in 0..4 {
            a.v("v_cvt_f32_i32", 20 + c, &[v(4 + c)]);
            a.v("v_cvt_f32_u32", 24 + c, &[v(8 + c)]);
            a.v("v_cvt_f32_u32", 30 + c, &[v(c)]);
        }
        a.v("v_cvt_f32_ubyte0", 28, &[v(12)]);
        a.v("v_cvt_f32_i32", 29, &[v(13)]);
        a.image("image_store", 30, 1, 24, 0, 0xF, 1);
        let dump: Vec<Operand> = (20..30).map(v).collect();
        let floats = vec![true; dump.len()];
        out.push(image_case(format!("image-classes-from-use-{wave:?}"), wave, a.finish(), images, dump, floats));
    }
    out
}

/// Where the cube case's directions are, past the T#s at [`IMAGE_TABLE`]: 16 bytes a thread.
pub const CUBE_TABLE_OFFSET: u32 = 0x8000;

/// The direction thread `t` of the cube case samples in: its major axis `t % 3`, of length 2 and negative for odd
/// `t / 3`, the other two (in x, y, z order) `((t >> 1) & 3) - 1.5` and `((t >> 3) & 3) - 1.5`, each a texel's centre on
/// a face 4 texels wide.
pub fn cube_sample_directions() -> Vec<[f32; 3]> {
    (0..64u32)
        .map(|t| {
            let (axis, sign) = (t % 3, if (t / 3) % 2 == 0 { 2.0 } else { -2.0 });
            let (a, b) = (((t >> 1) & 3) as f32 - 1.5, ((t >> 3) & 3) as f32 - 1.5);
            match axis {
                0 => [sign, a, b],
                1 => [a, sign, b],
                _ => [a, b, sign],
            }
        })
        .collect()
}

/// The texels (column, row and slice) of the first cube the cube-beside-stores case stores to, each a corner or edge
/// texel of a face of either cube, beside the edges and corners its samples cross.
pub const CUBE_STORES: [(i8, i8, i8); 8] = [(0, 0, 0), (3, 0, 0), (3, 3, 1), (0, 3, 2), (3, 0, 4), (0, 1, 5), (3, 3, 7), (0, 0, 10)];

/// Where thread `t` of the cube-beside-stores case samples: the face coordinates `s` and `t` (each `1 + u` with `u`
/// the `t & 7`th and `(t >> 3) & 7`th of [`CUBE_ACROSS`]), the face `t % 6` of cube `(t / 6) & 1` (eight faces to a
/// cube) and the level, 0 or 2.5; then the same at the centre of the texel under them and 0.
pub fn cube_beside_store_coordinates() -> Vec<[f32; 8]> {
    (0..64u32)
        .map(|t| {
            let (u, v) = (CUBE_ACROSS[(t & 7) as usize], CUBE_ACROSS[(t >> 3 & 7) as usize]);
            let id = (t % 6 + 8 * ((t / 6) & 1)) as f32;
            let level = if t & 1 == 0 { 0.0 } else { 2.5 };
            let centre = |u: f32| 1.0 + ((u * 4.0).floor().min(3.0) + 0.5) / 4.0;
            [1.0 + u, 1.0 + v, id, level, centre(u), centre(v), id, 0.0]
        })
        .collect()
}

/// The places across a cube face 4 texels wide the cube-beside-stores case samples at: its edges, beside them (where a
/// bilinear footprint reaches the face beside) and inside, none at a texel's centre.
pub const CUBE_ACROSS: [f32; 8] = [0.0, 1.0 / 64.0, 7.0 / 64.0, 21.0 / 64.0, 37.0 / 64.0, 50.0 / 64.0, 63.0 / 64.0, 1.0];

/// T#s loaded on two paths, picked by the group (`s1`): group 0's `s[8:15]` is the table's image 0 and `s[16:23]` its
/// image 2, every other group's images 1 and 3, so the translation follows which load reached each as the program runs.
fn descriptor_paths(a: &mut Asm) {
    use Operand::*;
    let (other, join) = (a.label(), a.label());
    a.sopc("s_cmp_eq_u32", Sgpr(1), Int(0));
    a.branch("s_cbranch_scc1", other);
    a.smem("s_load_dwordx8", 8, 2, 32, None);
    a.smem("s_load_dwordx8", 16, 2, 96, None);
    a.branch("s_branch", join);
    a.place(other);
    a.smem("s_load_dwordx8", 8, 2, 0, None);
    a.smem("s_load_dwordx8", 16, 2, 64, None);
    a.place(join);
}

/// Constants after the code, read through `s_getpc_b64` as consoles' compilers place them: the code itself is title
/// memory at [`CODE_ADDRESS`], and the constants sit past the 4 GiB boundary above it.
fn pc_relative() -> Vec<Case> {
    use Operand::*;
    let program = |to_data: u32| {
        let mut a = Asm::new();
        a.sop1("s_getpc_b64", Sgpr(4), Null);
        a.sop2("s_add_u32", Sgpr(4), Sgpr(4), Literal(to_data));
        a.sop2("s_addc_u32", Sgpr(5), Sgpr(5), Int(0));
        a.smem("s_load_dwordx2", 6, 4, 0, None);
        a.inst(op("s_waitcnt"), Fields::Sopp { simm16: 0 });
        a.v("v_mov_b32", 1, &[Sgpr(6)]);
        a.v("v_mov_b32", 2, &[Sgpr(7)]);
        a.v("v_mov_b32", 3, &[Sgpr(4)]);
        a.v("v_mov_b32", 4, &[Sgpr(5)]);
        a.finish()
    };
    let len = program(0).len() as u32;
    let mut code = program(4 * len - 4);
    code.extend([0x1234_5678, 0x9ABC_DEF0]);
    let bytes: Vec<u8> = code.iter().flat_map(|w| w.to_le_bytes()).collect();
    [Wave::W32, Wave::W64]
        .into_iter()
        .map(|wave| Case {
            name: format!("getpc-{wave:?}"),
            code: code.clone(),
            pixel: None,
            wave,
            threads: 64,
            groups: 1,
            user_data: Vec::new(),
            dump: (1..5).map(Vgpr).collect(),
            floats: vec![false; 4],
            memory: vec![(CODE_ADDRESS, bytes.clone())],
            images: Vec::new(),
        })
        .collect()
}
