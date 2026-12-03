//! Compute pipelines in plain Rust: the program a title's container gives pipeline creation, translated and signed for
//! the host; the compute form of the pipeline-state stream; and the group counts `DispatchX` asks for. The D3D12 side
//! is `pipeline.rs`.
//!
//! A container's GFX10 program is what the console runs, so it is translated whether or not DXIL travels beside it.
//! A DXIL-only container is refused: its bitcode calls the console's own intrinsics, and rewriting them into the host's
//! isn't built (docs/core/ARCHITECTURE.md, section 7). Translation is synchronous for now; the compile pool and the
//! caches of section 7 come later.

use xsemu_shader::container::native::RootParam;
use xsemu_shader::container::{Form, HwStage, Shader, StageIo};
use xsemu_shader::dxil::container::sign;
use xsemu_shader::translate::translate;

use super::com::{E_INVALIDARG, E_NOTIMPL, Hresult};

/// A compute program ready for the host: its DXIL, signed, and what binding and dispatching it needs.
#[derive(Clone, Debug)]
pub struct Program {
    pub dxil: Vec<u8>,
    /// Where the root parameters arrive, in user-data dwords.
    pub layout: Vec<RootParam>,
    /// The thread-group size.
    pub threads: [u32; 3],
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

/// The compute program in a container: `E_INVALIDARG` for a container that is broken or holds no compute program,
/// `E_NOTIMPL` for one whose program the Core can't take yet, with the reason.
pub fn prepare(container: &[u8]) -> Result<Program, Refused> {
    let shader = match Shader::parse(container) {
        Ok(s) => s,
        Err(e) => return refuse(E_INVALIDARG, format!("the shader container doesn't read: {e}")),
    };
    match shader.form() {
        Form::Native | Form::NativeAndDxil | Form::Foreign => {}
        Form::Dxil => return refuse(E_NOTIMPL, "a DXIL-only container: rewriting the console's intrinsics in DXIL isn't built"),
        Form::Shell => return refuse(E_NOTIMPL, "the container's code was stripped and arrives some other way"),
        Form::Empty => return refuse(E_INVALIDARG, "the container holds no program"),
    }
    let Some(native) = shader.native.into_iter().find(|p| p.stage == HwStage::Cs) else {
        return refuse(E_INVALIDARG, "the container holds no compute program");
    };
    let StageIo::Cs(io) = native.io else { return refuse(E_INVALIDARG, "the compute program has no dispatch settings") };
    let translated = match translate(&native) {
        Ok(t) => t,
        Err(r) => return refuse(E_NOTIMPL, format!("the translator refused the program: {r}")),
    };
    if !translated.heap_slots.is_empty() {
        return refuse(E_NOTIMPL, "the program reads images, whose tables and heaps dispatches don't resolve yet");
    }
    if translated.code_address {
        return refuse(E_NOTIMPL, "the program reads its code's address (s_getpc_b64), which dispatches don't give it yet");
    }
    let mut dxil = translated.container;
    sign(&mut dxil);
    Ok(Program { dxil, layout: native.layout, threads: io.threads })
}

/// What a compute pipeline-state stream holds: the console root signature's pointer (0 for none) and the compute
/// shader's bytecode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ComputeStream {
    pub root_signature: u64,
    pub cs: u64,
    pub cs_bytes: u64,
}

/// Stream subobject types: the PC's numbering up to `VIEW_INSTANCING` (22), then the console's own.
mod subobject {
    pub const ROOT_SIGNATURE: u32 = 0;
    pub const CS: u32 = 6;
    pub const NODE_MASK: u32 = 18;
    pub const CACHED_PSO: u32 = 19;
    pub const FLAGS: u32 = 20;
    /// The console's compute shader limits, whose layout isn't known.
    pub const COMPUTE_SHADER_LIMITS: u32 = 0x1d;

    /// Graphics stages and state: VS to GS, stream output to sample desc, depth-stencil 1, view instancing, the
    /// console's AS (0x17) and MS (0x18), its pixel-shader options, depth-stencil options, graphics shader limits and
    /// tessellation parameters (0x19-0x1c), and depth-stencil 2 and the rasterizers (0x64-0x66).
    pub fn graphics(t: u32) -> bool {
        matches!(t, 1..=5 | 7..=17 | 21..=0x1c | 0x64..=0x66)
    }
}

