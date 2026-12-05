//! The pipeline record (L3, docs/core/ARCHITECTURE.md section 7): per title, each pipeline a run built, in the order its
//! first draw or dispatch bound it, with everything its build translated (each program as its pipeline took it, the
//! graphics state and the V# words the bind read), and each static sampler where the run placed it. `xsemu-core
//! warm-up` builds from it outside the game, and the next run places the samplers where the record says before the
//! title makes any, so a program translates to the same DXIL in both and every cache keyed on that DXIL hits.
//!
//! One file per title in the run's sandbox, only ever appended to: a frame per program, pipeline and sampler, each
//! written once a file and checked by a digest of its bytes. A run that is killed part way leaves at most one torn
//! frame at the end, which the next open cuts off. On Windows one run writes it at a time: another run of the title
//! places the samplers it holds and records nothing. Nothing leaves the PC. Plain Rust.
//!
//! ```text
//! file   "XPR2", then frames
//! frame  u8 kind, u32 payload length, payload, the first 8 bytes of the MD5 of kind, length and payload
//!        1 program:  the program as `codec.rs` writes it, its parameter links (u8 some, pairs), its attributes, its name,
//!                    u8 whether it traces rays
//!        2 pipeline: u64 its place in bind order (taken when the bind asks for its build, after every place the
//!                    record held when the run opened it), u8 0 compute (program digest, threads) or 1 graphics (state, u8 serialized, stages and their
//!                    program digests), then the shape: each program's known words
//!        3 sampler:  the S#'s 4 words and its sampler heap index
//! ```

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use xsemu_shader::container::NativeProgram;
use xsemu_shader::dxil::md5::md5;
use xsemu_shader::translate::{Attribute, Known};
use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

use codec::{Reader, Writer};

use super::graphics::{Blend, Bytecode, DepthStencil, Face, Graphics, Rasterizer, Stage, TargetBlend};

mod codec;

const MAGIC: &[u8; 4] = b"XPR2";
const PROGRAM: u8 = 1;
const PIPELINE: u8 = 2;
const SAMPLER: u8 = 3;
const CHECK: usize = 8;
/// Others may read the record while a run writes it, and none may write it.
#[cfg(windows)]
const FILE_SHARE_READ: u32 = 1;
const ERROR_SHARING_VIOLATION: i32 = 32;
/// The longest frame read back: no program comes near it.
const MAX_FRAME: usize = 64 << 20;

/// A program's name in the record: the MD5 of its frame's payload.
pub type Digest = [u8; 16];

/// One program as a pipeline's build translates it.
#[derive(Clone, Debug, PartialEq)]
pub struct Program {
    pub native: NativeProgram,
    pub params: Option<Vec<(u8, u8)>>,
    pub attributes: Vec<Attribute>,
    pub named: String,
    /// Whether it traces rays, by its code or by where the title made it.
    pub rays: bool,
}

/// What a recorded pipeline runs.
#[derive(Clone, Debug, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum Of {
    Compute {
        program: Digest,
        threads: [u32; 3],
    },
    /// `g` as the pipeline keeps it: whether each program is there, no title addresses.
    Graphics {
        g: Graphics,
        serialized: bool,
        stages: Vec<(Stage, Digest)>,
    },
}

/// A pipeline a run built, and the shape it was built for: each program's known words, in its order.
#[derive(Clone, Debug, PartialEq)]
pub struct Pipeline {
    pub of: Of,
    pub shape: Vec<Known>,
}

impl Pipeline {
    /// Its programs' digests, in the order its shape holds them.
    pub fn programs(&self) -> Vec<Digest> {
        match &self.of {
            Of::Compute { program, .. } => vec![*program],
            Of::Graphics { stages, .. } => stages.iter().map(|&(_, d)| d).collect(),
        }
    }
}

