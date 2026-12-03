//! `gpu.capture_shaders` (diagnostics, off by default): each distinct shader container the title
//! hands to pipeline creation, and each distinct serialized pipeline it deserializes, is written to a
//! folder on the PC running it, so `xsemu-core shaders` can count the programs a title only makes as
//! it runs (ones it loads from its data, which a scan of its binaries doesn't see). A container is
//! named by its own hash (`.dxbc`); a serialized pipeline is framed as [`Pipeline`] (`.xsp`) and
//! named by a hash of that file. A file that can't be written is logged once. Plain Rust.
//!
//! ```text
//! .xsp  "XSPL", u32 version (1), u32 kind (1 compute, 2 graphics), u32 block count, then each block as
//!       u32 length and its bytes
//!       compute:  registers, metadata, code
//!       graphics: registers, pipeline words, vertex code, vertex metadata[, pixel code, pixel metadata]
//! ```

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Mutex;

use xsemu_shader::census::PipelineProgram;
use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

use super::serialized;

struct Capture {
    folder: PathBuf,
    seen: HashSet<String>,
    failed: bool,
}

static CAPTURE: Mutex<Option<Capture>> = Mutex::new(None);

/// Captures into `folder` from now on (made if missing), or stops with `None`.
pub fn set_folder(folder: Option<PathBuf>) -> std::io::Result<()> {
    let _scope = owner_scope(Owner::TitleGraphics);
    let capture = match folder {
        Some(folder) => {
            std::fs::create_dir_all(&folder)?;
            Some(Capture { folder, seen: HashSet::new(), failed: false })
        }
        None => None,
    };
    *CAPTURE.lock().unwrap_or_else(|e| e.into_inner()) = capture;
    Ok(())
}

/// Writes `container` to the capture folder, once per distinct container, while capturing.
pub fn capture(container: &[u8]) {
    write(|| (format!("{}.dxbc", name(container)), container.to_vec()));
}

/// Writes `pipeline` to the capture folder as an `.xsp` file, once per distinct pipeline, while capturing.
pub fn capture_pipeline(pipeline: &Pipeline<'_>) {
    write(|| {
        let file = pipeline.encode();
        (format!("{:016x}-{:x}.xsp", fnv(&file), file.len()), file)
    });
}

/// Writes the file `make` names and gives, unless capture is off or a file of that name was written already.
fn write(make: impl FnOnce() -> (String, Vec<u8>)) {
    let _scope = owner_scope(Owner::TitleGraphics);
    let mut guard = CAPTURE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(c) = guard.as_mut() else { return };
    let (name, bytes) = make();
    if !c.seen.insert(name.clone()) {
        return;
    }
    if let Err(e) = std::fs::write(c.folder.join(name), bytes)
        && !std::mem::replace(&mut c.failed, true)
    {
        eprintln!("xsemu-core: gpu.capture_shaders: writing a capture: {e}");
    }
}

/// A container's file name: its own hash (the 16 bytes after `DXBC`), or for one too short to hold
/// one, its length and an FNV-1a hash of its bytes.
fn name(container: &[u8]) -> String {
    match container.get(4..20) {
        Some(h) => h.iter().map(|b| format!("{b:02x}")).collect(),
        None => format!("short-{}-{:016x}", container.len(), fnv(container)),
    }
}

fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3))
}

const MAGIC: &[u8; 4] = b"XSPL";
const VERSION: u32 = 1;
const COMPUTE: u32 = 1;
const GRAPHICS: u32 = 2;

/// A serialized pipeline's blocks, as `serialized::compute` and `serialized::graphics` take them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pipeline<'a> {
    Compute { registers: &'a [u8], metadata: &'a [u8], code: &'a [u8] },
    Graphics { registers: &'a [u8], pipeline: &'a [u8], vertex: (&'a [u8], &'a [u8]), pixel: Option<(&'a [u8], &'a [u8])> },
}

impl<'a> Pipeline<'a> {
    /// The `.xsp` file of this pipeline.
    pub fn encode(&self) -> Vec<u8> {
        let (kind, blocks): (u32, Vec<&[u8]>) = match *self {
            Pipeline::Compute { registers, metadata, code } => (COMPUTE, vec![registers, metadata, code]),
            Pipeline::Graphics { registers, pipeline, vertex, pixel } => {
                let mut blocks = vec![registers, pipeline, vertex.0, vertex.1];
                blocks.extend(pixel.into_iter().flat_map(|(code, metadata)| [code, metadata]));
                (GRAPHICS, blocks)
            }
        };
        let mut out = MAGIC.to_vec();
        for word in [VERSION, kind, blocks.len() as u32] {
            out.extend_from_slice(&word.to_le_bytes());
        }
        for block in blocks {
            out.extend_from_slice(&(block.len() as u32).to_le_bytes());
            out.extend_from_slice(block);
        }
        out
    }

