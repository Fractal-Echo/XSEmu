//! The translation cache (L1, docs/core/ARCHITECTURE.md section 7): each program the host translates, kept in a
//! folder on the PC under a key of everything the translation reads (the program's code and every other field of its
//! [`NativeProgram`], whether a container or a serialized pipeline gave them), the stage's parameter links and the translator's build
//! (`XSEMU_SHADER_BUILD`, a hash of this crate's sources), so a second launch reads its translations back instead of
//! making them again. A program's static samplers are placed again when it is read back: where one lands elsewhere
//! than its translation says, the translation is made again (stale). Refusals aren't kept. A file that doesn't read
//! back, or whose digest doesn't match its bytes, is a miss, and one that can't be written is counted, never an error. Plain Rust.

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::container::NativeProgram;
use crate::dxil::md5::md5;
use crate::translate::{Attribute, PlaceSampler, Refusals, Translated, translate_on_host};

/// The translator's build, which every key holds.
pub const BUILD: &str = env!("XSEMU_SHADER_BUILD");

const MAGIC: &[u8; 4] = b"XSL1";

/// What the cache did.
pub struct Stats {
    /// Translations read back, made because none was kept, and made again because a kept one was stale.
    pub hits: AtomicU64,
    pub misses: AtomicU64,
    pub stale: AtomicU64,
    /// Translations kept, and ones that couldn't be written.
    pub kept: AtomicU64,
    pub unwritten: AtomicU64,
}

pub static STATS: Stats = Stats {
    hits: AtomicU64::new(0),
    misses: AtomicU64::new(0),
    stale: AtomicU64::new(0),
    kept: AtomicU64::new(0),
    unwritten: AtomicU64::new(0),
};

static FOLDER: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Keeps translations in `folder` from now on (made if missing), or stops with `None`.
pub fn set_folder(folder: Option<PathBuf>) -> std::io::Result<()> {
    if let Some(f) = &folder {
        std::fs::create_dir_all(f)?;
    }
    *FOLDER.lock().unwrap_or_else(|e| e.into_inner()) = folder;
    Ok(())
}

/// Whether translations are kept.
pub fn enabled() -> bool {
    FOLDER.lock().unwrap_or_else(|e| e.into_inner()).is_some()
}

/// [`translate_on_host`] of `native`, read back from the cache where it holds it.
pub fn translate(
    native: &NativeProgram,
    params: Option<&[(u8, u8)]>,
    attributes: &[Attribute],
    place: &mut PlaceSampler<'_>,
) -> Result<Translated, Refusals> {
    let Some(folder) = FOLDER.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
        return translate_on_host(native, params, attributes, place);
    };
    let key = key(native, params, attributes);
    let path = folder.join(format!("{}.xsl", hex(&key)));
    if let Some((t, placed)) = std::fs::read(&path).ok().and_then(|b| decode(&b)) {
        if t.samplers.iter().zip(&placed).all(|(w, &at)| place(w) == Some(at)) {
            STATS.hits.fetch_add(1, Ordering::Relaxed);
            return Ok(t);
        }
        STATS.stale.fetch_add(1, Ordering::Relaxed);
    } else {
        STATS.misses.fetch_add(1, Ordering::Relaxed);
    }
    let mut placed = Vec::new();
    let t = translate_on_host(native, params, attributes, &mut |w| {
        let at = place(w);
        if let Some(at) = at {
            placed.push((*w, at));
        }
        at
    })?;
    let at: Option<Vec<u32>> = t.samplers.iter().map(|w| placed.iter().find(|(p, _)| p == w).map(|&(_, at)| at)).collect();
    let kept = at.is_some_and(|at| {
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, encode(&t, &at)).and_then(|()| std::fs::rename(&tmp, &path)).is_ok()
    });
    let counter = if kept { &STATS.kept } else { &STATS.unwritten };
    counter.fetch_add(1, Ordering::Relaxed);
    Ok(t)
}