/// Where the record of the title whose folders in `sandbox` are named `id` lives (`xsemu_loader::Package::folder_id`).
pub fn path(sandbox: &Path, id: &str) -> PathBuf {
    sandbox.join("xsemu-pipeline-record").join(format!("{id}.xpr"))
}

/// A title's record as a warm-up reads it.
#[derive(Default)]
pub struct Record {
    pub programs: HashMap<Digest, Program>,
    /// In the order their first binds came.
    pub pipelines: Vec<Pipeline>,
    /// Each static sampler's S# and where it was placed.
    pub samplers: Vec<([u32; 4], u32)>,
    /// Frames whose bytes read whole but whose contents don't (written by another version of the Core).
    pub unreadable: usize,
}

fn program_payload(native: &NativeProgram, params: Option<&[(u8, u8)]>, attributes: &[Attribute], named: &str, rays: bool) -> Vec<u8> {
    let mut w = Writer::default();
    codec::program(&mut w, native);
    w.bool(params.is_some());
    w.list(params.unwrap_or_default(), |w, &(a, b)| {
        w.u8(a);
        w.u8(b);
    });
    codec::attributes(&mut w, attributes);
    w.bytes(named.as_bytes());
    w.bool(rays);
    w.0
}

fn read_program(b: &[u8]) -> Option<Program> {
    let mut r = Reader::new(b);
    let native = codec::read_program(&mut r)?;
    let some = r.bool()?;
    let params = r.list(2, |r| Some((r.u8()?, r.u8()?)))?;
    let attributes = codec::read_attributes(&mut r)?;
    let named = String::from_utf8(r.bytes()?.to_vec()).ok()?;
    let rays = r.bool()?;
    r.done().then_some(Program { native, params: some.then_some(params), attributes, named, rays })
}

fn bytecode(w: &mut Writer, b: Bytecode) {
    let Bytecode { at, bytes } = b;
    w.u64(at);
    w.u64(bytes);
}

fn read_bytecode(r: &mut Reader<'_>) -> Option<Bytecode> {
    Some(Bytecode { at: r.u64()?, bytes: r.u64()? })
}

fn face(w: &mut Writer, f: &Face) {
    let Face { fail, depth_fail, pass, func, read_mask, write_mask, _pad } = *f;
    [fail, depth_fail, pass, func].into_iter().for_each(|v| w.u32(v));
    w.u8(read_mask);
    w.u8(write_mask);
}

fn read_face(r: &mut Reader<'_>) -> Option<Face> {
    Some(Face {
        fail: r.u32()?,
        depth_fail: r.u32()?,
        pass: r.u32()?,
        func: r.u32()?,
        read_mask: r.u8()?,
        write_mask: r.u8()?,
        _pad: [0; 2],
    })
}

/// Writes `g` but its root signature's address, which is the run's.
fn graphics(w: &mut Writer, g: &Graphics) {
    let Graphics {
        root_signature: _,
        vs,
        ps,
        ds,
        hs,
        gs,
        amplification,
        mesh,
        stream_output_entries,
        blend,
        sample_mask,
        rasterizer,
        depth_stencil,
        input_layout,
        strip_cut,
        topology,
        targets,
        target_formats,
        depth_format,
        samples,
        view_instances,
        flags,
    } = *g;
    [vs, ps, ds, hs, gs, amplification, mesh].into_iter().for_each(|b| bytecode(w, b));
    w.u32(stream_output_entries);
    let Blend { alpha_to_coverage, independent, targets: blends } = blend;
    w.u32(alpha_to_coverage);
    w.u32(independent);
    for t in blends {
        let TargetBlend { enable, logic_enable, src, dst, op, src_alpha, dst_alpha, op_alpha, logic_op, write_mask, _pad } = t;
        [enable, logic_enable, src, dst, op, src_alpha, dst_alpha, op_alpha, logic_op].into_iter().for_each(|v| w.u32(v));
        w.u8(write_mask);
    }
    w.u32(sample_mask);
    let Rasterizer {
        fill,
        cull,
        front_ccw,
        depth_bias,
        depth_bias_clamp,
        slope_scaled_depth_bias,
        depth_clip,
        multisample,
        antialiased_lines,
        forced_sample_count,
        conservative,
    } = rasterizer;
    [fill, cull, front_ccw, depth_bias as u32, depth_bias_clamp.to_bits(), slope_scaled_depth_bias.to_bits()]
        .into_iter()
        .chain([depth_clip, multisample, antialiased_lines, forced_sample_count, conservative])
        .for_each(|v| w.u32(v));
    let DepthStencil { depth_enable, depth_write_mask, depth_func, stencil_enable, front, back, depth_bounds } = depth_stencil;
    [depth_enable, depth_write_mask, depth_func, stencil_enable].into_iter().for_each(|v| w.u32(v));
    face(w, &front);
    face(w, &back);
    w.u32(depth_bounds);
    w.u64(input_layout.0);
    w.u32(input_layout.1);
    [strip_cut, topology, targets].into_iter().chain(target_formats).chain([depth_format]).chain(samples).for_each(|v| w.u32(v));
    w.u32(view_instances);
    w.u32(flags);
}

