//! The binder: what a list's root arguments become for one translated program, as the binding
//! contract (`xsemu_shader::binding`) lays it out. `b0` holds the program's user SGPRs as the
//! console's driver would have loaded them from the root arguments, placed by the program's root
//! layout; `b1` holds, per root slot holding a descriptor table, the table's index in the host heap
//! (or in the sampler remap). Plain Rust: the lists record into [`Roots`], and the gpu crate's
//! Windows side uploads what [`user_data`] and [`bindings`] give.

use xsemu_shader::binding::{Bindings, ConstantTable, KnownRun, MAX_TABLES, MAX_USER_SGPRS, RESOURCE_STRIDE, TABLES, UNRESOLVED};
use xsemu_shader::container::native::{HwStage, RootParam, RootType};
use xsemu_shader::translate::{BufferPlace, ImagePair, Known};

use std::sync::atomic::{AtomicBool, Ordering};

use super::rootsig::TableSpan;

/// Root parameters a root signature can have.
pub const ROOT_PARAMS: usize = MAX_TABLES;
/// Dwords of root constants one parameter can hold.
pub const ROOT_CONSTANTS: usize = 64;

/// One root parameter's argument, as the list last set it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Arg {
    Unset,
    /// Root constants, written dword by dword.
    Constants(Vec<u32>),
    /// A root CBV, SRV or UAV: a GPU address.
    Address(u64),
    /// A descriptor table: the GPU handle of its first descriptor, a console heap address.
    Table(u64),
}

/// The root arguments of one bind point (compute or graphics).
#[derive(Clone, Debug)]
pub struct RootArgs {
    /// The console root signature they were set for, by identity.
    signature: usize,
    args: Vec<Arg>,
}

impl Default for RootArgs {
    fn default() -> RootArgs {
        RootArgs { signature: 0, args: vec![Arg::Unset; ROOT_PARAMS] }
    }
}

impl RootArgs {
    /// A new root signature drops the arguments; the same one keeps them (null is ignored).
    pub fn set_signature(&mut self, signature: usize) {
        if signature != 0 && signature != self.signature {
            *self = RootArgs { signature, ..RootArgs::default() };
        }
    }

    pub fn set_table(&mut self, index: u32, handle: u64) {
        if let Some(a) = self.args.get_mut(index as usize) {
            *a = Arg::Table(handle);
        }
    }

    pub fn set_address(&mut self, index: u32, address: u64) {
        if let Some(a) = self.args.get_mut(index as usize) {
            *a = Arg::Address(address);
        }
    }

    /// `values` into the constants of parameter `index` from dword `offset`; past the last
    /// dword a parameter holds is dropped.
    pub fn set_constants(&mut self, index: u32, offset: u32, values: &[u32]) {
        let Some(a) = self.args.get_mut(index as usize) else { return };
        if !matches!(a, Arg::Constants(_)) {
            *a = Arg::Constants(vec![0; ROOT_CONSTANTS]);
        }
        let Arg::Constants(c) = a else { unreachable!("made above") };
        for (slot, &v) in c.iter_mut().skip(offset as usize).zip(values) {
            *slot = v;
        }
    }

    pub fn get(&self, index: usize) -> &Arg {
        self.args.get(index).unwrap_or(&Arg::Unset)
    }
}

/// A list's root state: both bind points and the heaps `SetDescriptorHeaps` named.
#[derive(Clone, Debug, Default)]
pub struct Roots {
    pub compute: RootArgs,
    pub graphics: RootArgs,
    /// The CBV/SRV/UAV heap's and the sampler heap's console addresses, 0 for none.
    pub resource_heap: u64,
    pub sampler_heap: u64,
}

/// User SGPRs a stage's hardware loads. A compute program's layout dwords past them are spilled ([`SPILL_FROM`]).
pub fn user_registers(stage: HwStage) -> u32 {
    if stage == HwStage::Cs { 16 } else { MAX_USER_SGPRS }
}

/// The first user-data dword the console's driver spills for a compute program: it writes the layout's dwords from
/// here on into a table in memory, dword `SPILL_FROM + k` at byte `4 * k`, and passes the table's address in user
/// SGPRs 0 and 1, from which the program loads them.
pub const SPILL_FROM: u32 = 16;

static SPILL: AtomicBool = AtomicBool::new(true);

/// Spills compute layouts past the stage's registers from now on (`gpu.spill_user_data`), or drops their dispatches.
pub fn set_spill(on: bool) {
    SPILL.store(on, Ordering::Relaxed);
}

pub fn spills() -> bool {
    SPILL.load(Ordering::Relaxed)
}

/// A program's user data: its user SGPRs, and the dwords spilled to a table in memory, whose address goes in SGPRs 0
/// and 1 (none for a layout within the stage's registers).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserData {
    pub sgprs: [u32; MAX_USER_SGPRS as usize],
    pub spilled: Vec<u32>,
}

