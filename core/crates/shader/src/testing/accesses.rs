//! The compile lever's tallies of what translations lower each console instruction to: the DXIL instructions its
//! lowering made and the ones the cleanup kept (`crate::dxil`'s simplify, before the driver's own optimisation), by
//! operation ([`super::set_op_costs`]) and, for the descriptor census, by access and by part of its lowering
//! ([`descriptor_census`]).

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::Ordering;

use crate::container::NativeProgram;
use crate::container::native::{ExportFormat, RootType};
use crate::dxil::module::Body;
use crate::ir::Program;
use crate::isa::{Fields, Format};
use crate::translate::descriptors::{Origin, trace};
use crate::translate::{Known, Lowered, Refusals, translate_on_host};

thread_local! {
    static CENSUS: RefCell<Option<HashMap<(usize, usize), Tallied>>> = const { RefCell::new(None) };
}

/// Whether the translation starting on this thread tallies what each instruction is lowered to.
pub(crate) fn tallying() -> bool {
    super::OP_COSTS_ON.load(Ordering::Relaxed) || CENSUS.with_borrow(Option::is_some)
}

/// DXIL instructions: the ones a lowering made, and the ones of them the cleanup kept.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cost {
    pub made: u32,
    pub kept: u32,
}

impl std::ops::AddAssign for Cost {
    fn add_assign(&mut self, other: Cost) {
        self.made += other.made;
        self.kept += other.kept;
    }
}

