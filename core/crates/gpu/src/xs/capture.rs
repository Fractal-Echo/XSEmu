//! `gpu.capture_shaders` (diagnostics, off by default): each distinct shader container the title
//! hands to pipeline creation, and each distinct serialized pipeline it deserializes, is written to a
//! folder on the PC running it, so `xsemu-core shaders` can count the programs a title only makes as
//! it runs (ones it loads from its data, which a scan of its binaries doesn't see). A container is
//! named by its own hash (`.dxbc`); a serialized pipeline is framed as [`Pipeline`] (`.xsp`) and
//! named by a hash of that file, worked out from its blocks in place. A graphics pipeline is
//! captured with every stage it has, the ones the Core doesn't build yet too. A file that can't be
//! written is logged once. Plain Rust.
//!
//! ```text
//! .xsp  "XSPL", u32 version (2), u32 kind (1 compute, 2 graphics), u32 block count, then each block as
//!       u32 length and its bytes
//!       compute:  registers, metadata, code
//!       graphics: registers, pipeline words, then code and metadata for each of PS, VS, GS, ES, HS, LS and
//!                 the fetch shader, both empty for a stage the pipeline doesn't have
//! ```

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use xsemu_shader::census::PipelineProgram;
use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

use super::serialized;

struct Capture {
    folder: PathBuf,
    seen: HashSet<String>,
}

static CAPTURE: Mutex<Option<Capture>> = Mutex::new(None);
/// Whether a folder is set: read first, so capture costs nothing while off.
static ON: AtomicBool = AtomicBool::new(false);
static FAILED: AtomicBool = AtomicBool::new(false);

/// Captures into `folder` from now on (made if missing), or stops with `None`.
pub fn set_folder(folder: Option<PathBuf>) -> std::io::Result<()> {
    let _scope = owner_scope(Owner::GpuObjects);
    let capture = match folder {
        Some(folder) => {
            std::fs::create_dir_all(&folder)?;
            Some(Capture { folder, seen: HashSet::new() })
        }
        None => None,
    };
    let mut guard = CAPTURE.lock().unwrap_or_else(|e| e.into_inner());
    ON.store(capture.is_some(), Ordering::Relaxed);
    FAILED.store(false, Ordering::Relaxed);
    *guard = capture;
    Ok(())
}

/// Whether capture is on.
pub fn enabled() -> bool {
    ON.load(Ordering::Relaxed)
}

/// Writes `container` to the capture folder, once per distinct container, while capturing.
pub fn capture(container: &[u8]) {
    if !enabled() {
        return;
    }
    let _scope = owner_scope(Owner::GpuObjects);
    if let Some(path) = claim(format!("{}.dxbc", name(container))) {
        write(path, container);
    }
}

/// Writes `pipeline` to the capture folder as an `.xsp` file, once per distinct pipeline, while capturing.
pub fn capture_pipeline(pipeline: &Pipeline<'_>) {
    if !enabled() {
        return;
    }
    let _scope = owner_scope(Owner::GpuObjects);
    if let Some(path) = claim(pipeline.file_name()) {
        write(path, &pipeline.encode());
    }
}

/// The path to write a file named `name` to, unless capture is off or a file of that name was claimed already.
fn claim(name: String) -> Option<PathBuf> {
    let mut guard = CAPTURE.lock().unwrap_or_else(|e| e.into_inner());
    let c = guard.as_mut()?;
    let path = c.folder.join(&name);
    c.seen.insert(name).then_some(path)
}

fn write(path: PathBuf, bytes: &[u8]) {
    if let Err(e) = std::fs::write(path, bytes)
        && !FAILED.swap(true, Ordering::Relaxed)
    {
        eprintln!("xsemu-core: gpu.capture_shaders: writing a capture: {e}");
    }
}

/// A container's file name: its own hash (the 16 bytes after `DXBC`), or for one too short to hold
/// one, its length and an FNV-1a hash of its bytes.
fn name(container: &[u8]) -> String {
    match container.get(4..20) {
        Some(h) => h.iter().map(|b| format!("{b:02x}")).collect(),
        None => format!("short-{}-{:016x}", container.len(), fnv(FNV_BASIS, container)),
    }
}

const FNV_BASIS: u64 = 0xcbf2_9ce4_8422_2325;

fn fnv(h: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(h, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3))
}

const MAGIC: &[u8; 4] = b"XSPL";
const VERSION: u32 = 2;
const COMPUTE: u32 = 1;
const GRAPHICS: u32 = 2;
const COMPUTE_BLOCKS: usize = 3;
const GRAPHICS_BLOCKS: usize = 16;

/// A stage's (code, metadata).
pub type Stage<'a> = (&'a [u8], &'a [u8]);