/// A program's user data, `b0`'s dwords, from the root arguments its layout names: constants as set, a root
/// descriptor's 64-bit address as two dwords, a table's or a dynamic heap's 32-bit address (shader-visible heaps are
/// below 4 GiB). A compute layout's dwords past the stage's registers are spilled ([`SPILL_FROM`]); `Err` says why a
/// layout can't be bound: a graphics stage's past its registers, or a spilling compute layout that also puts a dword in
/// SGPR 0 or 1, where the table's address goes.
pub fn user_data(layout: &[RootParam], stage: HwStage, args: &RootArgs, roots: &Roots) -> Result<UserData, String> {
    let mut out = UserData { sgprs: [0; MAX_USER_SGPRS as usize], spilled: Vec::new() };
    let registers = user_registers(stage);
    let mut low = false;
    for p in layout {
        let mut held = [0u32; 2];
        let words: &[u32] = match (p.root, args.get(usize::from(p.slot))) {
            (RootType::Constants, Arg::Constants(c)) => &c[..c.len().min(p.sgprs as usize)],
            (RootType::Descriptor, &Arg::Address(a)) => {
                held = [a as u32, (a >> 32) as u32];
                &held
            }
            (RootType::Table, &Arg::Table(h)) => {
                held[0] = h as u32;
                &held[..1]
            }
            (RootType::ResourceHeap, _) => {
                held[0] = roots.resource_heap as u32;
                &held[..1]
            }
            (RootType::SamplerHeap, _) => {
                held[0] = roots.sampler_heap as u32;
                &held[..1]
            }
            _ => continue,
        };
        for (k, &w) in words.iter().enumerate() {
            let dword = u32::from(p.user_data) + k as u32;
            let sgpr = u32::from(stage.user_sgpr(p.user_data)) + k as u32;
            if sgpr < registers {
                low |= sgpr < 2;
                out.sgprs[sgpr as usize] = w;
            } else if stage == HwStage::Cs {
                let at = (dword - SPILL_FROM) as usize;
                if out.spilled.len() <= at {
                    out.spilled.resize(at + 1, 0);
                }
                out.spilled[at] = w;
            } else {
                return Err(format!("the program's root layout reaches user-data dword {dword}, past its stage's registers"));
            }
        }
    }
    if low && !out.spilled.is_empty() {
        return Err("the program's root layout spills past user-data dword 15 and also puts a dword in SGPR 0 or 1, where the spilled table's address goes".into());
    }
    Ok(out)
}

/// What a draw or dispatch binds for a program whose V#s are read at `places`: each V#'s word 3 as `read` gives it at
/// its place, in the table its table root argument names, where the root signature says that table's descriptors are
/// static while it is set (`static_tables`, by root slot), so the word read now is the one the list runs with. With
/// `volatile`, a place in a volatile table is read too and guarded (`Known::buffer_guarded`: the program checks the word
/// as it runs and reaches nothing through a V# that changed), its word going into `volatile` for the list's submit to
/// check ([`WordCheck`]). A place in the directly indexed heap, whose table isn't set or whose word can't be read is
/// left out, and the translation reads it as it runs. A V# in a static table whose range ([`KnownRun::range`]) `run`
/// gives a known run's entry for (the binder's next free one, holding the directory run that covers it) is known to be
/// in that run.
pub fn known(
    layout: &[RootParam],
    args: &RootArgs,
    static_tables: &[bool],
    places: &[BufferPlace],
    read: impl Fn(u64) -> Option<u32>,
    mut run: impl FnMut(u64, u64) -> Option<u8>,
    mut volatile: Option<&mut Vec<WordCheck>>,
) -> Known {
    let mut known = Known::default();
    for &place in places {
        let Some(p) = layout.get(place.param as usize) else { continue };
        let (RootType::Table, &Arg::Table(table), Some(&stays)) =
            (p.root, args.get(usize::from(p.slot)), static_tables.get(usize::from(p.slot)))
        else {
            continue;
        };
        let checks = match (stays, volatile.as_deref_mut()) {
            (true, _) => None,
            (false, Some(checks)) => Some(checks),
            (false, None) => continue,
        };
        let Some(at) = table.checked_add(u64::from(place.offset)) else { continue };
        let word = |i: u64| read(at.checked_add(4 * i)?);
        let Some(word3) = word(3) else { continue };
        known.buffer_word3.push((place, word3));
        if let Some(checks) = checks {
            known.buffer_guarded.push(place);
            checks.push(WordCheck { at: at + 12, word: word3, mask: !0 });
            continue;
        }
        let words = (|| Some([word(0)?, word(1)?, word(2)?, word3]))();
        if let Some(k) = words.and_then(KnownRun::range).and_then(|(base, bytes)| run(base, bytes)) {
            known.buffer_runs.push((place, k));
        }
    }
    known
}

