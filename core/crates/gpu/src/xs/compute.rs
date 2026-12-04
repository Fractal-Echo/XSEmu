//! Compute pipelines in plain Rust: the program a title's container gives pipeline creation, translated and signed for
//! the host; the compute form of the pipeline-state stream; and the group counts `DispatchX` asks for. The D3D12 side
//! is `pipeline.rs`.
//!
//! A container's GFX10 program is what the console runs, so it is translated whether or not DXIL travels beside it.
//! A DXIL-only container is refused: its bitcode calls the console's own intrinsics, and rewriting them into the host's
//! isn't built (docs/core/ARCHITECTURE.md, section 7). Translation is synchronous for now; the compile pool and the
//! caches of section 7 come later. A translation may need shader model 6.7 and the host's advanced texture operations
//! (a compared sample at a level, `SampleCmpLevel`, in any stage); nothing checks the host for them before creation,
//! which fails on a host without them.

use std::borrow::Cow;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, Weak};

use xsemu_shader::binding::ConstantTable;
use xsemu_shader::container::native::{ExportFormat, RootParam};
use xsemu_shader::container::{Form, HwStage, NativeProgram, Shader, StageIo};
use xsemu_shader::dxil::container::sign;
use xsemu_shader::translate::{Known, PlaceSampler, Refusals, Translated};
use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

use super::com::{E_INVALIDARG, E_NOTIMPL, Hresult};

/// A program ready for the host: its DXIL, signed, and what binding it needs.
#[derive(Clone, Debug)]
pub struct Program {
    /// Shared by every pipeline running the same translation ([`shared`]).
    pub dxil: Arc<Vec<u8>>,
    /// Where the root parameters arrive, in user-data dwords.
    pub layout: Vec<RootParam>,
    /// The program's GFX10 code as stored, which it may read (`s_getpc_b64`); a pixel program's with its exports
    /// patched as the translation exports.
    pub code: Vec<u32>,
    /// The root slots the program reads images through, which have to resolve for a draw or dispatch.
    pub heap_slots: Vec<u32>,
    /// Whether it loads images through their write views (`Translated::uav_loads`).
    pub uav_loads: bool,
    /// The root constants it reads a table's address from (`Translated::constant_tables`).
    pub constant_tables: Vec<ConstantTable>,
}

/// Why a pipeline wasn't made: the result its creation returns and the reason it logs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refused {
    pub hr: Hresult,
    pub why: String,
}

fn refuse<T>(hr: Hresult, why: impl Into<String>) -> Result<T, Refused> {
    Err(Refused { hr, why: why.into() })
}

/// The compute program in a container and its thread-group size: `E_INVALIDARG` for a container that is broken or
/// holds no compute program, `E_NOTIMPL` for one whose program the Core can't take yet, with the reason.
pub fn prepare(container: &[u8], place: &mut PlaceSampler<'_>) -> Result<(Program, [u32; 3]), Refused> {
    let (native, program) = prepare_stage(container, &[HwStage::Cs], "compute", place)?;
    let StageIo::Cs(io) = native.io else { return refuse(E_INVALIDARG, "the compute program has no dispatch settings") };
    Ok((program, io.threads))
}

/// The first program of a container of the hardware stages `stages` (`what` names them for a refusal), translated
/// and signed, with the program as the container holds it.
pub fn prepare_stage(
    container: &[u8],
    stages: &[HwStage],
    what: &str,
    place: &mut PlaceSampler<'_>,
) -> Result<(NativeProgram, Program), Refused> {
    let shader = parse(container)?;
    let native = program_of(&shader, stages, what)?;
    Ok((native.clone(), finish(native, xsemu_shader::cache::translate(native, None, &[], place, &Known::default()))?))
}

/// A container's shader, refused when it holds no GFX10 code the Core can take.
pub fn parse(container: &[u8]) -> Result<Shader<'_>, Refused> {
    let shader = match Shader::parse(container) {
        Ok(s) => s,
        Err(e) => return refuse(E_INVALIDARG, format!("the shader container doesn't read: {e}")),
    };
    match shader.form() {
        Form::Aco if shader.native.is_empty() => {
            refuse(E_NOTIMPL, "the container holds only ACO graphics code (ACGS), which runs only in serialized pipelines")
        }
        Form::Native | Form::NativeAndDxil | Form::Aco | Form::NativeAndAco => Ok(shader),
        Form::Dxil => refuse(E_NOTIMPL, "a DXIL-only container: rewriting the console's intrinsics in DXIL isn't built"),
        Form::Shell => refuse(E_NOTIMPL, "the container's code was stripped and arrives some other way"),
        Form::Empty => refuse(E_INVALIDARG, "the container holds no program"),
    }
}