/// A serialized pipeline's blocks, as the deserializers are given them: a view made one at a time and dropped at once,
/// so the graphics form's size doesn't matter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum Pipeline<'a> {
    Compute {
        registers: &'a [u8],
        metadata: &'a [u8],
        code: &'a [u8],
    },
    /// `vertex` empty where the pipeline has no vertex program; `others` the GS, ES, HS and LS stages and the fetch
    /// shader, which the Core doesn't build yet.
    Graphics {
        registers: &'a [u8],
        pipeline: &'a [u8],
        vertex: Stage<'a>,
        pixel: Option<Stage<'a>>,
        others: [Option<Stage<'a>>; 5],
    },
}

/// A stage the pipeline has: `None` where both its blocks are empty.
pub fn stage<'a>(code: &'a [u8], metadata: &'a [u8]) -> Option<Stage<'a>> {
    (!code.is_empty() || !metadata.is_empty()).then_some((code, metadata))
}

impl<'a> Pipeline<'a> {
    fn kind_and_blocks(&self) -> (u32, Vec<&'a [u8]>) {
        match *self {
            Pipeline::Compute { registers, metadata, code } => (COMPUTE, vec![registers, metadata, code]),
            Pipeline::Graphics { registers, pipeline, vertex, pixel, others } => {
                let mut blocks = vec![registers, pipeline];
                for (code, metadata) in [pixel, Some(vertex)].into_iter().chain(others).map(|s| s.unwrap_or_default()) {
                    blocks.extend([code, metadata]);
                }
                (GRAPHICS, blocks)
            }
        }
    }

    /// The `.xsp` file's pieces in order, without putting them together.
    fn pieces(&self, mut f: impl FnMut(&[u8])) {
        let (kind, blocks) = self.kind_and_blocks();
        f(MAGIC);
        for word in [VERSION, kind, blocks.len() as u32] {
            f(&word.to_le_bytes());
        }
        for block in blocks {
            f(&(block.len() as u32).to_le_bytes());
            f(block);
        }
    }

    /// The `.xsp` file of this pipeline.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.pieces(|p| out.extend_from_slice(p));
        out
    }

    /// The `.xsp` file's name: an FNV-1a hash of the file and its length.
    pub fn file_name(&self) -> String {
        let (mut h, mut len) = (FNV_BASIS, 0usize);
        self.pieces(|p| {
            h = fnv(h, p);
            len += p.len();
        });
        format!("{h:016x}-{len:x}.xsp")
    }

    /// The pipeline an `.xsp` file holds, or why it holds none.
    pub fn decode(file: &'a [u8]) -> Result<Self, &'static str> {
        let rest = file.strip_prefix(MAGIC).ok_or("not an .xsp file")?;
        let word = |at: usize| rest.get(at..at + 4).map(|w| u32::from_le_bytes(w.try_into().expect("4 bytes")));
        let (Some(version), Some(kind), Some(count)) = (word(0), word(4), word(8)) else { return Err("a cut header") };
        if version != VERSION {
            return Err("an unknown version");
        }
        let count = count as usize;
        let expected = match kind {
            COMPUTE => COMPUTE_BLOCKS,
            GRAPHICS => GRAPHICS_BLOCKS,
            _ => return Err("an unknown kind"),
        };
        if count != expected {
            return Err("a wrong block count for its kind");
        }
        let mut blocks = Vec::with_capacity(count);
        let mut at = 12;
        for _ in 0..count {
            let len = word(at).ok_or("a cut block")? as usize;
            let block = rest.get(at + 4..).and_then(|r| r.get(..len)).ok_or("a cut block")?;
            blocks.push(block);
            at += 4 + len;
        }
        if at != rest.len() {
            return Err("bytes past its blocks");
        }
        Ok(match kind {
            COMPUTE => Pipeline::Compute { registers: blocks[0], metadata: blocks[1], code: blocks[2] },
            _ => {
                let stages: Vec<Option<Stage<'a>>> = blocks[2..].chunks(2).map(|s| stage(s[0], s[1])).collect();
                Pipeline::Graphics {
                    registers: blocks[0],
                    pipeline: blocks[1],
                    pixel: stages[0],
                    vertex: stages[1].unwrap_or_default(),
                    others: [stages[2], stages[3], stages[4], stages[5], stages[6]],
                }
            }
        })
    }

    /// The programs the pipeline holds, as the deserializers build them: each with the parameters it links, `Some` for
    /// a graphics pipeline's vertex or mesh program. A graphics pipeline with a stage the Core doesn't build is refused
    /// by it.
    pub fn programs(&self) -> Result<Vec<PipelineProgram>, String> {
        match *self {
            Pipeline::Compute { registers, metadata, code } => Ok(vec![(serialized::compute(registers, metadata, code)?, None)]),
            Pipeline::Graphics { registers, pipeline, vertex, pixel, others } => {
                let mut desc = serialized::GraphicsDesc::default();
                desc.vertex.code.bytes = vertex.0.len() as u64;
                desc.vertex.metadata.bytes = vertex.1.len() as u64;
                for (blocks, stage) in desc.others.iter_mut().zip(others) {
                    blocks.code.bytes = u64::from(stage.is_some());
                }
                if let Some(what) = desc.unbuilt() {
                    return Err(format!("unbuilt stage: {what}"));
                }
                let primitive = match (desc.mesh(), others[0]) {
                    (Some(_), Some((code, metadata))) => serialized::Primitive::Mesh(code, metadata),
                    _ => serialized::Primitive::Vertex(vertex.0, vertex.1),
                };
                let g = serialized::graphics(registers, pipeline, primitive, pixel)?;
                let mut programs = vec![(g.primitive, Some(g.params))];
                programs.extend(g.pixel.map(|p| (p, None)));
                Ok(programs)
            }
        }
    }
}