/// The key of `native`'s translation: the build, the stage's parameter links and fetched attributes, every field of
/// `native` but its code, and its code.
fn key(native: &NativeProgram, params: Option<&[(u8, u8)]>, attributes: &[Attribute]) -> [u8; 16] {
    let fields = NativeProgram {
        stage: native.stage,
        wave: native.wave,
        vgprs: native.vgprs,
        sgprs: native.sgprs,
        lds_bytes: native.lds_bytes,
        layout: native.layout.clone(),
        used: native.used.clone(),
        io: native.io.clone(),
        code: Vec::new(),
    };
    let mut data = Vec::with_capacity(4 * native.code.len() + 256);
    data.extend_from_slice(BUILD.as_bytes());
    match params {
        Some(params) => {
            data.push(1);
            data.extend_from_slice(&(params.len() as u32).to_le_bytes());
            data.extend(params.iter().flat_map(|&(a, b)| [a, b]));
        }
        None => data.push(0),
    }
    data.extend_from_slice(format!("{attributes:?}{fields:?}").as_bytes());
    data.extend(native.code.iter().flat_map(|w| w.to_le_bytes()));
    md5(&data)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

fn encode(t: &Translated, placed: &[u32]) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    let u32s = |out: &mut Vec<u8>, v: u32| out.extend_from_slice(&v.to_le_bytes());
    u32s(&mut out, t.container.len() as u32);
    out.extend_from_slice(&t.container);
    out.extend_from_slice(&[t.user_sgprs, u8::from(t.code_address), u8::from(t.uav_loads)]);
    u32s(&mut out, t.heap_slots.len() as u32);
    for &s in &t.heap_slots {
        u32s(&mut out, s);
    }
    u32s(&mut out, t.samplers.len() as u32);
    for (w, &at) in t.samplers.iter().zip(placed) {
        for &x in w {
            u32s(&mut out, x);
        }
        u32s(&mut out, at);
    }
    u32s(&mut out, t.samples);
    let digest = md5(&out);
    out.extend_from_slice(&digest);
    out
}

/// Bytes read in order.
struct Reader<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let s = self.b.get(self.at..self.at.checked_add(n)?)?;
        self.at += n;
        Some(s)
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    /// A count of `size`-byte items, no more than the bytes left hold.
    fn count(&mut self, size: usize) -> Option<usize> {
        let n = self.u32()? as usize;
        (n.checked_mul(size)? <= self.b.len() - self.at).then_some(n)
    }
}