fn read_graphics(r: &mut Reader<'_>) -> Option<Graphics> {
    let [vs, ps, ds, hs, gs, amplification, mesh] = [(); 7].map(|()| read_bytecode(r));
    let mut g = Graphics {
        root_signature: 0,
        vs: vs?,
        ps: ps?,
        ds: ds?,
        hs: hs?,
        gs: gs?,
        amplification: amplification?,
        mesh: mesh?,
        stream_output_entries: r.u32()?,
        ..Graphics::default()
    };
    g.blend.alpha_to_coverage = r.u32()?;
    g.blend.independent = r.u32()?;
    for t in &mut g.blend.targets {
        let v = [(); 9].map(|()| r.u32());
        let [enable, logic_enable, src, dst, op, src_alpha, dst_alpha, op_alpha, logic_op] = v.map(Option::unwrap_or_default);
        if v.iter().any(Option::is_none) {
            return None;
        }
        *t =
            TargetBlend { enable, logic_enable, src, dst, op, src_alpha, dst_alpha, op_alpha, logic_op, write_mask: r.u8()?, _pad: [0; 3] };
    }
    g.sample_mask = r.u32()?;
    g.rasterizer = Rasterizer {
        fill: r.u32()?,
        cull: r.u32()?,
        front_ccw: r.u32()?,
        depth_bias: r.u32()? as i32,
        depth_bias_clamp: f32::from_bits(r.u32()?),
        slope_scaled_depth_bias: f32::from_bits(r.u32()?),
        depth_clip: r.u32()?,
        multisample: r.u32()?,
        antialiased_lines: r.u32()?,
        forced_sample_count: r.u32()?,
        conservative: r.u32()?,
    };
    g.depth_stencil = DepthStencil {
        depth_enable: r.u32()?,
        depth_write_mask: r.u32()?,
        depth_func: r.u32()?,
        stencil_enable: r.u32()?,
        front: read_face(r)?,
        back: read_face(r)?,
        depth_bounds: r.u32()?,
    };
    g.input_layout = (r.u64()?, r.u32()?);
    g.strip_cut = r.u32()?;
    g.topology = r.u32()?;
    g.targets = r.u32()?;
    for f in &mut g.target_formats {
        *f = r.u32()?;
    }
    g.depth_format = r.u32()?;
    g.samples = [r.u32()?, r.u32()?];
    g.view_instances = r.u32()?;
    g.flags = r.u32()?;
    Some(g)
}

fn stage_tag(s: Stage) -> u8 {
    Stage::ALL.iter().position(|&a| a == s).expect("every stage") as u8
}