/// A descriptor word a bind read from where the title may still change it until the list runs (a volatile table, or
/// for a T# the resource heap): its console heap address, the word read and the bits of it the build depends on (a
/// V#'s whole word 3, a T#'s format). The list's submit reads it again; the program checks it as it runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WordCheck {
    pub at: u64,
    pub word: u32,
    pub mask: u32,
}

impl WordCheck {
    /// Whether the descriptor still holds the bits the bind read.
    pub fn holds(&self, read: impl Fn(u64) -> Option<u32>) -> bool {
        read(self.at).is_some_and(|w| (w ^ self.word) & self.mask == 0)
    }
}

/// [`classes`]' answer: each T# place's number class, and the places checked as the program runs.
pub type Classes = (Vec<((u32, i64), u8)>, Vec<(u32, i64)>);

/// The bits of a T#'s word 1 that hold its format.
const TSHARP_FORMAT: u32 = 0x1FF << 20;

/// The number class of the T# at each of a program's image `places` (a root slot and a byte offset in its table or
/// heap, [`xsemu_shader::translate::image_places`]), read from its word 1's format where the root arguments put it, and
/// the places among them whose T# is checked as the program runs: those in a volatile table or the resource heap,
/// which a bind reads only with `volatile` (each word going into it for the list's submit to check). A place whose
/// slot holds neither a table nor a set heap, or whose word can't be read, is left out.
pub fn classes(
    layout: &[RootParam],
    args: &RootArgs,
    roots: &Roots,
    static_tables: &[bool],
    places: &[(u32, i64)],
    read: impl Fn(u64) -> Option<u32>,
    mut volatile: Option<&mut Vec<WordCheck>>,
) -> Classes {
    let (mut classes, mut guarded) = (Vec::new(), Vec::new());
    for &(k, offset) in places {
        let Some(p) = layout.iter().find(|p| u32::from(p.slot) == k) else { continue };
        let (base, stays) = match (p.root, args.get(k as usize)) {
            (RootType::Table, &Arg::Table(table)) => (table, static_tables.get(k as usize).copied().unwrap_or(false)),
            (RootType::ResourceHeap, _) if roots.resource_heap != 0 => (roots.resource_heap, false),
            _ => continue,
        };
        let checks = match (stays, volatile.as_deref_mut()) {
            (true, _) => None,
            (false, Some(checks)) => Some(checks),
            (false, None) => continue,
        };
        let Some(at) = base.checked_add_signed(offset).and_then(|a| a.checked_add(4)) else { continue };
        let Some(word1) = read(at) else { continue };
        classes.push(((k, offset), xsemu_shader::translate::image_class((word1 & TSHARP_FORMAT) >> 20)));
        if let Some(checks) = checks {
            guarded.push((k, offset));
            checks.push(WordCheck { at, word: word1, mask: TSHARP_FORMAT });
        }
    }
    (classes, guarded)
}

/// Why [`known`] reads no word 3 at `place`, `None` where it reads it; with `volatile`, it reads volatile tables too.
pub fn unread(
    layout: &[RootParam],
    args: &RootArgs,
    static_tables: &[bool],
    volatile: bool,
    place: BufferPlace,
    read: impl Fn(u64) -> Option<u32>,
) -> Option<String> {
    let Some(p) = layout.get(place.param as usize) else { return Some("its root parameter isn't in the program's layout".into()) };
    if p.root != RootType::Table {
        return Some(format!("its root parameter is {:?}, not a descriptor table", p.root));
    }
    let &Arg::Table(table) = args.get(usize::from(p.slot)) else { return Some("no table is set at its root slot".into()) };
    match static_tables.get(usize::from(p.slot)) {
        None if static_tables.is_empty() => return Some("the pipeline has no root signature".into()),
        None => return Some("its root slot is past the root signature's".into()),
        Some(false) if !volatile => {
            return Some("the root signature's table is volatile (version 1.0, or a range DESCRIPTORS_VOLATILE)".into());
        }
        Some(_) => {}
    }
    match table.checked_add(u64::from(place.offset) + 12).and_then(read) {
        None => Some("its word 3 isn't in a shader-visible heap".into()),
        Some(_) => None,
    }
}

/// Whether each of a program's image pairs (an image read and a store whose T#s are at fixed places of two root slots)
/// is two different descriptors where the root arguments set put their tables: at least a descriptor's stride apart.
/// A slot that holds neither a table nor the resource heap of `layout` (or holds the heap while none is set) says no.
pub fn images_apart(layout: &[RootParam], args: &RootArgs, roots: &Roots, pairs: &[ImagePair]) -> bool {
    let address = |(k, offset): (u32, i64)| {
        let base = match layout.iter().find(|p| u32::from(p.slot) == k)?.root {
            RootType::ResourceHeap => Some(roots.resource_heap).filter(|&h| h != 0)?,
            RootType::Table => match *args.get(k as usize) {
                Arg::Table(h) => h,
                _ => return None,
            },
            _ => return None,
        };
        base.checked_add_signed(offset)
    };
    pairs.iter().all(|p| match (address(p.read), address(p.store)) {
        (Some(read), Some(store)) => read.abs_diff(store) >= u64::from(RESOURCE_STRIDE),
        _ => false,
    })
}