/// One instruction's cost, whole and by the parts its lowering names, each once in the order it first starts (`""`
/// for what comes before the first).
struct Tallied {
    cost: Cost,
    parts: Vec<(&'static str, Cost)>,
}

/// Tallies `lowered` against `body` after its cleanup: into the operation tally where it is on, and into the census
/// where one is being taken on this thread.
pub(crate) fn tally(body: &Body, lowered: &[Lowered]) {
    let placed = body.placed();
    let cost = |from: u32, to: u32| Cost { made: to - from, kept: (from..to).filter(|&i| placed[i as usize]).count() as u32 };
    let tallied = lowered.iter().map(|l| {
        let mut parts: Vec<(&'static str, Cost)> = Vec::new();
        let starts: Vec<(u32, &'static str)> = std::iter::once((l.insts.start, "")).chain(l.parts.iter().copied()).collect();
        for (k, &(from, name)) in starts.iter().enumerate() {
            let to = starts.get(k + 1).map_or(l.insts.end, |s| s.0);
            let c = cost(from, to);
            match parts.iter_mut().find(|p| p.0 == name) {
                Some(p) => p.1 += c,
                None if c.made > 0 => parts.push((name, c)),
                None => {}
            }
        }
        (l, Tallied { cost: cost(l.insts.start, l.insts.end), parts })
    });
    let ops = super::OP_COSTS_ON.load(Ordering::Relaxed);
    let mut census = CENSUS.take();
    let mut costs = ops.then(|| super::OP_COSTS.lock().unwrap_or_else(|e| e.into_inner()));
    for (l, t) in tallied {
        if let Some(costs) = &mut costs {
            let c = costs.entry(l.op).or_default();
            *c = (c.0 + 1, c.1 + u64::from(t.cost.made), c.2 + u64::from(t.cost.kept));
        }
        if let Some(census) = &mut census {
            census.insert(l.at, t);
        }
    }
    CENSUS.set(census);
}

/// How an access reaches its descriptor, as [`trace`] finds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Reach {
    /// Read from one place of a table or heap root parameter at no SGPR offset: where a bind reads its words
    /// (`crate::translate::buffer_places` for a buffer's).
    Place { param: usize, offset: i64 },
    /// Read from `n` places, a different one on different paths, followed as the program runs.
    Paths(usize),
    /// Read from a table at an SGPR offset: an index known only as the program runs.
    Indexed,
    /// Read from a table whose address is in root constants.
    ConstantTable,
    /// Read by a scalar load from an address the program read from memory or worked out.
    ThroughMemory,
    /// Made in registers: read from a VGPR's lane, or by scalar operations.
    InRegisters,
    /// Anything else, which the access's shape names.
    Other,
}

impl Reach {
    fn of(origin: &Origin) -> Reach {
        match origin {
            Origin::Indexed { soffset: Some(_), .. } => Reach::Indexed,
            Origin::Indexed { address: Some(_), .. } | Origin::Indexed { root: RootType::Constants, .. } => Reach::ConstantTable,
            &Origin::Indexed { param, offset, .. } => Reach::Place { param, offset },
            Origin::Followed { loads, .. } => Reach::Paths(loads.len()),
            Origin::Other(s) if s.contains("from an address") => Reach::ThroughMemory,
            Origin::Other(s) if s.starts_with("written by") => Reach::InRegisters,
            Origin::Other(_) => Reach::Other,
        }
    }

    /// Its class, without the place.
    pub fn class(&self) -> &'static str {
        match self {
            Reach::Place { .. } => "a fixed place",
            Reach::Paths(_) => "places by path",
            Reach::Indexed => "a dynamic index into a table",
            Reach::ConstantTable => "a table addressed in root constants",
            Reach::ThroughMemory => "loaded through memory",
            Reach::InRegisters => "built in registers",
            Reach::Other => "other",
        }
    }
}

/// A typed buffer access (`buffer_load_format_*`, `buffer_store_format_*`, `tbuffer_*`) or an image access
/// (`image_sample*`, `image_load*`, `image_store*`, `image_get_lod`) at block and index `at`: how it reaches its
/// descriptor (`shape` as [`Origin::shape`] names it), and its DXIL instructions, whole and by part of its lowering.
#[derive(Clone, Debug)]
pub struct Access {
    pub at: (usize, usize),
    pub op: &'static str,
    pub reach: Reach,
    pub shape: String,
    pub cost: Cost,
    pub parts: Vec<(&'static str, Cost)>,
}

/// Whether the descriptor census counts `op`, and how many descriptor dwords it reads.
fn counted(inst: &crate::isa::Inst) -> Option<(u8, u8)> {
    let name = inst.op.name();
    match &inst.fields {
        Fields::Buf(b)
            if matches!(inst.op.format(), Format::Mubuf | Format::Mtbuf)
                && ["buffer_load_format", "buffer_store_format", "tbuffer_"].iter().any(|p| name.starts_with(p)) =>
        {
            Some((b.srsrc, 4))
        }
        Fields::Mimg(m) if ["image_sample", "image_load", "image_store", "image_get_lod"].iter().any(|p| name.starts_with(p)) => {
            Some((m.srsrc, if m.r128 { 4 } else { 8 }))
        }
        _ => None,
    }
}

/// Every [`Access`] of `native`, translated for the host with `known` (and `params` for a vertex program), in program
/// order; the translation's refusals where it is refused.
pub fn descriptor_census(native: &NativeProgram, params: Option<&[(u8, u8)]>, known: &Known) -> Result<Vec<Access>, Refusals> {
    CENSUS.set(Some(HashMap::new()));
    let translated = translate_on_host(native, params, &[], &mut |_| Some(0), known);
    let mut tallied = CENSUS.take().unwrap_or_default();
    translated?;
    let code = native.code_with_exports(|_| ExportFormat::Abgr32);
    let Ok(program) = Program::build(&code, native.stage, native.wave) else { return Ok(Vec::new()) };
    let sources = crate::ir::sources::Sources::new(&program);
    let mut accesses = Vec::new();
    for (b, block) in program.blocks.iter().enumerate() {
        for (i, inst) in block.insts.iter().enumerate() {
            let Some((first, dwords)) = counted(inst) else { continue };
            let origin = trace(&sources, native, b as u32, i, first, dwords);
            let t = tallied.remove(&(b, i)).unwrap_or(Tallied { cost: Cost::default(), parts: Vec::new() });
            accesses.push(Access {
                at: (b, i),
                op: inst.op.name(),
                reach: Reach::of(&origin),
                shape: origin.shape(),
                cost: t.cost,
                parts: t.parts,
            });
        }
    }
    Ok(accesses)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::Wave;
    use crate::container::native::RootParam;
    use crate::isa::Operand::{Int, Literal, Null, Sgpr, Vgpr};
    use crate::testing::{Asm, Case, IMAGE_TABLE};
    use crate::translate::buffer_places;

    /// A V# word 3: DST_SEL x, y, z, w, format 77 (32_32_32_32 float), OOB_SELECT 3.
    const WORD3: u32 = 0x3004_DFAC;

    /// A compute program that reads its descriptors from the table at `IMAGE_TABLE` (root parameter 0, `s0`), at an SGPR
    /// offset (`s1`) where `dynamic`, runs `access` with them and stores each result dword, so the cleanup keeps what it
    /// reads. `beside_store` stores to an image whose T# is in root parameter 1's table (`s2`) first, so a sample may read
    /// the image it writes until a bind finds them apart.
    fn program(wave: Wave, access: &str, dynamic: bool, beside_store: bool) -> NativeProgram {
        let mut a = Asm::new();
        let at = dynamic.then_some(Sgpr(1));
        let high = Literal((IMAGE_TABLE >> 32) as u32);
        a.sop1("s_mov_b32", Sgpr(4), Sgpr(0));
        a.sop1("s_mov_b32", Sgpr(5), high);
        a.sop1("s_mov_b32", Sgpr(6), Sgpr(2));
        a.sop1("s_mov_b32", Sgpr(7), high);
        let results = if access.starts_with("image") {
            a.smem("s_load_dwordx8", 16, 4, 0, at);
            a.smem("s_load_dwordx4", 24, 4, 32, None);
            if beside_store {
                a.smem("s_load_dwordx8", 32, 6, 0, None);
            }
            a.inst(crate::testing::op("s_waitcnt"), Fields::Sopp { simm16: 0 });
            a.v("v_cvt_f32_u32", 20, &[Vgpr(0)]);
            a.v("v_mul_f32", 20, &[Literal(0.25f32.to_bits()), Vgpr(20)]);
            a.v("v_mov_b32", 21, &[Vgpr(20)]);
            if beside_store {
                for k in 0..4 {
                    a.v("v_mov_b32", 30 + k, &[Vgpr(20)]);
                }
                a.v("v_mov_b32", 22, &[Vgpr(0)]);
                a.v("v_mov_b32", 23, &[Int(0)]);
                a.image("image_store", 30, 22, 32, 0, 0xF, 1);
            }
            a.image(access, 8, 20, 16, 24, 0xF, 1);
            4
        } else {
            a.smem("s_load_dwordx4", 16, 4, 64, at);
            a.inst(crate::testing::op("s_waitcnt"), Fields::Sopp { simm16: 0 });
            if access.starts_with("buffer_store") {
                a.v("v_mov_b32", 8, &[Vgpr(0)]);
                a.v("v_cvt_f32_u32", 9, &[Vgpr(0)]);
                a.v("v_mov_b32", 10, &[Vgpr(9)]);
                a.v("v_mov_b32", 11, &[Vgpr(0)]);
            }
            a.buffer(access, 8, 0, 16, Null, 0, true, false);
            if access.starts_with("buffer_store") {
                0
            } else if access.ends_with("_x") {
                1
            } else {
                4
            }
        };
        a.v("v_lshlrev_b32", 1, &[Int(4), Vgpr(0)]);
        for k in 0..results {
            a.global("global_store_dword", 0, 8 + k, 1, Some(Sgpr(4)), 4 * k as i16);
        }
        let case = Case {
            name: String::new(),
            code: a.finish(),
            pixel: None,
            wave,
            threads: 64,
            groups: 1,
            user_data: vec![IMAGE_TABLE as u32, 16, IMAGE_TABLE as u32 + 0x100],
            dump: Vec::new(),
            floats: Vec::new(),
            memory: vec![(IMAGE_TABLE, vec![0; 128])],
            images: Vec::new(),
        };
        let mut native = case.native();
        let second = RootParam { user_data: 2, slot: 1, base_register: 1, ..native.layout[0] };
        native.layout.push(second);
        native
    }

    /// What the binder would give a pipeline for `native`: `WORD3` at each V# place, and its images apart.
    fn known(native: &NativeProgram) -> Known {
        let places = buffer_places(native).unwrap();
        Known { buffer_word3: places.into_iter().map(|p| (p, WORD3)).collect(), images_apart: true, ..Known::default() }
    }

    fn the_access(native: &NativeProgram, known: &Known, op: &str) -> Access {
        let accesses = descriptor_census(native, None, known).unwrap();
        let mut theirs = accesses.iter().filter(|a| a.op == op);
        let access = theirs.next().cloned().unwrap_or_else(|| panic!("no {op} in {accesses:?}"));
        assert!(theirs.next().is_none(), "{accesses:?}");
        access
    }

    /// A compute program that reads a T# from the table at `IMAGE_TABLE` and runs `access` (`image_load` or `image_store`
    /// of four channels) at x = the thread, y = 0: a load's results each read by the next of `ops` into v12 on and
    /// stored, so the cleanup keeps them, or a store's data each written by the next of `ops` from v0.
    fn classed(wave: Wave, access: &str, ops: &[&str]) -> NativeProgram {
        let mut a = Asm::new();
        a.sop1("s_mov_b32", Sgpr(4), Sgpr(0));
        a.sop1("s_mov_b32", Sgpr(5), Literal((IMAGE_TABLE >> 32) as u32));
        a.smem("s_load_dwordx8", 16, 4, 0, None);
        a.inst(crate::testing::op("s_waitcnt"), Fields::Sopp { simm16: 0 });
        a.v("v_mov_b32", 20, &[Vgpr(0)]);
        a.v("v_mov_b32", 21, &[Int(0)]);
        let store = access == "image_store";
        for k in 0..4u8 {
            if store {
                a.v(ops[usize::from(k) % ops.len()], 8 + k, &[Vgpr(0)]);
            }
        }
        a.image(access, 8, 20, 16, 0, 0xF, 1);
        if !store {
            a.v("v_lshlrev_b32", 1, &[Int(4), Vgpr(0)]);
            for k in 0..4u8 {
                a.v(ops[usize::from(k) % ops.len()], 12 + k, &[Vgpr(8 + k)]);
                a.global("global_store_dword", 0, 12 + k, 1, Some(Sgpr(4)), 4 * i16::from(k));
            }
        }
        let case = Case {
            name: String::new(),
            code: a.finish(),
            pixel: None,
            wave,
            threads: 64,
            groups: 1,
            user_data: vec![IMAGE_TABLE as u32],
            dump: Vec::new(),
            floats: Vec::new(),
            memory: vec![(IMAGE_TABLE, vec![0; 64])],
            images: Vec::new(),
        };
        case.native()
    }

    fn part_names(a: &Access) -> Vec<&'static str> {
        a.parts.iter().map(|p| p.0).collect()
    }