fn pipeline_payload(order: u64, p: &Pipeline) -> Vec<u8> {
    let mut w = Writer::default();
    w.0.extend_from_slice(&order.to_le_bytes());
    match &p.of {
        Of::Compute { program, threads } => {
            w.u8(0);
            w.0.extend_from_slice(program);
            threads.iter().for_each(|&t| w.u32(t));
        }
        Of::Graphics { g, serialized, stages } => {
            w.u8(1);
            graphics(&mut w, g);
            w.bool(*serialized);
            w.list(stages, |w, (s, d)| {
                w.u8(stage_tag(*s));
                w.0.extend_from_slice(d);
            });
        }
    }
    w.list(&p.shape, codec::known);
    w.0
}

fn digest_of(r: &mut Reader<'_>) -> Option<Digest> {
    r.take(16)?.try_into().ok()
}

fn read_pipeline(b: &[u8]) -> Option<Pipeline> {
    let mut r = Reader::new(b);
    let of = match r.u8()? {
        0 => Of::Compute { program: digest_of(&mut r)?, threads: [r.u32()?, r.u32()?, r.u32()?] },
        1 => {
            let g = read_graphics(&mut r)?;
            let serialized = r.bool()?;
            let stages = r.list(17, |r| Some((*Stage::ALL.get(usize::from(r.u8()?))?, digest_of(r)?)))?;
            Of::Graphics { g, serialized, stages }
        }
        _ => return None,
    };
    let shape = r.list(9, codec::read_known)?;
    r.done().then_some(Pipeline { of, shape })
}

fn sampler_payload(words: &[u32; 4], index: u32) -> Vec<u8> {
    let mut w = Writer::default();
    words.iter().chain([&index]).for_each(|&v| w.u32(v));
    w.0
}

fn read_sampler(b: &[u8]) -> Option<([u32; 4], u32)> {
    let mut r = Reader::new(b);
    let s = ([r.u32()?, r.u32()?, r.u32()?, r.u32()?], r.u32()?);
    r.done().then_some(s)
}

fn check(kind: u8, payload: &[u8]) -> [u8; CHECK] {
    let mut data = Vec::with_capacity(payload.len() + 5);
    data.push(kind);
    data.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    data.extend_from_slice(payload);
    md5(&data)[..CHECK].try_into().expect("8 bytes")
}

fn frame(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 5 + CHECK);
    out.push(kind);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    out.extend_from_slice(&check(kind, payload));
    out
}

/// A record's frames: each one's kind and payload.
type Frames<'a> = Vec<(u8, &'a [u8])>;

/// Each whole frame of `file` after its magic, and the length of the part they fill; `None` for a file of another kind.
fn frames(file: &[u8]) -> Option<(Frames<'_>, usize)> {
    let mut at = MAGIC.len();
    if file.get(..at)? != MAGIC {
        return None;
    }
    let mut out = Vec::new();
    while let Some(head) = file.get(at..at + 5) {
        let (kind, len) = (head[0], u32::from_le_bytes(head[1..5].try_into().expect("4 bytes")) as usize);
        let end = at + 5 + len;
        if len > MAX_FRAME {
            break;
        }
        let (Some(payload), Some(sum)) = (file.get(at + 5..end), file.get(end..end + CHECK)) else { break };
        if check(kind, payload) != sum {
            break;
        }
        out.push((kind, payload));
        at = end + CHECK;
    }
    Some((out, at))
}

impl Record {
    /// The record `file` holds: every whole frame up to the first torn one. Bytes of another kind hold none.
    pub fn parse(file: &[u8]) -> Record {
        let mut record = Record::default();
        let Some((frames, _)) = frames(file) else { return record };
        let (mut seen, mut pipelines) = (HashSet::new(), Vec::new());
        for (kind, payload) in frames {
            let read = match kind {
                PROGRAM => read_program(payload).map(|p| record.programs.insert(md5(payload), p)).is_some(),
                PIPELINE => payload
                    .split_first_chunk::<8>()
                    .and_then(|(order, rest)| Some((u64::from_le_bytes(*order), rest, read_pipeline(rest)?)))
                    .map(|(order, rest, p)| seen.insert(md5(rest)).then(|| pipelines.push((order, p))))
                    .is_some(),
                SAMPLER => read_sampler(payload).map(|s| record.samplers.push(s)).is_some(),
                _ => false,
            };
            record.unreadable += usize::from(!read);
        }
        pipelines.sort_by_key(|(order, _)| *order);
        record.pipelines = pipelines.into_iter().map(|(_, p)| p).collect();
        record
    }