/// Reads a pipeline-state stream as a compute pipeline. Each subobject is its type, then its value at its own
/// alignment, the whole padded to 8 bytes. A stream with graphics subobjects is refused with `E_NOTIMPL` (graphics
/// pipelines aren't built), as is one with the console's compute shader limits, whose layout isn't known.
pub fn compute_stream(stream: &[u8]) -> Result<ComputeStream, Refused> {
    let u32_at = |at: usize| stream.get(at..at + 4).map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")));
    let u64_at = |at: usize| stream.get(at..at + 8).map(|b| u64::from_le_bytes(b.try_into().expect("8 bytes")));
    let mut out = ComputeStream { root_signature: 0, cs: 0, cs_bytes: 0 };
    let mut seen_cs = false;
    let mut at = 0;
    while at < stream.len() {
        let Some(kind) = u32_at(at) else { return refuse(E_INVALIDARG, "the stream ends inside a subobject") };
        let size = match kind {
            subobject::ROOT_SIGNATURE => {
                out.root_signature = u64_at(at + 8).ok_or_else(|| truncated(kind))?;
                16
            }
            subobject::CS => {
                out.cs = u64_at(at + 8).ok_or_else(|| truncated(kind))?;
                out.cs_bytes = u64_at(at + 16).ok_or_else(|| truncated(kind))?;
                seen_cs = true;
                24
            }
            subobject::NODE_MASK | subobject::FLAGS => {
                u32_at(at + 4).ok_or_else(|| truncated(kind))?;
                8
            }
            subobject::CACHED_PSO => {
                u64_at(at + 16).ok_or_else(|| truncated(kind))?;
                24
            }
            subobject::COMPUTE_SHADER_LIMITS => {
                return refuse(E_NOTIMPL, "the stream sets the console's compute shader limits, whose layout isn't known");
            }
            t if subobject::graphics(t) => return refuse(E_NOTIMPL, format!("a graphics pipeline stream (subobject {t:#x})")),
            t => return refuse(E_INVALIDARG, format!("unknown stream subobject {t:#x}")),
        };
        at += size;
    }
    if !seen_cs {
        return refuse(E_INVALIDARG, "the stream has no compute shader");
    }
    Ok(out)
}

fn truncated(kind: u32) -> Refused {
    Refused { hr: E_INVALIDARG, why: format!("the stream ends inside subobject {kind:#x}") }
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
    use xsemu_shader::isa::{Fields, Inst, Op, Operand};
    use xsemu_shader::testing::{cases, container};

    #[test]
    fn a_native_compute_container_translates_and_is_signed() {
        let case = &cases()[0];
        let mut native = case.native();
        native.layout =
            vec![RootParam { root: RootType::Constants, table_offset_dwords: 0, sgprs: 2, base_register: 0, user_data: 0, slot: 0 }];
        let p = prepare(&container(&native)).unwrap();
        assert_eq!(p.layout, native.layout);
        assert_eq!(p.threads, [case.threads, 1, 1]);
        assert!(Shader::parse(&p.dxil).is_ok());
        assert_ne!(p.dxil[4..20], [0; 16]);
        let mut resigned = p.dxil.clone();
        sign(&mut resigned);
        assert_eq!(resigned, p.dxil, "signed over the final bytes");
    }

    #[test]
    fn programs_the_core_cant_take_are_refused_with_their_reason() {
        let refused = |bytes: &[u8]| prepare(bytes).unwrap_err();
        assert_eq!(refused(b"not a container").hr, E_INVALIDARG);
        assert_eq!(refused(&dxbc(&[])).hr, E_INVALIDARG, "no program");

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

        let getpc = Inst { op: Op::SGetpcB64, words: 0, fields: Fields::Sop1 { sdst: Operand::Sgpr(0), src0: Operand::Null } };
        native.code = [getpc.encode(), end.encode()].concat();
        let r = refused(&container(&native));
        assert_eq!(r.hr, E_NOTIMPL);
        assert!(r.why.contains("code's address"), "{}", r.why);

        let images = cases().into_iter().find(|c| c.name.starts_with("image-loads")).expect("an image case").native();
        let r = refused(&container(&images));
        assert_eq!(r.hr, E_NOTIMPL);
        assert!(r.why.contains("images"), "{}", r.why);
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
        sub(&mut limits, subobject::COMPUTE_SHADER_LIMITS, &[0]);
        assert_eq!(compute_stream(&limits).unwrap_err().hr, E_NOTIMPL);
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
}