/// The first of `shader`'s programs of the hardware stages `stages` (`what` names them for a refusal). Where a
/// container holds both, that is the original backend's program, not ACO's: the public sources don't say which one
/// the console runs, and the original backend's is the one every container has.
pub fn program_of<'s>(shader: &'s Shader<'_>, stages: &[HwStage], what: &str) -> Result<&'s NativeProgram, Refused> {
    match stages.iter().find_map(|&s| shader.native.iter().find(|p| p.stage == s)) {
        Some(native) => Ok(native),
        None => refuse(E_INVALIDARG, format!("the container holds no {what} program")),
    }
}

/// `native`'s translation, signed, as a program ready for the host.
pub fn finish(native: &NativeProgram, translated: Result<Translated, Refusals>) -> Result<Program, Refused> {
    let translated = match translated {
        Ok(t) => t,
        Err(r) => return refuse(E_NOTIMPL, format!("the translator refused the program: {r}")),
    };
    let mut dxil = translated.container;
    sign(&mut dxil);
    let code = native.code_with_exports(|_| ExportFormat::Abgr32).into_owned();
    Ok(Program {
        dxil: shared(dxil),
        layout: native.layout.clone(),
        code,
        heap_slots: translated.heap_slots,
        uav_loads: translated.uav_loads,
        constant_tables: translated.constant_tables,
    })
}

/// The one copy of `dxil`, a signed container, that every pipeline running it holds: the first one alive with the
/// same digest and bytes, else `dxil` itself, kept for the next. Pipelines share most of their programs, so this
/// keeps one copy of each program rather than one per pipeline.
fn shared(dxil: Vec<u8>) -> Arc<Vec<u8>> {
    static ALIVE: Shared<[u8; 16], Vec<u8>> = Shared::new();
    match dxil.get(4..20).and_then(|d| <[u8; 16]>::try_from(d).ok()) {
        Some(digest) => ALIVE.get(digest, Cow::Owned(dxil)),
        None => Arc::new(dxil),
    }
}

/// The one copy of `native` that every pipeline made from it keeps for its build, likewise.
pub fn shared_native(native: &NativeProgram) -> Arc<NativeProgram> {
    static ALIVE: Shared<(u64, usize), NativeProgram> = Shared::new();
    let mut hash = std::hash::DefaultHasher::new();
    native.code.hash(&mut hash);
    ALIVE.get((hash.finish(), native.code.len()), Cow::Borrowed(native))
}

/// One copy of each value alive under its key: a value equal to one alive is dropped for it, and a borrowed one is
/// copied only when none is.
struct Shared<K, T>(Mutex<Option<HashMap<K, Weak<T>>>>);

impl<K: Hash + Eq, T: PartialEq + Clone> Shared<K, T> {
    const fn new() -> Self {
        Shared(Mutex::new(None))
    }

    fn get(&self, key: K, value: Cow<'_, T>) -> Arc<T> {
        let _scope = owner_scope(Owner::GpuObjects);
        let mut alive = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let alive = alive.get_or_insert_with(HashMap::new);
        if let Some(kept) = alive.get(&key).and_then(Weak::upgrade).filter(|k| **k == *value) {
            return kept;
        }
        if alive.len() >= 1024 && alive.len().is_power_of_two() {
            alive.retain(|_, w| w.strong_count() > 0);
        }
        let kept = Arc::new(value.into_owned());
        alive.insert(key, Arc::downgrade(&kept));
        kept
    }
}

/// What a compute pipeline-state stream holds: the console root signature's pointer (0 for none) and the compute
/// shader's bytecode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ComputeStream {
    pub root_signature: u64,
    pub cs: u64,
    pub cs_bytes: u64,
}

/// Stream subobject types: the PC's numbering up to `VIEW_INSTANCING` (22), then the console's own: AS and MS at 0x17
/// and 0x18, its pixel-shader options, depth-stencil options, graphics shader limits, tessellation parameters and
/// compute shader limits at 0x19-0x1d, and depth-stencil 2 and the rasterizers 1 and 2 at 0x64-0x66.
pub mod subobject {
    pub const ROOT_SIGNATURE: u32 = 0;
    pub const VS: u32 = 1;
    pub const PS: u32 = 2;
    pub const DS: u32 = 3;
    pub const HS: u32 = 4;
    pub const GS: u32 = 5;
    pub const CS: u32 = 6;
    pub const STREAM_OUTPUT: u32 = 7;
    pub const BLEND: u32 = 8;
    pub const SAMPLE_MASK: u32 = 9;
    pub const RASTERIZER: u32 = 10;
    pub const DEPTH_STENCIL: u32 = 11;
    pub const INPUT_LAYOUT: u32 = 12;
    pub const IB_STRIP_CUT_VALUE: u32 = 13;
    pub const PRIMITIVE_TOPOLOGY: u32 = 14;
    pub const RENDER_TARGET_FORMATS: u32 = 15;
    pub const DEPTH_STENCIL_FORMAT: u32 = 16;
    pub const SAMPLE_DESC: u32 = 17;
    pub const NODE_MASK: u32 = 18;
    pub const CACHED_PSO: u32 = 19;
    pub const FLAGS: u32 = 20;
    pub const DEPTH_STENCIL1: u32 = 21;
    pub const VIEW_INSTANCING: u32 = 22;
    pub const AS: u32 = 0x17;
    pub const MS: u32 = 0x18;
    pub const PIXEL_SHADER_OPTIONS: u32 = 0x19;
    pub const DEPTH_STENCIL_OPTIONS: u32 = 0x1a;
    pub const GRAPHICS_SHADER_LIMITS: u32 = 0x1b;
    pub const TESSELLATION_PARAMETERS: u32 = 0x1c;
    pub const COMPUTE_SHADER_LIMITS: u32 = 0x1d;
    pub const DEPTH_STENCIL2: u32 = 0x64;
    pub const RASTERIZER1: u32 = 0x65;
    pub const RASTERIZER2: u32 = 0x66;
}