    /// A load whose results only integer to float conversions read takes the view they name, with no number format
    /// read and no float view; one they leave the sign of keeps both integer views; one read otherwise, or a sample,
    /// keeps all three. A store of conversion results takes the view of their type alone.
    #[test]
    fn a_type_the_code_shows_fixes_the_view() {
        for wave in [Wave::W32, Wave::W64] {
            let one = |access: &str, ops: &[&str]| {
                let a = the_access(&classed(wave, access, ops), &Known::default(), access);
                eprintln!("{wave:?} {access} by {ops:?}: made {} kept {}; parts {}", a.cost.made, a.cost.kept, parts(&a));
                a
            };
            let switched = one("image_load", &["v_add_nc_u32"]);
            assert!(["number format", "float view", "integer views"].iter().all(|p| part_names(&switched).contains(p)), "{switched:?}");
            let moved = one("image_load", &["v_cvt_f32_u32", "v_mov_b32"]);
            assert_eq!(part_names(&moved), part_names(&switched), "{moved:?}");
            for ops in [&["v_cvt_f32_u32"][..], &["v_cvt_f32_i32", "v_cvt_f64_i32"]] {
                let fixed = one("image_load", ops);
                assert!(!part_names(&fixed).iter().any(|p| ["number format", "float view"].contains(p)), "{fixed:?}");
                assert!(part_names(&fixed).contains(&"integer views"), "{fixed:?}");
                assert!(fixed.cost.kept < switched.cost.kept, "{fixed:?} against {switched:?}");
            }
            let either = one("image_load", &["v_cvt_f32_u32", "v_cvt_f32_i32", "v_cvt_f32_ubyte1"]);
            assert!(part_names(&either).contains(&"number format") && !part_names(&either).contains(&"float view"), "{either:?}");
            let stored = one("image_store", &["v_cvt_f32_u32"]);
            let moved = one("image_store", &["v_mov_b32"]);
            assert!(!part_names(&stored).contains(&"number format") && part_names(&moved).contains(&"number format"), "{stored:?}");
            assert!(stored.cost.kept < moved.cost.kept, "{stored:?} against {moved:?}");
        }
    }

