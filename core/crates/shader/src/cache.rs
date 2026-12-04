//! The translation cache (L1, docs/core/ARCHITECTURE.md section 7): each program the host translates, kept in a
//! folder on the PC under a key of everything the translation reads (the program's code and every other field of its
//! [`NativeProgram`], whether a container or a serialized pipeline gave them), the stage's parameter links and the translator's build
//! (`XSEMU_SHADER_BUILD`, a hash of this crate's sources), so a second launch reads its translations back instead of
//! making them again. A program's static samplers are placed again when it is read back: where one lands elsewhere
//! than its translation says, the translation is made again (stale). A refusal is kept too, as the text of each reason
//! and its count, so a refused program is refused again at once with the same reasons ([`Refusal::Kept`]); but not
//! one that may change ([`Refusal::lasting`]). A file that doesn't read back, or whose digest doesn't match its bytes,
//! is a miss, and one that can't be written is counted, never an error.
//!
//! Whether or not translations are kept on the PC, each one this process makes or reads back is remembered, up to
//! [`REMEMBERED_BYTES`] of DXIL with the oldest forgotten first, so a program that several pipelines share is translated
//! or read once a launch. Plain Rust.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::binding::ConstantTable;
use crate::container::NativeProgram;
use crate::dxil::md5::md5;
use crate::hash::FxMap;
use crate::translate::{Attribute, Known, PlaceSampler, Refusal, Refusals, Translated, translate_on_host};

/// The translator's build, which every key holds.
pub const BUILD: &str = env!("XSEMU_SHADER_BUILD");

const MAGIC: &[u8; 4] = b"XSL3";
const REFUSED_MAGIC: &[u8; 4] = b"XSR1";

/// The longest refusal reason read back.
const MAX_REASON: usize = 512;

/// DXIL bytes the process remembers translations for.
pub const REMEMBERED_BYTES: usize = 256 << 20;

/// What the cache did.
pub struct Stats {
    /// Translations and refusals found in memory, this process having made or read them already.
    pub remembered: AtomicU64,
    /// Translations read back, and refusals read back.
    pub hits: AtomicU64,
    pub refusals_read: AtomicU64,
    /// Programs translated because none was kept (or nothing is kept on the PC), and because a kept one was stale; of
    /// those, the ones translated and the ones refused.
    pub misses: AtomicU64,
    pub stale: AtomicU64,
    pub made: AtomicU64,
    pub refused: AtomicU64,
    /// Refusals not kept because they may change: a static sampler the host couldn't place.
    pub passing: AtomicU64,
    /// Translations and refusals kept on the PC, and ones that couldn't be written.
    pub kept: AtomicU64,
    pub unwritten: AtomicU64,
    /// Nanoseconds spent reading back, making translations, and making translations that ended refused.
    pub read_ns: AtomicU64,
    pub made_ns: AtomicU64,
    pub refused_ns: AtomicU64,
}

pub static STATS: Stats = Stats {
    remembered: AtomicU64::new(0),
    hits: AtomicU64::new(0),
    refusals_read: AtomicU64::new(0),
    misses: AtomicU64::new(0),
    stale: AtomicU64::new(0),
    made: AtomicU64::new(0),
    refused: AtomicU64::new(0),
    passing: AtomicU64::new(0),
    kept: AtomicU64::new(0),
    unwritten: AtomicU64::new(0),
    read_ns: AtomicU64::new(0),
    made_ns: AtomicU64::new(0),
    refused_ns: AtomicU64::new(0),
};

/// A translation and where each of its static samplers was placed, or a refusal.
#[derive(Clone)]
enum Kept {
    Made(Translated, Vec<u32>),
    Refused(Refusals),
}

/// The translations this process made or read back, oldest first, and their DXIL bytes.
#[derive(Default)]
struct Remembered {
    by_key: FxMap<[u8; 16], Arc<Kept>>,
    order: VecDeque<[u8; 16]>,
    bytes: usize,
}

static REMEMBERED: Mutex<Option<Remembered>> = Mutex::new(None);