/// Reads a pipeline-state stream as a compute pipeline (`graphics::subobjects` walks it). A stream with graphics
/// subobjects is refused with `E_NOTIMPL` (graphics pipelines aren't built).
pub fn compute_stream(stream: &[u8]) -> Result<ComputeStream, Refused> {
    use subobject::*;
    let mut out = ComputeStream { root_signature: 0, cs: 0, cs_bytes: 0 };
    let mut seen_cs = false;
    for sub in super::graphics::subobjects(stream) {
        let (kind, v) = sub?;
        let u64_at = |at: usize| u64::from_le_bytes(v[at..at + 8].try_into().expect("in the subobject"));
        match kind {
            ROOT_SIGNATURE => out.root_signature = u64_at(0),
            CS => {
                (out.cs, out.cs_bytes) = (u64_at(0), u64_at(8));
                seen_cs = true;
            }
            NODE_MASK | FLAGS | CACHED_PSO | COMPUTE_SHADER_LIMITS => {}
            t => return refuse(E_NOTIMPL, format!("a graphics pipeline stream (subobject {t:#x})")),
        }
    }
    if !seen_cs {
        return refuse(E_INVALIDARG, "the stream has no compute shader");
    }
    Ok(out)
}

/// `DispatchX`'s flag that makes its counts threads, not groups.
pub const DISPATCH_THREADS: u32 = 0x20;