    fn parts(a: &Access) -> String {
        a.parts
            .iter()
            .map(|(p, c)| format!("{} {}/{}", if p.is_empty() { "operands" } else { p }, c.made, c.kept))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// A V# at a fixed place known by its word 3 lowers to as many instructions as one not known, but the cleanup
    /// keeps far fewer of them: the format's decode folds after the tally the compile lever printed. A V# at a dynamic
    /// index has no place a bind reads, so it lowers alike either way.
    #[test]
    fn known_word_3_folds_a_typed_load_in_the_cleanup_not_in_the_lowering() {
        for wave in [Wave::W32, Wave::W64] {
            let accesses = [
                ("buffer_load_format_x", false),
                ("buffer_load_format_xyzw", false),
                ("buffer_store_format_xyzw", false),
                ("image_sample_lz", false),
                ("image_sample_lz", true),
            ];
            for (access, beside_store) in accesses {
                for dynamic in [false, true] {
                    let native = program(wave, access, dynamic, beside_store);
                    let generic = the_access(&native, &Known::default(), access);
                    let known = the_access(&native, &known(&native), access);
                    eprintln!(
                        "{wave:?} {access}{} {}: made {} kept {} generic, made {} kept {} known; generic parts {}; known parts {}",
                        if beside_store { " beside a store" } else { "" },
                        generic.reach.class(),
                        generic.cost.made,
                        generic.cost.kept,
                        known.cost.made,
                        known.cost.kept,
                        parts(&generic),
                        parts(&known)
                    );
                    assert_eq!(matches!(generic.reach, Reach::Place { .. }), !dynamic, "{generic:?}");
                    assert!(generic.cost.kept > 0 && generic.cost.kept <= generic.cost.made, "{generic:?}");
                    if dynamic {
                        assert_eq!(generic.reach, Reach::Indexed);
                        assert_eq!((known.cost, &known.parts), (generic.cost, &generic.parts), "no place, nothing known");
                    } else if access.starts_with("buffer") {
                        assert_eq!(known.cost.made, generic.cost.made, "known words fold after the lowering");
                        assert!(known.cost.kept * 4 < generic.cost.kept, "{known:?} against {generic:?}");
                    } else if beside_store {
                        assert!(known.cost.kept * 4 < generic.cost.kept, "{known:?} against {generic:?}");
                    }
                }
            }
        }
    }

    /// A typed buffer access by index alone at a place a typed view stands for lowers to one load or store on the
    /// view's handle: no directory, no address, no format decode, a handful of instructions kept against the word-3-known
    /// decode's.
    #[test]
    fn a_typed_view_keeps_a_handful_of_instructions_per_typed_access() {
        const STRUCTURED: u32 = WORD3 & !(3 << 28);
        for wave in [Wave::W32, Wave::W64] {
            for access in ["buffer_load_format_x", "buffer_load_format_xyzw", "buffer_store_format_xyzw"] {
                let native = program(wave, access, false, false);
                let places = buffer_places(&native).unwrap();
                let word3 = Known { buffer_word3: places.iter().map(|&p| (p, STRUCTURED)).collect(), ..Known::default() };
                let viewed = Known { buffer_views: places.iter().map(|&p| (p, 0)).collect(), ..word3.clone() };
                let (word3, viewed) = (the_access(&native, &word3, access), the_access(&native, &viewed, access));
                eprintln!(
                    "{wave:?} {access}: made {} kept {} word 3 known, made {} kept {} through a typed view; view parts {}",
                    word3.cost.made,
                    word3.cost.kept,
                    viewed.cost.made,
                    viewed.cost.kept,
                    parts(&viewed)
                );
                assert!(viewed.cost.kept <= 16, "{viewed:?}");
                assert!(viewed.cost.kept * 5 < word3.cost.kept, "{viewed:?} against {word3:?}");
                assert!(!viewed.parts.iter().any(|(p, _)| matches!(*p, "directory" | "format decode")), "{viewed:?}");
            }
        }
    }
}