    /// The pipeline an `.xsp` file holds, or why it holds none.
    pub fn decode(file: &'a [u8]) -> Result<Self, &'static str> {
        let rest = file.strip_prefix(MAGIC).ok_or("not an .xsp file")?;
        let word = |at: usize| rest.get(at..at + 4).map(|w| u32::from_le_bytes(w.try_into().expect("4 bytes")));
        let (Some(version), Some(kind), Some(count)) = (word(0), word(4), word(8)) else { return Err("a cut header") };
        if version != VERSION {
            return Err("an unknown version");
        }
        let mut blocks = Vec::new();
        let mut at = 12;
        for _ in 0..count.min(6) {
            let len = word(at).ok_or("a cut block")? as usize;
            let block = rest.get(at + 4..).and_then(|r| r.get(..len)).ok_or("a cut block")?;
            blocks.push(block);
            at += 4 + len;
        }
        if count > 6 || at != rest.len() {
            return Err("bytes past its blocks");
        }
        match (kind, &blocks[..]) {
            (COMPUTE, &[registers, metadata, code]) => Ok(Pipeline::Compute { registers, metadata, code }),
            (GRAPHICS, &[registers, pipeline, vs, vs_meta]) => {
                Ok(Pipeline::Graphics { registers, pipeline, vertex: (vs, vs_meta), pixel: None })
            }
            (GRAPHICS, &[registers, pipeline, vs, vs_meta, ps, ps_meta]) => {
                Ok(Pipeline::Graphics { registers, pipeline, vertex: (vs, vs_meta), pixel: Some((ps, ps_meta)) })
            }
            (COMPUTE | GRAPHICS, _) => Err("a wrong block count for its kind"),
            _ => Err("an unknown kind"),
        }
    }

    /// The programs the pipeline holds, as the deserializers build them: each with the parameters it links, `Some` for
    /// a graphics pipeline's vertex program.
    pub fn programs(&self) -> Result<Vec<PipelineProgram>, String> {
        match *self {
            Pipeline::Compute { registers, metadata, code } => Ok(vec![(serialized::compute(registers, metadata, code)?, None)]),
            Pipeline::Graphics { registers, pipeline, vertex, pixel } => {
                let g = serialized::graphics(registers, pipeline, vertex, pixel)?;
                let mut programs = vec![(g.vertex, Some(g.params))];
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
    use xsemu_shader::container::{HwStage, StageIo};

    fn bytes(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    #[test]
    fn each_distinct_container_is_written_once() {
        let folder = std::env::temp_dir().join(format!("xsemu-capture-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        set_folder(Some(folder.clone())).unwrap();
        let mut a = b"DXBC".to_vec();
        a.extend(1..=16u8);
        a.extend(b"rest of a");
        let mut b = a.clone();
        b[4] = 0xFF;
        for c in [&a[..], &b[..], &a[..], b"DXB"] {
            capture(c);
        }
        let registers = bytes(&[0, 0, 0, 8 | 8 << 16, 1, 0x402C_0343, 0x1_0D8A]);
        let compute = Pipeline::Compute { registers: &registers, metadata: b"meta", code: b"code" };
        capture_pipeline(&compute);
        capture_pipeline(&compute);
        set_folder(None).unwrap();
        capture(&a);
        let mut files: Vec<String> = std::fs::read_dir(&folder).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        files.sort();
        assert_eq!(files.len(), 4, "{files:?}");
        assert_eq!(files[0], "0102030405060708090a0b0c0d0e0f10.dxbc");
        assert!(files[3].starts_with("short-3-"), "{files:?}");
        assert!(files[1].ends_with(".xsp"), "{files:?}");
        assert_eq!(std::fs::read(folder.join(&files[0])).unwrap(), a);
        let file = std::fs::read(folder.join(&files[1])).unwrap();
        assert_eq!(Pipeline::decode(&file), Ok(compute));
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn a_capture_file_round_trips_to_the_pipeline_and_its_programs() {
        let (registers, words) = (graphics_registers(), pipeline_words(0x13));
        let (vs, ps, meta) = (bytes(&VS_CODE), bytes(&PS_CODE), bytes(&STAGE_METADATA));
        let both = Pipeline::Graphics { registers: &registers, pipeline: &words, vertex: (&vs, &meta), pixel: Some((&ps, &meta)) };
        let vertex_only = Pipeline::Graphics { registers: &registers, pipeline: &words, vertex: (&vs, &meta), pixel: None };
        for p in [both, vertex_only] {
            let file = p.encode();
            assert_eq!(Pipeline::decode(&file), Ok(p));
            let direct = serialized::graphics(&registers, &words, (&vs, &meta), if p == both { Some((&ps, &meta)) } else { None }).unwrap();
            let programs = programs(&file).unwrap();
            assert_eq!(programs[0], (direct.vertex.clone(), Some(direct.params.clone())));
            assert_eq!(programs.get(1).map(|p| &p.0), direct.pixel.as_ref());
            assert_eq!(programs.get(1).map(|p| p.1.is_none()), direct.pixel.as_ref().map(|_| true));
        }
        let registers = bytes(&[0, 0, 0, 8 | 8 << 16, 1, 0x402C_0343, 0x1_0D8A]);
        let metadata = bytes(&[0x403, 0, 0, 0, 0, 0, 0x43, 0, 0, 0, 0, 0, 0, 0]);
        let code = bytes(&[0xBF81_0000]);
        let file = Pipeline::Compute { registers: &registers, metadata: &metadata, code: &code }.encode();
        let programs = programs(&file).unwrap();
        assert_eq!(programs.len(), 1);
        assert_eq!((programs[0].0.stage, &programs[0].0.code, &programs[0].1), (HwStage::Cs, &vec![0xBF81_0000], &None));
        assert!(matches!(programs[0].0.io, StageIo::Cs(_)));
    }

    #[test]
    fn a_broken_capture_file_is_refused_by_reason_never_a_panic() {
        let registers = bytes(&[0, 0, 0, 8 | 8 << 16, 1, 0x402C_0343, 0x1_0D8A]);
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
        let mut count = file.clone();
        count[12] = 2;
        assert!(Pipeline::decode(&count).is_err());
        let mut huge = file.clone();
        huge[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(Pipeline::decode(&huge), Err("a cut block"));
        assert!(programs(&file).unwrap_err().contains("metadata"), "the parser's own reason");
        let mut seed = 0x1234_5678u32;
        for _ in 0..2000 {
            let mut noisy = file.clone();
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let at = seed as usize % noisy.len();
            noisy[at] = (seed >> 16) as u8;
            let _ = programs(&noisy);
        }
    }
}