/// The programs an `.xsp` file holds, for the census: why it can't be read, or why its pipeline doesn't parse.
pub fn programs(file: &[u8]) -> Result<Vec<PipelineProgram>, String> {
    Pipeline::decode(file).map_err(|why| format!("the file: {why}"))?.programs()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xs::serialized::tests::{PS_CODE, STAGE_METADATA, VS_CODE, graphics_registers, pipeline_words};
    use xsemu_shader::census::Census;
    use xsemu_shader::container::{HwStage, StageIo};

    fn bytes(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    /// A compute pipeline's blocks: 8x8 threads, three thread-id VGPRs, no descriptors, `s_endpgm`.
    fn compute_blocks() -> [Vec<u8>; 3] {
        [
            bytes(&[0, 0, 0, 8 | 8 << 16, 1, 0x402C_0343, 0x1_0D8A]),
            bytes(&[0x403, 0, 0, 0, 0, 0, 0x43, 0, 0, 0, 0, 0, 0, 0]),
            bytes(&[0xBF81_0000]),
        ]
    }

    #[test]
    fn each_distinct_container_and_pipeline_is_written_once() {
        let folder = std::env::temp_dir().join(format!("xsemu-capture-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        let [registers, ..] = compute_blocks();
        let compute = Pipeline::Compute { registers: &registers, metadata: b"meta", code: b"code" };
        capture_pipeline(&compute);
        set_folder(Some(folder.clone())).unwrap();
        let mut a = b"DXBC".to_vec();
        a.extend(1..=16u8);
        a.extend(b"rest of a");
        let mut b = a.clone();
        b[4] = 0xFF;
        for c in [&a[..], &b[..], &a[..], b"DXB"] {
            capture(c);
        }
        capture_pipeline(&compute);
        capture_pipeline(&compute);
        set_folder(None).unwrap();
        capture(&a);
        capture_pipeline(&Pipeline::Compute { registers: &registers, metadata: b"other", code: b"code" });
        let mut files: Vec<String> = std::fs::read_dir(&folder).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        files.sort();
        assert_eq!(files.len(), 4, "{files:?}");
        assert_eq!(files[0], "0102030405060708090a0b0c0d0e0f10.dxbc");
        assert_eq!(files[1], compute.file_name());
        assert!(files[3].starts_with("short-3-"), "{files:?}");
        assert_eq!(std::fs::read(folder.join(&files[0])).unwrap(), a);
        let file = std::fs::read(folder.join(&files[1])).unwrap();
        assert_eq!(Pipeline::decode(&file), Ok(compute));
        let mut whole = FNV_BASIS;
        whole = fnv(whole, &file);
        assert_eq!(files[1], format!("{whole:016x}-{:x}.xsp", file.len()), "the name hashes the file's bytes");
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn a_capture_file_round_trips_to_the_pipeline_and_its_programs() {
        let (registers, words) = (graphics_registers(), pipeline_words(0x13));
        let (vs, ps, meta) = (bytes(&VS_CODE), bytes(&PS_CODE), bytes(&STAGE_METADATA));
        let both = Pipeline::Graphics {
            registers: &registers,
            pipeline: &words,
            vertex: (&vs, &meta),
            pixel: Some((&ps, &meta)),
            others: [None; 5],
        };
        let vertex_only =
            Pipeline::Graphics { registers: &registers, pipeline: &words, vertex: (&vs, &meta), pixel: None, others: [None; 5] };
        for p in [both, vertex_only] {
            let file = p.encode();
            assert_eq!(Pipeline::decode(&file), Ok(p));
            let direct = serialized::graphics(
                &registers,
                &words,
                serialized::Primitive::Vertex(&vs, &meta),
                if p == both { Some((&ps, &meta)) } else { None },
            )
            .unwrap();
            let programs = programs(&file).unwrap();
            assert_eq!(programs[0], (direct.primitive.clone(), Some(direct.params.clone())));
            assert_eq!(programs.get(1).map(|p| &p.0), direct.pixel.as_ref());
            assert_eq!(programs.get(1).map(|p| p.1.is_none()), direct.pixel.as_ref().map(|_| true));
        }
        let geometry = Pipeline::Graphics {
            registers: &registers,
            pipeline: &words,
            vertex: (&[], &[]),
            pixel: Some((&ps, &meta)),
            others: [Some((&vs, &meta)), Some((&vs, &[])), None, None, None],
        };
        let file = geometry.encode();
        assert_eq!(Pipeline::decode(&file), Ok(geometry));
        assert_eq!(programs(&file).unwrap_err(), "unbuilt stage: an export program", "a GS stage alone is a mesh program");
        let geometry = Pipeline::Graphics {
            registers: &registers,
            pipeline: &words,
            vertex: (&vs, &meta),
            pixel: Some((&ps, &meta)),
            others: [Some((&vs, &meta)), None, None, None, None],
        };
        assert_eq!(programs(&geometry.encode()).unwrap_err(), "unbuilt stage: a geometry program", "beside a vertex program");
        let [registers, metadata, code] = compute_blocks();
        let file = Pipeline::Compute { registers: &registers, metadata: &metadata, code: &code }.encode();
        let programs = programs(&file).unwrap();
        assert_eq!(programs.len(), 1);
        assert_eq!((programs[0].0.stage, &programs[0].0.code, &programs[0].1), (HwStage::Cs, &vec![0xBF81_0000], &None));
        assert!(matches!(programs[0].0.io, StageIo::Cs(_)));
    }

    #[test]
    fn a_broken_capture_file_is_refused_by_reason() {
        let [registers, ..] = compute_blocks();
        let file = Pipeline::Compute { registers: &registers, metadata: b"m", code: b"c" }.encode();
        for cut in 0..file.len() {
            assert!(Pipeline::decode(&file[..cut]).is_err(), "cut at {cut}");
        }
        let mut long = file.clone();
        long.push(0);
        assert_eq!(Pipeline::decode(&long), Err("bytes past its blocks"));
        let mut kind = file.clone();
        kind[8] = 9;
        assert_eq!(Pipeline::decode(&kind), Err("an unknown kind"));
        let mut version = file.clone();
        version[4] = 1;
        assert_eq!(Pipeline::decode(&version), Err("an unknown version"));
        let mut count = file.clone();
        count[12] = 2;
        assert_eq!(Pipeline::decode(&count), Err("a wrong block count for its kind"));
        let mut huge = file.clone();
        huge[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(Pipeline::decode(&huge), Err("a cut block"));
        assert!(programs(&file).unwrap_err().contains("metadata"), "the parser's own reason");
    }

    /// Valid compute and graphics files with a few bytes changed each round, through the census as `xsemu-core shaders`
    /// reads them: the decoder, both parsers and the translator see hostile blocks, and none of them panics.
    #[test]
    fn mutated_capture_files_are_counted_never_a_panic() {
        let [registers, metadata, code] = compute_blocks();
        let compute = Pipeline::Compute { registers: &registers, metadata: &metadata, code: &code }.encode();
        let (gr, words) = (graphics_registers(), pipeline_words(0x13));
        let (vs, ps, meta) = (bytes(&VS_CODE), bytes(&PS_CODE), bytes(&STAGE_METADATA));
        let graphics =
            Pipeline::Graphics { registers: &gr, pipeline: &words, vertex: (&vs, &meta), pixel: Some((&ps, &meta)), others: [None; 5] }
                .encode();
        let mut census = Census::default();
        census.add_pipeline(&compute, programs);
        census.add_pipeline(&graphics, programs);
        assert_eq!((census.pipeline_failed.len(), census.translated), (0, 3), "{census}");
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for round in 0..3000 {
            let mut file = if round % 2 == 0 { compute.clone() } else { graphics.clone() };
            for _ in 0..1 + next() % 4 {
                let r = next();
                // Most changes land in the blocks, past the frame's header and lengths.
                let at = (r as usize >> 8) % file.len();
                file[at] = r as u8;
            }
            census.add_pipeline(&file, programs);
        }
        assert!(census.pipelines > 1000 && census.native_programs > 100, "{census}");
    }
}