/// `b1`: the directory's and the remaps' places and the write-view offset (`base`), with each
/// root slot holding a table resolved: `resolve` gives a CBV/SRV/UAV table's resource remap index,
/// and `resolve_sampler` a sampler table's sampler remap index, each [`UNRESOLVED`] for an address
/// its kind of heap doesn't hold. The two kinds of heaps never share an address, so a table is
/// whichever resolves. A heap root parameter of `layout` resolves as a table at the start of the
/// heap `SetDescriptorHeaps` set for its kind, and each constant the program reads a table's
/// address from (`constant_tables`) as a table at that address, in its own entry.
pub fn bindings(
    args: &RootArgs,
    roots: &Roots,
    layout: &[RootParam],
    constant_tables: &[ConstantTable],
    base: &Bindings,
    resolve: impl Fn(u64) -> u32,
    resolve_sampler: impl Fn(u64) -> u32,
) -> Bindings {
    let mut b = Bindings { tables: [UNRESOLVED; TABLES], ..*base };
    let table = |h: u64| match resolve(h) {
        UNRESOLVED => resolve_sampler(h),
        i => i,
    };
    for (k, t) in b.tables.iter_mut().enumerate() {
        if let &Arg::Table(h) = args.get(k) {
            *t = table(h);
        }
    }
    for c in constant_tables {
        if let (Some(t), Arg::Constants(values)) = (b.tables.get_mut(c.entry as usize), args.get(c.slot as usize)) {
            *t = c.address(values).map_or(UNRESOLVED, table);
        }
    }
    for p in layout {
        let Some(t) = b.tables.get_mut(usize::from(p.slot)) else { continue };
        match p.root {
            RootType::ResourceHeap if roots.resource_heap != 0 => *t = resolve(roots.resource_heap),
            RootType::SamplerHeap if roots.sampler_heap != 0 => *t = resolve_sampler(roots.sampler_heap),
            _ => {}
        }
    }
    b
}

/// Points each root slot a program reaches images or samplers through (`heap_slots`) that `b` left [`UNRESOLVED`],
/// and whose argument is a table, at the table `loose` mirrors from its address and the span the root signature
/// gives it (`spans`, by root parameter): a title may write console descriptors anywhere and bind them as a table.
pub fn bind_loose_tables(
    b: &mut Bindings,
    args: &RootArgs,
    heap_slots: &[u32],
    spans: &[Option<TableSpan>],
    mut loose: impl FnMut(u64, TableSpan) -> Option<u32>,
) {
    for &k in heap_slots {
        let k = k as usize;
        let (Some(t), &Arg::Table(start), Some(&Some(span))) = (b.tables.get_mut(k), args.get(k), spans.get(k)) else { continue };
        if *t == UNRESOLVED
            && let Some(base) = loose(start, span)
        {
            *t = base;
        }
    }
}