/// A kept translation and where each of its static samplers was placed; `None` for bytes that aren't one.
fn decode(b: &[u8]) -> Option<(Translated, Vec<u32>)> {
    let (b, digest) = b.split_at_checked(b.len().checked_sub(16)?)?;
    if md5(b) != digest {
        return None;
    }
    let mut r = Reader { b, at: 0 };
    if r.take(4)? != MAGIC {
        return None;
    }
    let n = r.count(1)?;
    let container = r.take(n)?.to_vec();
    let flags = r.take(3)?;
    let slots = r.count(4)?;
    let heap_slots = (0..slots).map(|_| r.u32()).collect::<Option<Vec<_>>>()?;
    let count = r.count(20)?;
    let mut samplers = Vec::with_capacity(count);
    let mut placed = Vec::with_capacity(count);
    for _ in 0..count {
        samplers.push([r.u32()?, r.u32()?, r.u32()?, r.u32()?]);
        placed.push(r.u32()?);
    }
    let samples = r.u32()?;
    if r.at != b.len() {
        return None;
    }
    let t = Translated {
        container,
        user_sgprs: flags[0],
        heap_slots,
        code_address: flags[1] != 0,
        uav_loads: flags[2] != 0,
        samplers,
        samples,
    };
    Some((t, placed))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn translated() -> Translated {
        Translated {
            container: b"DXBC and the rest".to_vec(),
            user_sgprs: 3,
            heap_slots: vec![0, 2],
            code_address: true,
            uav_loads: false,
            samplers: vec![[1, 2, 3, 4], [5, 6, 7, 8]],
            samples: 9,
        }
    }

    #[test]
    fn a_kept_translation_reads_back_and_nothing_else_does() {
        let t = translated();
        let bytes = encode(&t, &[10, 11]);
        let (back, placed) = decode(&bytes).unwrap();
        assert_eq!(back.container, t.container);
        assert_eq!((back.user_sgprs, back.code_address, back.uav_loads, back.samples), (3, true, false, 9));
        assert_eq!((back.heap_slots, back.samplers, placed), (t.heap_slots, t.samplers, vec![10, 11]));
        for n in 0..bytes.len() {
            assert!(decode(&bytes[..n]).is_none(), "cut at {n}");
        }
        assert!(decode(&[bytes.clone(), vec![0]].concat()).is_none(), "trailing bytes");
        let mut huge = bytes.clone();
        huge[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode(&huge).is_none());
        let mut damaged = bytes.clone();
        damaged[10] ^= 1;
        assert!(decode(&damaged).is_none(), "a damaged payload");
    }

    /// A wave32 compute program reading an image through a table at `s4` and sampling it with a static S# whose first
    /// word is `s0`.
    fn sampling(s0: u32) -> NativeProgram {
        use crate::container::native::{ComputeIo, RootParam, RootType};
        use crate::container::{HwStage, StageIo, Wave};
        use crate::isa::Operand::{Int, Literal, Sgpr};
        let mut a = crate::testing::Asm::new();
        a.sop1("s_mov_b32", Sgpr(5), Int(0));
        a.smem("s_load_dwordx8", 8, 4, 32, None);
        for (k, x) in [s0, 0, 0, 0].into_iter().enumerate() {
            a.sop1("s_mov_b32", Sgpr(40 + k as u8), Literal(x));
        }
        a.image("image_sample_lz", 4, 0, 8, 40, 0xF, 1);
        NativeProgram {
            stage: HwStage::Cs,
            wave: Wave::W32,
            vgprs: 256,
            sgprs: 106,
            lds_bytes: 0,
            layout: vec![RootParam { root: RootType::Table, table_offset_dwords: 0, sgprs: 1, base_register: 0, user_data: 4, slot: 1 }],
            used: Vec::new(),
            io: StageIo::Cs(ComputeIo { rsrc2: 8 << 1 | 1 << 7 | 2 << 11, threads: [64, 1, 1] }),
            code: a.finish(),
        }
    }

    #[test]
    fn a_translation_is_kept_read_back_and_made_again_when_its_inputs_or_samplers_change() {
        let counts = || [&STATS.hits, &STATS.misses, &STATS.stale, &STATS.kept].map(|n| n.load(Ordering::Relaxed));
        let folder = std::env::temp_dir().join(format!("xsemu-shader-cache-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        set_folder(Some(folder.clone())).unwrap();
        let program = sampling(0x0009_0000);
        let run = |p: &NativeProgram, params: Option<&[(u8, u8)]>, at: u32| {
            let before = counts();
            let t = translate(p, params, &[], &mut |_| Some(at)).unwrap_or_else(|e| panic!("{e}"));
            let after = counts();
            (t, [0, 1, 2, 3].map(|i| after[i] - before[i]))
        };
        let (made, did) = run(&program, None, 7);
        assert_eq!((made.samplers.len(), did), (1, [0, 1, 0, 1]), "cold: made and kept");
        let (back, did) = run(&program, None, 7);
        assert_eq!(did, [1, 0, 0, 0], "warm: read back");
        assert_eq!((back.container, back.samplers), (made.container.clone(), made.samplers.clone()));
        assert_eq!(run(&program, Some(&[(0, 0)]), 7).1, [0, 1, 0, 1], "other parameter links");
        assert_eq!(run(&sampling(0x0009_0001), None, 7).1, [0, 1, 0, 1], "other code");
        let mut fields = program.clone();
        fields.vgprs = 128;
        assert_eq!(run(&fields, None, 7).1, [0, 1, 0, 1], "another field");
        assert_eq!(run(&program, None, 8).1, [0, 0, 1, 1], "its sampler placed elsewhere");
        let file = std::fs::read_dir(&folder)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|f| std::fs::read(f).ok().and_then(|b| decode(&b)).is_some_and(|(_, at)| at == [8]))
            .expect("the remade translation is kept");
        let mut bytes = std::fs::read(&file).unwrap();
        bytes[20] ^= 1;
        std::fs::write(&file, bytes).unwrap();
        assert_eq!(run(&program, None, 8).1, [0, 1, 0, 1], "a damaged file");
        set_folder(None).unwrap();
        let _ = std::fs::remove_dir_all(&folder);
    }
}