    /// The record at `path`, or an empty one where there is none.
    pub fn read(path: &Path) -> std::io::Result<Record> {
        match std::fs::read(path) {
            Ok(file) => Ok(Record::parse(&file)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Record::default()),
            Err(e) => Err(e),
        }
    }
}

/// The record a run appends to, and the digests of the frames it holds.
struct Open {
    file: std::fs::File,
    written: HashSet<Digest>,
}

static OPEN: Mutex<Option<Open>> = Mutex::new(None);
/// Whether a record is open: read first, so recording costs nothing while it isn't.
static ON: AtomicBool = AtomicBool::new(false);
/// The next pipeline's place in bind order.
static ORDER: AtomicU64 = AtomicU64::new(0);
static UNWRITTEN: AtomicU64 = AtomicU64::new(0);

/// What the run recorded, for its stop notes.
pub struct Stats {
    pub pipelines: AtomicU64,
    pub programs: AtomicU64,
    pub samplers: AtomicU64,
}

pub static STATS: Stats = Stats { pipelines: AtomicU64::new(0), programs: AtomicU64::new(0), samplers: AtomicU64::new(0) };

/// The samplers of the record the run opened, to place before the title makes any.
static SAMPLERS: Mutex<Vec<([u32; 4], u32)>> = Mutex::new(Vec::new());