fn recall(key: &[u8; 16]) -> Option<Arc<Kept>> {
    REMEMBERED.lock().unwrap_or_else(|e| e.into_inner()).as_ref()?.by_key.get(key).cloned()
}

/// The bytes a remembered entry counts for: its DXIL, or a refusal's reasons at a nominal size each.
fn size(kept: &Kept) -> usize {
    match kept {
        Kept::Made(t, _) => t.container.len(),
        Kept::Refused(r) => r.0.len() * 64,
    }
}

fn remember(key: [u8; 16], kept: Kept) {
    let mut guard = REMEMBERED.lock().unwrap_or_else(|e| e.into_inner());
    let r = guard.get_or_insert_with(Remembered::default);
    r.bytes += size(&kept);
    match r.by_key.insert(key, Arc::new(kept)) {
        Some(old) => r.bytes -= size(&old),
        None => r.order.push_back(key),
    }
    while r.bytes > REMEMBERED_BYTES
        && let Some(old) = r.order.pop_front()
    {
        if let Some(k) = r.by_key.remove(&old) {
            r.bytes -= size(&k);
        }
    }
}

/// Forgets every remembered translation, so the next of each is made or read back again.
pub fn forget() {
    *REMEMBERED.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

fn add_ns(counter: &AtomicU64, since: Instant) {
    counter.fetch_add(since.elapsed().as_nanos() as u64, Ordering::Relaxed);
}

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

/// What the cache did: translations remembered, read back and made, refusals read back and made, and the time each
/// took; and what it kept on the PC, or that it keeps nothing there.
pub fn describe() -> String {
    let get = |n: &AtomicU64| n.load(Ordering::Relaxed);
    let ms = |n: &AtomicU64| format!("{:.0} ms", get(n) as f64 / 1e6);
    let s = &STATS;
    let mut text = format!(
        "{} from memory; {} translations and {} refusals read back in {}; {} new and {} stale: {} translated in {}, {} \
         refused in {} ({} of them may change)",
        get(&s.remembered),
        get(&s.hits),
        get(&s.refusals_read),
        ms(&s.read_ns),
        get(&s.misses),
        get(&s.stale),
        get(&s.made),
        ms(&s.made_ns),
        get(&s.refused),
        ms(&s.refused_ns),
        get(&s.passing),
    );
    if enabled() {
        text += &format!("; {} kept, {} not written", get(&s.kept), get(&s.unwritten));
    } else {
        text += "; none kept on the PC";
    }
    text
}

/// [`translate_on_host`] of `native`, from memory or read back from the cache where it holds it.
pub fn translate(
    native: &NativeProgram,
    params: Option<&[(u8, u8)]>,
    attributes: &[Attribute],
    place: &mut PlaceSampler<'_>,
    known: &Known,
) -> Result<Translated, Refusals> {
    let key = key(native, params, attributes, known);
    let placed_alike =
        |place: &mut PlaceSampler<'_>, t: &Translated, placed: &[u32]| t.samplers.iter().zip(placed).all(|(w, &at)| place(w) == Some(at));
    if let Some(kept) = recall(&key) {
        match &*kept {
            Kept::Refused(r) => {
                STATS.remembered.fetch_add(1, Ordering::Relaxed);
                return Err(r.clone());
            }
            Kept::Made(t, placed) if placed_alike(place, t, placed) => {
                STATS.remembered.fetch_add(1, Ordering::Relaxed);
                return Ok(t.clone());
            }
            Kept::Made(..) => {}
        }
    }
    let folder = FOLDER.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let path = folder.map(|f| f.join(format!("{}.xsl", hex(&key))));
    if let Some(path) = &path {
        let started = Instant::now();
        let read = std::fs::read(path).ok().and_then(|b| decode(&b));
        add_ns(&STATS.read_ns, started);
        match read {
            Some(Kept::Refused(r)) => {
                STATS.refusals_read.fetch_add(1, Ordering::Relaxed);
                remember(key, Kept::Refused(r.clone()));
                return Err(r);
            }
            Some(Kept::Made(t, placed)) if placed_alike(place, &t, &placed) => {
                STATS.hits.fetch_add(1, Ordering::Relaxed);
                remember(key, Kept::Made(t.clone(), placed));
                return Ok(t);
            }
            Some(Kept::Made(..)) => STATS.stale.fetch_add(1, Ordering::Relaxed),
            None => STATS.misses.fetch_add(1, Ordering::Relaxed),
        };
    } else {
        STATS.misses.fetch_add(1, Ordering::Relaxed);
    }
    let mut placed = Vec::new();
    let started = Instant::now();
    let made = translate_on_host(
        native,
        params,
        attributes,
        &mut |w| {
            let at = place(w);
            if let Some(at) = at {
                placed.push((*w, at));
            }
            at
        },
        known,
    );
    let kept = match &made {
        Ok(t) => {
            add_ns(&STATS.made_ns, started);
            STATS.made.fetch_add(1, Ordering::Relaxed);
            let at: Option<Vec<u32>> = t.samplers.iter().map(|w| placed.iter().find(|(p, _)| p == w).map(|&(_, at)| at)).collect();
            at.map(|at| Kept::Made(t.clone(), at))
        }
        Err(r) => {
            add_ns(&STATS.refused_ns, started);
            STATS.refused.fetch_add(1, Ordering::Relaxed);
            let lasting = r.0.iter().all(|(r, _)| r.lasting());
            if !lasting {
                STATS.passing.fetch_add(1, Ordering::Relaxed);
            }
            lasting.then(|| Kept::Refused(r.clone()))
        }
    };
    if let Some(kept) = kept {
        if let Some(path) = &path {
            static WRITES: AtomicU64 = AtomicU64::new(0);
            let tmp = path.with_extension(format!("{}-{}.tmp", std::process::id(), WRITES.fetch_add(1, Ordering::Relaxed)));
            let written = std::fs::write(&tmp, encode(&kept)).and_then(|()| std::fs::rename(&tmp, path)).is_ok();
            let counter = if written { &STATS.kept } else { &STATS.unwritten };
            counter.fetch_add(1, Ordering::Relaxed);
        }
        remember(key, kept);
    }
    made
}

/// The key of `native`'s translation: the build, the stage's parameter links and fetched attributes, every field of
/// `native` but its code, and its code.
pub(crate) fn key(native: &NativeProgram, params: Option<&[(u8, u8)]>, attributes: &[Attribute], known: &Known) -> [u8; 16] {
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
    data.extend_from_slice(format!("{attributes:?}{fields:?}{known:?}").as_bytes());
    data.extend(native.code.iter().flat_map(|w| w.to_le_bytes()));
    md5(&data)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

fn encode(kept: &Kept) -> Vec<u8> {
    let u32s = |out: &mut Vec<u8>, v: u32| out.extend_from_slice(&v.to_le_bytes());
    let (t, placed) = match kept {
        Kept::Made(t, placed) => (t, placed),
        Kept::Refused(r) => {
            let mut out = REFUSED_MAGIC.to_vec();
            u32s(&mut out, r.0.len() as u32);
            for (reason, n) in &r.0 {
                let text = reason.to_string();
                u32s(&mut out, text.len() as u32);
                out.extend_from_slice(text.as_bytes());
                u32s(&mut out, *n);
            }
            let digest = md5(&out);
            out.extend_from_slice(&digest);
            return out;
        }
    };
    let mut out = MAGIC.to_vec();
    u32s(&mut out, t.container.len() as u32);
    out.extend_from_slice(&t.container);
    out.extend_from_slice(&[t.user_sgprs, u8::from(t.code_address), u8::from(t.uav_loads)]);
    u32s(&mut out, t.heap_slots.len() as u32);
    for &s in &t.heap_slots {
        u32s(&mut out, s);
    }
    u32s(&mut out, t.constant_tables.len() as u32);
    for c in &t.constant_tables {
        u32s(&mut out, c.slot);
        out.extend_from_slice(&[c.dword, u8::from(c.high.is_some())]);
        u32s(&mut out, c.high.unwrap_or(0));
        u32s(&mut out, c.entry);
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

/// A kept translation and where each of its static samplers was placed, or a kept refusal; `None` for bytes that
/// aren't one.
fn decode(b: &[u8]) -> Option<Kept> {
    let (b, digest) = b.split_at_checked(b.len().checked_sub(16)?)?;
    if md5(b) != digest {
        return None;
    }
    let mut r = Reader { b, at: 0 };
    let magic = r.take(4)?;
    if magic == REFUSED_MAGIC {
        let count = r.count(8)?;
        let mut reasons = Vec::with_capacity(count);
        for _ in 0..count {
            let len = r.count(1)?;
            if len > MAX_REASON {
                return None;
            }
            let text = std::str::from_utf8(r.take(len)?).ok()?;
            reasons.push((Refusal::Kept(crate::translate::interned(text)), r.u32()?));
        }
        return (r.at == b.len() && !reasons.is_empty()).then_some(Kept::Refused(Refusals(reasons)));
    }
    if magic != MAGIC {
        return None;
    }
    let n = r.count(1)?;
    let container = r.take(n)?.to_vec();
    let flags = r.take(3)?;
    let slots = r.count(4)?;
    let heap_slots = (0..slots).map(|_| r.u32()).collect::<Option<Vec<_>>>()?;
    let tables = r.count(14)?;
    let constant_tables = (0..tables)
        .map(|_| {
            let slot = r.u32()?;
            let [dword, wide] = r.take(2)? else { return None };
            let high = r.u32()?;
            let entry = r.u32()?;
            Some(ConstantTable { slot, dword: *dword, high: (*wide != 0).then_some(high), entry })
        })
        .collect::<Option<Vec<_>>>()?;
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
        constant_tables,
        code_address: flags[1] != 0,
        uav_loads: flags[2] != 0,
        samplers,
        samples,
    };
    Some(Kept::Made(t, placed))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The cache's folder, memory and counts are the process's: one test uses them at a time.
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

    fn translated() -> Translated {
        Translated {
            container: b"DXBC and the rest".to_vec(),
            user_sgprs: 3,
            heap_slots: vec![0, 2],
            constant_tables: vec![
                ConstantTable { slot: 1, dword: 2, high: Some(7), entry: 66 },
                ConstantTable { slot: 3, dword: 0, high: None, entry: 3 },
            ],
            code_address: true,
            uav_loads: false,
            samplers: vec![[1, 2, 3, 4], [5, 6, 7, 8]],
            samples: 9,
        }
    }

    #[test]
    fn a_kept_translation_reads_back_and_nothing_else_does() {
        let t = translated();
        let bytes = encode(&Kept::Made(t.clone(), vec![10, 11]));
        let Some(Kept::Made(back, placed)) = decode(&bytes) else { panic!("a translation") };
        assert_eq!(back.container, t.container);
        assert_eq!((back.user_sgprs, back.code_address, back.uav_loads, back.samples), (3, true, false, 9));
        assert_eq!((back.heap_slots, back.samplers, placed), (t.heap_slots, t.samplers, vec![10, 11]));
        assert_eq!(back.constant_tables, t.constant_tables);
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
        let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        let counts = || [&STATS.hits, &STATS.misses, &STATS.stale, &STATS.kept].map(|n| n.load(Ordering::Relaxed));
        let folder = std::env::temp_dir().join(format!("xsemu-shader-cache-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        set_folder(Some(folder.clone())).unwrap();
        let program = sampling(0x0009_0000);
        let run = |p: &NativeProgram, params: Option<&[(u8, u8)]>, at: u32| {
            let before = counts();
            let t = translate(p, params, &[], &mut |_| Some(at), &Known::default()).unwrap_or_else(|e| panic!("{e}"));
            let after = counts();
            (t, [0, 1, 2, 3].map(|i| after[i] - before[i]))
        };
        let (made, did) = run(&program, None, 7);
        assert_eq!((made.samplers.len(), did), (1, [0, 1, 0, 1]), "cold: made and kept");
        let remembered = STATS.remembered.load(Ordering::Relaxed);
        let (again, did) = run(&program, None, 7);
        assert_eq!((did, STATS.remembered.load(Ordering::Relaxed) - remembered), ([0; 4], 1), "remembered");
        assert_eq!(again.container, made.container);
        forget();
        let (back, did) = run(&program, None, 7);
        assert_eq!(did, [1, 0, 0, 0], "warm: read back");
        assert_eq!((back.container, back.samplers), (made.container.clone(), made.samplers.clone()));
        assert_eq!(run(&program, Some(&[(0, 0)]), 7).1, [0, 1, 0, 1], "other parameter links");
        assert_eq!(run(&sampling(0x0009_0001), None, 7).1, [0, 1, 0, 1], "other code");
        let mut fields = program.clone();
        fields.vgprs = 128;
        assert_eq!(run(&fields, None, 7).1, [0, 1, 0, 1], "another field");
        forget();
        assert_eq!(run(&program, None, 8).1, [0, 0, 1, 1], "its sampler placed elsewhere");
        let file = std::fs::read_dir(&folder)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|f| matches!(std::fs::read(f).ok().and_then(|b| decode(&b)), Some(Kept::Made(_, at)) if at == [8]))
            .expect("the remade translation is kept");
        let mut bytes = std::fs::read(&file).unwrap();
        bytes[20] ^= 1;
        std::fs::write(&file, bytes).unwrap();
        forget();
        assert_eq!(run(&program, None, 8).1, [0, 1, 0, 1], "a damaged file");
        set_folder(None).unwrap();
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn an_untraced_descriptors_shape_reads_back_with_its_refusal() {
        let why = crate::translate::interned("a T# not read from a table or a resource heap: user SGPRs (constants)");
        let refused = Refusals(vec![(Refusal::Form(crate::isa::Op::ImageLoad, why), 2)]);
        let text = refused.to_string();
        let Some(Kept::Refused(back)) = decode(&encode(&Kept::Refused(refused))) else { panic!("not read back") };
        assert_eq!(back.to_string(), text);
        assert!(text.ends_with("heap: user SGPRs (constants) (2)"), "{text}");
    }

    #[test]
    fn a_refusal_is_kept_and_read_back_with_its_reasons_but_not_one_that_may_change() {
        let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        let folder = std::env::temp_dir().join(format!("xsemu-shader-cache-refusals-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        set_folder(Some(folder.clone())).unwrap();
        let get = |n: &AtomicU64| n.load(Ordering::Relaxed);
        let mut program = sampling(0x0009_0002);
        program.stage = crate::container::HwStage::Ms;
        let refused = || translate(&program, None, &[], &mut |_| Some(1), &Known::default()).map(|_| ()).unwrap_err().to_string();
        let (made, kept) = (get(&STATS.refused), get(&STATS.kept));
        let first = refused();
        assert_eq!((get(&STATS.refused) - made, get(&STATS.kept) - kept), (1, 1), "refused and kept");
        forget();
        let read = get(&STATS.refusals_read);
        assert_eq!(refused(), first, "the same reasons");
        assert_eq!((get(&STATS.refusals_read) - read, get(&STATS.refused) - made), (1, 1), "read back, not made again");
        let unplaced = sampling(0x0009_0003);
        let (passing, unwritten) = (get(&STATS.passing), get(&STATS.unwritten));
        let why = translate(&unplaced, None, &[], &mut |_| None, &Known::default()).map(|_| ()).unwrap_err().to_string();
        assert!(why.ends_with("a static sampler the host can't make"), "{why}");
        assert_eq!((get(&STATS.passing) - passing, get(&STATS.unwritten) - unwritten), (1, 0), "a refusal that may change isn't kept");
        assert!(translate(&unplaced, None, &[], &mut |_| Some(2), &Known::default()).is_ok(), "placed later, it translates");
        set_folder(None).unwrap();
        let _ = std::fs::remove_dir_all(&folder);
    }
}