/// The first root slot a program reaches images through (`heap_slots`) that `b` left
/// [`UNRESOLVED`]: images have no memory-addressed form, so that draw or dispatch can't run.
pub fn unresolved_image_slot(b: &Bindings, heap_slots: &[u32]) -> Option<u32> {
    heap_slots.iter().copied().find(|&k| b.tables.get(k as usize).is_none_or(|&t| t == UNRESOLVED))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn param(root: RootType, sgprs: u32, user_data: u8, slot: u8) -> RootParam {
        RootParam { root, table_offset_dwords: 0, sgprs, base_register: 0, user_data, slot }
    }

    #[test]
    fn root_arguments_become_the_user_sgprs_the_layout_names() {
        let mut args = RootArgs::default();
        args.set_signature(1);
        args.set_constants(0, 1, &[7, 8]);
        args.set_constants(0, 0, &[6]);
        args.set_address(1, 0x1234_5678_9abc_def0);
        args.set_table(2, 0x2000_0040);
        let roots = Roots { resource_heap: 0x3000_0000, sampler_heap: 0x3100_0000, ..Roots::default() };
        let layout = [
            param(RootType::Constants, 3, 0, 0),
            param(RootType::Descriptor, 2, 3, 1),
            param(RootType::Table, 1, 5, 2),
            param(RootType::ResourceHeap, 1, 6, 9),
            param(RootType::SamplerHeap, 1, 7, 9),
            param(RootType::StaticSampler, 0, 8, 3),
        ];
        let d = user_data(&layout, HwStage::Cs, &args, &roots).unwrap();
        assert!(d.spilled.is_empty());
        assert_eq!(d.sgprs[..9], [6, 7, 8, 0x9abc_def0, 0x1234_5678, 0x2000_0040, 0x3000_0000, 0x3100_0000, 0]);

        let merged = user_data(&layout[..1], HwStage::Gs, &args, &roots).unwrap();
        assert_eq!(merged.sgprs[8..11], [6, 7, 8], "merged stages take 8 system SGPRs first");
    }

    #[test]
    fn a_vsharp_whose_range_is_one_run_is_known_to_be_in_its_entry() {
        let mut args = RootArgs::default();
        args.set_signature(1);
        args.set_table(0, 0x2000_0000);
        let layout = [param(RootType::Table, 1, 0, 0)];
        let vsharps: [[u32; 4]; 3] = [[0x10_0000, 1, 256, 3 << 28], [0x20_0000, 1 | 16 << 16, 8, 1 << 28], [0x30_0000, 1, 512, 3 << 28]];
        let read = |at: u64| {
            let i = usize::try_from(at.checked_sub(0x2000_0000)? / 4).ok()?;
            vsharps.as_flattened().get(i).copied()
        };
        let mut ranges = Vec::new();
        let run = |base: u64, bytes: u64| {
            ranges.push((base, bytes));
            (base != 0x1_0030_0000).then_some(ranges.len() as u8 - 1)
        };
        let places = [0, 16, 32].map(|offset| BufferPlace { param: 0, offset });
        let known = known(&layout, &args, &[true], &places, read, run, None);
        assert_eq!(known.buffer_word3.len(), 3);
        assert_eq!(known.buffer_runs, [(places[0], 0)], "the raw V# in one run; the unchecked one asks for none");
        assert_eq!(ranges, [(0x1_0010_0000, 256), (0x1_0030_0000, 512)]);
    }

    #[test]
    fn a_bind_reads_each_tsharps_class_and_guards_those_the_title_may_change() {
        let mut args = RootArgs::default();
        args.set_signature(1);
        args.set_table(0, 0x2000_0000);
        args.set_table(2, 0x2100_0000);
        let roots = Roots { resource_heap: 0x3000_0000, ..Roots::default() };
        let layout = [
            param(RootType::Table, 1, 0, 0),
            param(RootType::ResourceHeap, 1, 1, 1),
            param(RootType::Table, 1, 2, 2),
            param(RootType::Table, 1, 3, 3),
        ];
        let format = |f: u32| f << 20 | 0x12;
        let read = |at: u64| match at {
            0x2000_0044 => Some(format(60)),
            0x3000_0084 => Some(format(61)),
            0x2100_0004 => Some(format(56)),
            _ => None,
        };
        let places = [(0, 0x40), (1, 0x80), (2, 0), (3, 0), (0, 0x100)];
        let statics = [true, false, false, false];
        let (classes, guarded) = classes(&layout, &args, &roots, &statics, &places, read, None);
        assert_eq!(
            classes,
            [((0, 0x40), 1)],
            "a static table's UINT T#; the heap, a volatile table, an unset one and an unreadable word are left out"
        );
        assert!(guarded.is_empty());
        let mut checks = Vec::new();
        let (classes, guarded) = classes_with(&layout, &args, &roots, &statics, &places, read, &mut checks);
        assert_eq!(
            classes,
            [((0, 0x40), 1), ((1, 0x80), 2), ((2, 0), 0)],
            "with volatile reads, the heap's SINT and a volatile table's UNORM"
        );
        assert_eq!(guarded, [(1, 0x80), (2, 0)]);
        assert_eq!(checks[0], WordCheck { at: 0x3000_0084, word: format(61), mask: TSHARP_FORMAT });
        assert!(checks[0].holds(|at| read(at).map(|w| w ^ 0xFF)), "a change past the format keeps the build");
        assert!(!checks[1].holds(|at| read(at).map(|w| w ^ 1 << 20)), "a format change doesn't");
    }

    fn classes_with(
        layout: &[RootParam],
        args: &RootArgs,
        roots: &Roots,
        statics: &[bool],
        places: &[(u32, i64)],
        read: impl Fn(u64) -> Option<u32>,
        checks: &mut Vec<WordCheck>,
    ) -> Classes {
        classes(layout, args, roots, statics, places, read, Some(checks))
    }

    #[test]
    fn a_word_3_left_unread_says_why() {
        let mut args = RootArgs::default();
        args.set_signature(1);
        args.set_table(0, 0x2000_0000);
        let layout = [param(RootType::Table, 1, 0, 0), param(RootType::Descriptor, 2, 2, 1), param(RootType::Table, 1, 4, 2)];
        let read = |at: u64| (at == 0x2000_000C).then_some(3 << 28);
        let place = |param| BufferPlace { param, offset: 0 };
        let why = |statics: &[bool], param| unread(&layout, &args, statics, false, place(param), read);
        assert_eq!(why(&[true, false, true], 0), None);
        assert!(why(&[false, false, true], 0).is_some_and(|w| w.contains("volatile")));
        assert!(why(&[], 0).is_some_and(|w| w.contains("no root signature")));
        assert!(why(&[true, false, true], 1).is_some_and(|w| w.contains("Descriptor")));
        assert!(why(&[true, false, true], 2).is_some_and(|w| w.contains("no table is set")));
        assert!(why(&[true, false, true], 3).is_some_and(|w| w.contains("isn't in the program's layout")));
    }

    #[test]
    fn a_bind_reads_each_vsharps_word_3_from_its_static_table() {
        let mut args = RootArgs::default();
        args.set_signature(1);
        args.set_table(2, 0x2000_0000);
        args.set_table(3, 0x2100_0000);
        let layout = [
            param(RootType::Table, 1, 0, 2),
            param(RootType::ResourceHeap, 1, 1, 9),
            param(RootType::Table, 1, 2, 4),
            param(RootType::Table, 1, 3, 3),
        ];
        let static_tables = [false, false, true, false, true, false, false, false, false, true];
        let place = |param, offset| BufferPlace { param, offset };
        let places = [place(0, 0x40), place(1, 0x20), place(2, 0), place(3, 0), place(0, 0x80), place(7, 0)];
        let read = |at: u64| (at != 0x2000_008C).then_some(at as u32 ^ 0xFF);
        let known = known(&layout, &args, &static_tables, &places, read, |_, _| None, None);
        assert_eq!(
            known.buffer_word3,
            [(place(0, 0x40), 0x2000_00B3)],
            "the heap, an unset table, a volatile table, an unreadable word and a parameter the layout lacks are left out"
        );
        assert!(known.buffer_runs.is_empty());
        let mut checks = Vec::new();
        let known = super::known(&layout, &args, &static_tables, &places, read, |_, _| Some(0), Some(&mut checks));
        assert_eq!(known.buffer_word3, [(place(0, 0x40), 0x2000_00B3), (place(3, 0), 0x2100_00F3)], "a volatile table is read too");
        assert_eq!(known.buffer_guarded, [place(3, 0)], "and its V# checked as the program runs");
        assert!(known.buffer_runs.iter().all(|&(p, _)| p != place(3, 0)), "a volatile table's V# takes no known run");
        assert_eq!(checks, [WordCheck { at: 0x2100_000C, word: 0x2100_00F3, mask: !0 }], "for its submit to check");
        assert!(checks[0].holds(read));
        assert!(!checks[0].holds(|at| read(at).map(|w| w ^ 1)), "a word 3 changed since the bind");
        assert!(unread(&layout, &args, &static_tables, false, place(3, 0), read).is_some());
        assert_eq!(unread(&layout, &args, &static_tables, true, place(3, 0), read), None);
    }

    #[test]
    fn image_pairs_are_apart_where_their_descriptors_are_a_stride_apart() {
        let mut args = RootArgs::default();
        args.set_signature(1);
        args.set_table(0, 0x2000_0000);
        args.set_table(1, 0x2000_0040);
        args.set_constants(3, 0, &[0x2000_0000]);
        let roots = Roots { resource_heap: 0x2000_0000, ..Roots::default() };
        let layout = [
            param(RootType::Table, 1, 0, 0),
            param(RootType::Table, 1, 1, 1),
            param(RootType::ResourceHeap, 1, 2, 2),
            param(RootType::Constants, 1, 3, 3),
        ];
        let pair = |read, store| ImagePair { read, store };
        assert!(images_apart(&layout, &args, &roots, &[pair((0, 0), (1, 0)), pair((0, 0x80), (1, 0))]));
        assert!(!images_apart(&layout, &args, &roots, &[pair((0, 0), (1, 0)), pair((0, 0x40), (1, 0))]), "one descriptor");
        assert!(!images_apart(&layout, &args, &roots, &[pair((2, 0x40), (1, 0))]), "the heap's descriptor is the table's");
        assert!(!images_apart(&layout, &args, &roots, &[pair((0, 0x30), (1, 0))]), "less than a stride apart");
        assert!(!images_apart(&layout, &args, &roots, &[pair((3, 0), (1, 0))]), "a slot of constants");
        assert!(!images_apart(&layout, &args, &roots, &[pair((5, 0), (1, 0))]), "a slot the layout lacks");
        assert!(!images_apart(&layout, &args, &Roots::default(), &[pair((2, 0x80), (1, 0))]), "no heap set");
        assert!(images_apart(&layout, &args, &roots, &[pair((2, 0x80), (1, 0))]));
    }

    #[test]
    fn a_compute_layout_past_the_registers_spills_from_dword_16() {
        let mut args = RootArgs::default();
        args.set_signature(1);
        args.set_address(0, 0x0000_0012_3456_7000);
        args.set_constants(1, 0, &[1, 2, 3, 4]);
        let layout = [param(RootType::Descriptor, 2, 16, 0), param(RootType::Constants, 4, 20, 1)];
        let d = user_data(&layout, HwStage::Cs, &args, &Roots::default()).unwrap();
        assert_eq!(d.spilled, [0x3456_7000, 0x12, 0, 0, 1, 2, 3, 4], "dword 16 + k at k, a gap left 0");
        assert_eq!(d.sgprs, [0; MAX_USER_SGPRS as usize], "SGPRs 0 and 1 take the table's address when it is made");
    }

    #[test]
    fn a_layout_past_the_registers_that_cant_spill_is_refused() {
        let mut args = RootArgs::default();
        args.set_constants(0, 0, &[1; 4]);
        args.set_constants(1, 0, &[1; 2]);
        let past = [param(RootType::Constants, 4, 14, 0)];
        assert!(user_data(&past, HwStage::Ps, &args, &Roots::default()).is_ok(), "graphics stages have 32");
        let low = [param(RootType::Constants, 2, 0, 1), param(RootType::Constants, 4, 14, 0)];
        assert!(user_data(&low, HwStage::Cs, &args, &Roots::default()).unwrap_err().contains("SGPR 0 or 1"));
        let ok = [param(RootType::Constants, 2, 2, 1), param(RootType::Constants, 4, 14, 0)];
        let d = user_data(&ok, HwStage::Cs, &args, &Roots::default()).unwrap();
        assert_eq!((d.sgprs[2..4].to_vec(), d.sgprs[14..16].to_vec(), d.spilled), (vec![1, 1], vec![1, 1], vec![1, 1]));
        let gs = [param(RootType::Constants, 4, 30, 0)];
        assert!(user_data(&gs, HwStage::Gs, &args, &Roots::default()).unwrap_err().contains("dword 30"), "8 system SGPRs first");
    }

    #[test]
    fn a_new_root_signature_drops_the_arguments_and_the_same_one_keeps_them() {
        let mut args = RootArgs::default();
        args.set_signature(1);
        args.set_table(3, 0x100);
        args.set_signature(1);
        args.set_signature(0);
        assert_eq!(args.get(3), &Arg::Table(0x100));
        args.set_signature(2);
        assert_eq!(args.get(3), &Arg::Unset);
        args.set_table(99, 1);
        args.set_constants(0, 63, &[1, 2]);
        assert_eq!(args.get(0), &Arg::Constants([vec![0; 63], vec![1]].concat()), "past the last dword is dropped");
    }

    #[test]
    fn tables_resolve_to_host_indices_of_their_kind() {
        let mut args = RootArgs::default();
        args.set_table(0, 0x1000);
        args.set_table(2, 0x9000);
        args.set_table(3, 0x5);
        args.set_address(1, 0x1000);
        let base = Bindings {
            directory_top: 1,
            directory: 2,
            sampler_remap: 3,
            null_write_view: 500,
            resource_remap: 4,
            tables: [0; TABLES],
            start_instance: 0,
            clock: 0,
            first_vertex: 0,
            null_view: 0,
            reserved: [0; 2],
            vertex_buffers: [[0; 4]; xsemu_shader::binding::VERTEX_BUFFER_SLOTS as usize],
            known_runs: Default::default(),
        };
        let resolve = |a| if a == 0x1000 { 40 } else { UNRESOLVED };
        let resolve_sampler = |a| if a == 0x9000 { 7 } else { UNRESOLVED };
        let b = bindings(&args, &Roots::default(), &[], &[], &base, resolve, resolve_sampler);
        assert_eq!((b.directory_top, b.directory, b.sampler_remap, b.null_write_view, b.resource_remap), (1, 2, 3, 500, 4));
        assert_eq!(b.tables[..5], [40, UNRESOLVED, 7, UNRESOLVED, UNRESOLVED]);
    }

    #[test]
    fn heap_root_parameters_resolve_as_tables_at_their_heaps_start() {
        let base = Bindings {
            directory_top: 1,
            directory: 2,
            sampler_remap: 3,
            null_write_view: 500,
            resource_remap: 4,
            tables: [0; TABLES],
            start_instance: 0,
            clock: 0,
            first_vertex: 0,
            null_view: 0,
            reserved: [0; 2],
            vertex_buffers: [[0; 4]; xsemu_shader::binding::VERTEX_BUFFER_SLOTS as usize],
            known_runs: Default::default(),
        };
        let layout = [param(RootType::ResourceHeap, 1, 0, 4), param(RootType::SamplerHeap, 1, 1, 5), param(RootType::Table, 1, 2, 6)];
        let resolve = |a| if a == 0x3000_0000 { 900 } else { UNRESOLVED };
        let resolve_sampler = |a| if a == 0x3100_0000 { 60 } else { UNRESOLVED };
        let roots = Roots { resource_heap: 0x3000_0000, sampler_heap: 0x3100_0000, ..Roots::default() };
        let b = bindings(&RootArgs::default(), &roots, &layout, &[], &base, resolve, resolve_sampler);
        assert_eq!(b.tables[4..7], [900, 60, UNRESOLVED]);
        assert_eq!(unresolved_image_slot(&b, &[4, 5]), None);
        assert_eq!(unresolved_image_slot(&b, &[4, 6]), Some(6), "a table never set");
        let none = bindings(&RootArgs::default(), &Roots::default(), &layout, &[], &base, resolve, resolve_sampler);
        assert_eq!(unresolved_image_slot(&none, &[4]), Some(4), "no heap set");
        assert_eq!(unresolved_image_slot(&none, &[70]), Some(70), "past the tables");
    }

    /// Root constants a program reads a table's address from resolve as a table at that address, in the entry of the
    /// constant it's read from: the low half from that constant, the high half the program's constant or the next
    /// constant; constants never set, or too few to hold the address, are unresolved. The root slots' own entries are
    /// left alone.
    #[test]
    fn table_addresses_in_root_constants_resolve_as_tables() {
        let base = Bindings {
            directory_top: 1,
            directory: 2,
            sampler_remap: 3,
            null_write_view: 500,
            resource_remap: 4,
            tables: [0; TABLES],
            start_instance: 0,
            clock: 0,
            first_vertex: 0,
            null_view: 0,
            reserved: [0; 2],
            vertex_buffers: [[0; 4]; xsemu_shader::binding::VERTEX_BUFFER_SLOTS as usize],
            known_runs: Default::default(),
        };
        let mut args = RootArgs::default();
        args.set_constants(0, 0, &[5, 0x9040]);
        args.set_constants(1, 0, &[0x1080, 0]);
        args.set_constants(3, 62, &[0x1000, 1]);
        let resolve = |a| if (0x1000..0x2000).contains(&a) { 40 + (a as u32 - 0x1000) / 64 } else { UNRESOLVED };
        let resolve_sampler = |a| if (0x9000..0xa000).contains(&a) { 7 + (a as u32 - 0x9000) / 16 } else { UNRESOLVED };
        let tables = [
            ConstantTable { slot: 0, dword: 1, high: Some(0), entry: MAX_TABLES as u32 + 1 },
            ConstantTable { slot: 1, dword: 0, high: None, entry: 1 },
            ConstantTable { slot: 2, dword: 2, high: Some(0), entry: MAX_TABLES as u32 + 2 },
            ConstantTable { slot: 3, dword: 63, high: None, entry: TABLES as u32 - 1 },
            ConstantTable { slot: 4, dword: 3, high: Some(1), entry: MAX_TABLES as u32 + 3 },
        ];
        args.set_constants(4, 3, &[0x1000]);
        let b = bindings(&args, &Roots::default(), &[], &tables, &base, resolve, resolve_sampler);
        assert_eq!(b.tables[1], 42, "a table read through one constant of its parameter, at the root slot's own entry");
        assert_eq!(b.tables[MAX_TABLES..MAX_TABLES + 4], [UNRESOLVED, 7 + 4, UNRESOLVED, UNRESOLVED]);
        assert_eq!(b.tables[TABLES - 1], UNRESOLVED, "constants too few to hold the address");
        assert!(b.tables[..MAX_TABLES].iter().enumerate().all(|(k, &t)| k == 1 || t == UNRESOLVED), "the other root slots' own entries");
    }

    /// An image or sampler slot no heap resolved, holding a table the root signature spans, becomes the table its
    /// address mirrors as; resolved slots, slots the program reads no images through, slots that aren't tables, and
    /// tables the root signature doesn't describe stay as they were, as does one the mirror can't make.
    #[test]
    fn unresolved_image_tables_become_loose_tables() {
        let mut args = RootArgs::default();
        args.set_table(0, 0x1000);
        args.set_table(1, 0x3d3c_f340);
        args.set_table(2, 0x5000);
        args.set_address(3, 0x6000);
        args.set_table(4, 0x7000);
        args.set_table(5, 0x8000);
        let mut b = Bindings {
            directory_top: 1,
            directory: 2,
            sampler_remap: 3,
            null_write_view: 500,
            resource_remap: 4,
            tables: [UNRESOLVED; TABLES],
            start_instance: 0,
            clock: 0,
            first_vertex: 0,
            null_view: 0,
            reserved: [0; 2],
            vertex_buffers: [[0; 4]; xsemu_shader::binding::VERTEX_BUFFER_SLOTS as usize],
            known_runs: Default::default(),
        };
        b.tables[0] = 40;
        let span = |descriptors, sampler| Some(TableSpan { descriptors, sampler });
        let spans = [span(Some(4), false), span(Some(8), false), span(Some(16), true), None, None, span(None, false)];
        let mut asked = Vec::new();
        bind_loose_tables(&mut b, &args, &[0, 1, 2, 3, 4, 5, 6], &spans, |start, span| {
            asked.push((start, span));
            (start != 0x8000).then_some(start as u32 / 0x1000)
        });
        assert_eq!(b.tables[..7], [40, 0x3d3c_f340 / 0x1000, 5, UNRESOLVED, UNRESOLVED, UNRESOLVED, UNRESOLVED]);
        assert_eq!(
            asked,
            [(0x3d3c_f340, spans[1].unwrap()), (0x5000, spans[2].unwrap()), (0x8000, spans[5].unwrap())],
            "only unresolved tables the root signature spans are mirrored"
        );
    }
}