/// Appends what this run builds to the record at `path` from now on (made with its folder if missing, a torn last frame
/// cut off, a file of another kind started again), or stops with `None`.
pub fn open(path: Option<PathBuf>) -> std::io::Result<()> {
    let _scope = owner_scope(Owner::GpuObjects);
    let mut guard = OPEN.lock().unwrap_or_else(|e| e.into_inner());
    ON.store(false, Ordering::Relaxed);
    *guard = None;
    let Some(path) = path else { return Ok(()) };
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::share_mode(&mut options, FILE_SHARE_READ);
    let mut file = match options.open(&path) {
        Ok(file) => file,
        Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => {
            let held = Record::read(&path)?;
            *SAMPLERS.lock().unwrap_or_else(|e| e.into_inner()) = held.samplers;
            return Err(std::io::Error::other("another run of this title is writing it; this run records nothing"));
        }
        Err(e) => return Err(e),
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let (mut written, mut samplers, mut keep, mut next) = (HashSet::new(), Vec::new(), 0, 0);
    if let Some((frames, end)) = frames(&bytes) {
        keep = end;
        for (kind, payload) in frames {
            written.insert(key(kind, payload));
            if kind == SAMPLER
                && let Some(s) = read_sampler(payload)
            {
                samplers.push(s);
            }
            if kind == PIPELINE
                && let Some(order) = payload.first_chunk::<8>()
            {
                next = next.max(u64::from_le_bytes(*order).saturating_add(1));
            }
        }
    }
    ORDER.store(next, Ordering::Relaxed);
    if keep == 0 {
        file.set_len(0)?;
        file.write_all(MAGIC)?;
    } else {
        file.set_len(keep as u64)?;
    }
    file.seek(SeekFrom::End(0))?;
    *SAMPLERS.lock().unwrap_or_else(|e| e.into_inner()) = samplers;
    *guard = Some(Open { file, written });
    ON.store(true, Ordering::Relaxed);
    Ok(())
}

/// Whether a record is open.
pub fn enabled() -> bool {
    ON.load(Ordering::Relaxed)
}

/// The static samplers the open record placed, each S# and its index.
pub fn samplers() -> Vec<([u32; 4], u32)> {
    SAMPLERS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// What tells a frame from the others: the digest of its payload, a pipeline's place in bind order left out.
fn key(kind: u8, payload: &[u8]) -> Digest {
    match payload.split_at_checked(8) {
        Some((_, pipeline)) if kind == PIPELINE => md5(pipeline),
        _ => md5(payload),
    }
}

/// The next pipeline's place in the record's bind order, taken where its bind asks for its build; `None` while no
/// record is open.
pub fn order() -> Option<u64> {
    enabled().then(|| ORDER.fetch_add(1, Ordering::Relaxed))
}

/// Appends a frame of `kind` holding `payload` unless the record holds it; whether it was new.
fn append(kind: u8, payload: &[u8]) -> bool {
    let digest = key(kind, payload);
    let mut guard = OPEN.lock().unwrap_or_else(|e| e.into_inner());
    let Some(open) = guard.as_mut() else { return false };
    if !open.written.insert(digest) {
        return false;
    }
    if open.file.write_all(&frame(kind, payload)).is_err() && UNWRITTEN.fetch_add(1, Ordering::Relaxed) == 0 {
        eprintln!("xsemu-core: the pipeline record couldn't be written; what this run builds isn't recorded");
    }
    true
}

/// Records a program (as [`Program`] holds it), once a record, and gives its digest; `None` while no record is open.
pub fn program(native: &NativeProgram, params: Option<&[(u8, u8)]>, attributes: &[Attribute], named: &str, rays: bool) -> Option<Digest> {
    if !enabled() {
        return None;
    }
    let _scope = owner_scope(Owner::GpuObjects);
    let payload = program_payload(native, params, attributes, named, rays);
    if append(PROGRAM, &payload) {
        STATS.programs.fetch_add(1, Ordering::Relaxed);
    }
    Some(md5(&payload))
}

/// Records `pipeline`, whose programs [`program`] recorded, once a record.
/// Records `pipeline` at `order` (from [`order`]), once a record.
pub fn pipeline(order: u64, pipeline: &Pipeline) {
    if !enabled() {
        return;
    }
    let _scope = owner_scope(Owner::GpuObjects);
    if append(PIPELINE, &pipeline_payload(order, pipeline)) {
        STATS.pipelines.fetch_add(1, Ordering::Relaxed);
    }
}

/// Records that the static sampler of S# `words` was placed at `index`, once a record.
pub fn sampler(words: &[u32; 4], index: u32) {
    if enabled() && append(SAMPLER, &sampler_payload(words, index)) {
        STATS.samplers.fetch_add(1, Ordering::Relaxed);
    }
}

/// What the run recorded, or that it records nothing.
pub fn describe() -> String {
    if !enabled() {
        return "off".into();
    }
    let get = |n: &AtomicU64| n.load(Ordering::Relaxed);
    format!(
        "{} new pipelines, {} new programs, {} new static samplers recorded{}",
        get(&STATS.pipelines),
        get(&STATS.programs),
        get(&STATS.samplers),
        match get(&UNWRITTEN) {
            0 => String::new(),
            n => format!(", {n} frames not written"),
        }
    )
}

/// The record is the process's: tests that open one take turns.
#[cfg(test)]
pub(super) static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;
    use xsemu_shader::container::{HwStage, StageIo, Wave};
    use xsemu_shader::translate::BufferPlace;

    fn native(code: u32) -> NativeProgram {
        NativeProgram {
            stage: HwStage::Ps,
            wave: Wave::W32,
            vgprs: 8,
            sgprs: 16,
            lds_bytes: 0,
            layout: Vec::new(),
            used: Vec::new(),
            io: StageIo::Merged,
            code: vec![code, 0xBF81_0000],
        }
    }

    fn program_of(code: u32) -> Program {
        Program {
            native: native(code),
            params: code.is_multiple_of(2).then(|| vec![(0, 1), (2, 3)]),
            attributes: vec![Attribute { slot: 0, offset: 4, format: 9, select: [4, 5, 6, 7], instance_rate: None }],
            named: format!("the pixel shader (container {code:x})"),
            rays: code == 5,
        }
    }

    fn payload(p: &Program) -> Vec<u8> {
        program_payload(&p.native, p.params.as_deref(), &p.attributes, &p.named, p.rays)
    }

    fn record(p: &Program) -> Option<Digest> {
        program(&p.native, p.params.as_deref(), &p.attributes, &p.named, p.rays)
    }

    fn a_graphics_state() -> Graphics {
        let mut g = Graphics {
            root_signature: 0x7777,
            vs: Bytecode { at: 1, bytes: 300 },
            ps: Bytecode { at: 1, bytes: 200 },
            topology: 3,
            targets: 2,
            depth_format: 45,
            samples: [1, 0],
            sample_mask: u32::MAX,
            flags: 0x8000_0001,
            ..Graphics::default()
        };
        g.target_formats[..2].copy_from_slice(&[28, 10]);
        g.blend.targets[1] = TargetBlend { enable: 1, src: 5, dst: 6, op: 1, write_mask: 0xF, ..TargetBlend::default() };
        g.rasterizer = Rasterizer {
            cull: 3,
            depth_bias: -4,
            depth_bias_clamp: 0.5,
            slope_scaled_depth_bias: -1.25,
            depth_clip: 1,
            ..Rasterizer::default()
        };
        g.depth_stencil.front = Face { fail: 1, depth_fail: 2, pass: 3, func: 4, read_mask: 0xF0, write_mask: 0x0F, _pad: [0; 2] };
        g.depth_stencil.depth_bounds = 1;
        g
    }

    fn pipelines(a: Digest, b: Digest) -> Vec<Pipeline> {
        let known = Known { buffer_word3: vec![(BufferPlace { param: 1, offset: 8 }, 0x3004_DFAC)], ..Known::default() };
        vec![
            Pipeline {
                of: Of::Graphics { g: a_graphics_state(), serialized: true, stages: vec![(Stage::Vertex, a), (Stage::Pixel, b)] },
                shape: vec![known.clone(), Known::default()],
            },
            Pipeline { of: Of::Compute { program: b, threads: [64, 1, 1] }, shape: vec![] },
        ]
    }

    #[test]
    fn programs_pipelines_and_samplers_read_back_as_written() {
        let (a, b) = (program_of(4), program_of(5));
        let mut file = MAGIC.to_vec();
        file.extend(frame(PROGRAM, &payload(&a)));
        file.extend(frame(PROGRAM, &payload(&b)));
        let (da, db) = (md5(&payload(&a)), md5(&payload(&b)));
        for p in pipelines(da, db) {
            file.extend(frame(PIPELINE, &pipeline_payload(0, &p)));
        }
        file.extend(frame(SAMPLER, &sampler_payload(&[1, 2, 3, 4], 17)));
        let record = Record::parse(&file);
        assert_eq!(record.programs.get(&da), Some(&a));
        assert_eq!(record.programs.get(&db), Some(&b));
        let mut want = pipelines(da, db);
        let Of::Graphics { g, .. } = &mut want[0].of else { unreachable!() };
        g.root_signature = 0;
        assert_eq!(record.pipelines, want, "in order, the root signature's address left out");
        assert_eq!(record.samplers, vec![([1, 2, 3, 4], 17)]);
        assert_eq!(record.unreadable, 0);
    }

    #[test]
    fn pipelines_read_back_in_bind_order_and_once_whatever_order_their_builds_wrote_them() {
        let [graphics, compute] = <[Pipeline; 2]>::try_from(pipelines([1; 16], [2; 16])).unwrap();
        let mut file = MAGIC.to_vec();
        for (order, p) in [(7, &compute), (3, &graphics), (9, &graphics)] {
            file.extend(frame(PIPELINE, &pipeline_payload(order, p)));
        }
        let record = Record::parse(&file);
        let compute_at = record.pipelines.iter().map(|p| matches!(p.of, Of::Compute { .. })).collect::<Vec<_>>();
        assert_eq!(compute_at, [false, true]);
        assert_eq!(key(PIPELINE, &pipeline_payload(3, &graphics)), key(PIPELINE, &pipeline_payload(9, &graphics)));
    }

    #[test]
    fn the_record_lives_in_the_sandbox_under_the_titles_folder_id() {
        assert_eq!(path(Path::new("sb"), "1A2B3C4D"), Path::new("sb").join("xsemu-pipeline-record").join("1A2B3C4D.xpr"));
    }

    #[test]
    fn a_torn_or_altered_frame_ends_the_record_there() {
        let a = program_of(4);
        let mut file = MAGIC.to_vec();
        file.extend(frame(PROGRAM, &payload(&a)));
        let whole = file.len();
        file.extend(frame(SAMPLER, &sampler_payload(&[1, 2, 3, 4], 17)));
        for cut in whole..file.len() {
            let (frames, end) = frames(&file[..cut]).unwrap();
            assert_eq!((frames.len(), end), (1, whole), "cut at {cut}");
        }
        let mut altered = file.clone();
        altered[whole + 7] ^= 1;
        assert_eq!(Record::parse(&altered).samplers, vec![]);
        assert_eq!(Record::parse(b"XPR0").programs.len(), 0);
    }

    #[test]
    fn a_frame_another_core_wrote_is_counted_unreadable_and_skipped() {
        let mut file = MAGIC.to_vec();
        file.extend(frame(PIPELINE, &[9, 9, 9]));
        file.extend(frame(SAMPLER, &sampler_payload(&[5, 6, 7, 8], 1)));
        let record = Record::parse(&file);
        assert_eq!((record.unreadable, record.samplers.len()), (1, 1));
    }

    #[test]
    fn a_run_appends_each_frame_once_and_the_next_cuts_a_torn_end_and_goes_on() {
        let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("xsemu-record-test-{}", std::process::id()));
        let path = dir.join("title.xpr");
        open(Some(path.clone())).unwrap();
        let (a, b) = (program_of(4), program_of(5));
        let (da, db) = (record(&a).unwrap(), record(&b).unwrap());
        assert_eq!(record(&a), Some(da));
        for p in pipelines(da, db).iter().chain(&pipelines(da, db)) {
            pipeline(order().unwrap(), p);
        }
        sampler(&[1, 2, 3, 4], 17);
        open(None).unwrap();
        assert_eq!(record(&a), None, "nothing is recorded while none is open");
        let mut bytes = std::fs::read(&path).unwrap();
        let first = Record::parse(&bytes);
        assert_eq!((first.programs.len(), first.pipelines.len(), first.samplers.len()), (2, 2, 1));

        bytes.extend_from_slice(&frame(SAMPLER, &sampler_payload(&[9, 9, 9, 9], 3))[..10]);
        std::fs::write(&path, &bytes).unwrap();
        open(Some(path.clone())).unwrap();
        assert_eq!(samplers(), vec![([1, 2, 3, 4], 17)]);
        record(&program_of(6));
        assert_eq!(order(), Some(2), "the places go on after the last the record holds");
        pipeline(order().unwrap(), &pipelines(da, db)[0]);
        sampler(&[1, 2, 3, 4], 17);
        sampler(&[4, 3, 2, 1], 18);
        open(None).unwrap();
        let second = Record::read(&path).unwrap();
        assert_eq!((second.programs.len(), second.pipelines.len(), second.samplers.len()), (3, 2, 2));
        assert_eq!(Record::read(&dir.join("none.xpr")).unwrap().pipelines.len(), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