/// The groups `DispatchX(counts, flags)` launches for a program of `threads` per group. Its other flags are the
/// dispatch initiator's hardware bits, which don't change what runs.
pub fn dispatch_groups(counts: [u32; 3], flags: u32, threads: [u32; 3]) -> [u32; 3] {
    if flags & DISPATCH_THREADS == 0 {
        return counts;
    }
    std::array::from_fn(|i| counts[i].div_ceil(threads[i].max(1)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use xsemu_shader::container::build::dxbc;
    use xsemu_shader::container::native::{RootType, build as blob};
    use xsemu_shader::container::program::build as program;
    use xsemu_shader::container::{IndexEntry, Shader};
    use xsemu_shader::isa::{Fields, Inst, Op};
    use xsemu_shader::testing::{cases, container};

    #[test]
    fn a_native_compute_container_translates_and_is_signed() {
        let case = &cases()[0];
        let mut native = case.native();
        native.layout =
            vec![RootParam { root: RootType::Constants, table_offset_dwords: 0, sgprs: 2, base_register: 0, user_data: 0, slot: 0 }];
        let (p, threads) = prepare(&container(&native), &mut |_| None).unwrap();
        assert_eq!(p.layout, native.layout);
        assert_eq!(threads, [case.threads, 1, 1]);
        assert!(Shader::parse(&p.dxil).is_ok());
        assert_ne!(p.dxil[4..20], [0; 16]);
        let mut resigned = p.dxil.to_vec();
        sign(&mut resigned);
        assert_eq!(resigned[..], p.dxil[..], "signed over the final bytes");
    }

    #[test]
    fn programs_the_core_cant_take_are_refused_with_their_reason() {
        let refused = |bytes: &[u8]| prepare(bytes, &mut |_| None).unwrap_err();
        assert_eq!(refused(b"not a container").hr, E_INVALIDARG);
        assert_eq!(refused(&dxbc(&[])).hr, E_INVALIDARG, "no program");
        let acgs = refused(&dxbc(&[(b"ACGS", &[0; 16])]));
        assert_eq!(acgs.hr, E_NOTIMPL);
        assert!(acgs.why.contains("ACGS"), "{}", acgs.why);

        let dxil_only = program::part(5, (6, 6), &program::bitcode(4096), &[]);
        let r = refused(&dxbc(&[(b"DXIL", &dxil_only)]));
        assert_eq!(r.hr, E_NOTIMPL);
        assert!(r.why.contains("DXIL-only"), "{}", r.why);

        let ps = blob::fssm_blob(&[blob::Stage::new(HwStage::Ps, &[0xBF81_0000])]);
        let pixel = program::part(0, (6, 6), &program::bitcode(16), &[(IndexEntry::NATIVE, &ps)]);
        assert_eq!(refused(&dxbc(&[(b"DXIL", &pixel)])).why, "the container holds no compute program");

        let mut native = cases()[0].native();
        let sendmsg = Inst { op: Op::SSendmsg, words: 0, fields: Fields::Sopp { simm16: 0 } };
        let end = Inst { op: Op::SEndpgm, words: 0, fields: Fields::Sopp { simm16: 0 } };
        native.code = [sendmsg.encode(), end.encode()].concat();
        let r = refused(&container(&native));
        assert_eq!(r.hr, E_NOTIMPL);
        assert!(r.why.starts_with("the translator refused the program: "), "{}", r.why);
    }

    #[test]
    fn a_compute_stream_gives_its_root_signature_and_shader() {
        let sub = |s: &mut Vec<u8>, kind: u32, words: &[u64]| {
            s.extend_from_slice(&kind.to_le_bytes());
            s.extend_from_slice(&0u32.to_le_bytes());
            for w in words {
                s.extend_from_slice(&w.to_le_bytes());
            }
        };
        let mut s = Vec::new();
        sub(&mut s, subobject::ROOT_SIGNATURE, &[0x1000]);
        s.extend_from_slice(&subobject::NODE_MASK.to_le_bytes());
        s.extend_from_slice(&1u32.to_le_bytes());
        sub(&mut s, subobject::CS, &[0x2000, 300]);
        sub(&mut s, subobject::CACHED_PSO, &[0, 0]);
        s.extend_from_slice(&subobject::FLAGS.to_le_bytes());
        s.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(compute_stream(&s), Ok(ComputeStream { root_signature: 0x1000, cs: 0x2000, cs_bytes: 300 }));

        assert_eq!(compute_stream(&s[..s.len() - 2]).unwrap_err().hr, E_INVALIDARG, "cut inside the flags");
        assert_eq!(compute_stream(&s[..24]).unwrap_err().hr, E_INVALIDARG, "no compute shader");
        let mut graphics = s.clone();
        sub(&mut graphics, 2, &[0x3000, 100]);
        assert_eq!(compute_stream(&graphics).unwrap_err().hr, E_NOTIMPL);
        let mut limits = s.clone();
        limits.extend_from_slice(&subobject::COMPUTE_SHADER_LIMITS.to_le_bytes());
        limits.extend([0u32, 40, 4, 0, 8, 1, 0].iter().flat_map(|w| w.to_le_bytes()));
        assert_eq!(compute_stream(&limits), compute_stream(&s), "the compute shader limits schedule work");
        let mut graphics_limits = s.clone();
        sub(&mut graphics_limits, subobject::TESSELLATION_PARAMETERS, &[0, 0]);
        assert_eq!(compute_stream(&graphics_limits).unwrap_err().hr, E_NOTIMPL);
        let mut unknown = s;
        sub(&mut unknown, 0x40, &[0]);
        assert_eq!(compute_stream(&unknown).unwrap_err().hr, E_INVALIDARG);
    }

    #[test]
    fn dispatch_x_counts_threads_when_asked() {
        assert_eq!(dispatch_groups([5, 2, 1], 0, [64, 1, 1]), [5, 2, 1]);
        assert_eq!(dispatch_groups([65, 3, 1], DISPATCH_THREADS, [64, 2, 1]), [2, 2, 1]);
        assert_eq!(dispatch_groups([0, 1, 1], DISPATCH_THREADS | 1, [8, 8, 0]), [0, 1, 1]);
    }

    #[test]
    fn programs_with_the_same_signed_bytes_share_one_copy_until_the_last_holder_goes() {
        let signed = |body: u8| {
            let mut c = vec![body; 64];
            c[..4].copy_from_slice(b"DXBC");
            sign(&mut c);
            c
        };
        let (a, b) = (shared(signed(1)), shared(signed(1)));
        assert!(Arc::ptr_eq(&a, &b), "one copy");
        let mut twin = signed(2);
        twin[4..20].copy_from_slice(&a[4..20]);
        let other = shared(twin.clone());
        assert!(!Arc::ptr_eq(&a, &other), "the same digest over other bytes is a copy of its own");
        assert_eq!(other[..], twin[..]);
        let weak = Arc::downgrade(&a);
        drop((a, b, other));
        assert!(weak.upgrade().is_none(), "freed with its last holder");
    }
}
