use std::collections::BTreeMap;

use super::*;
use crate::container::native::ComputeIo;
use crate::dxil::tests::dxv;
use crate::isa::{Valu, ValuEnc};

/// A wave32 compute program with `user` user SGPRs, the group's x id after them and three thread-id VGPRs.
fn cs(code: Vec<u32>, user: u8) -> NativeProgram {
    NativeProgram {
        stage: HwStage::Cs,
        wave: Wave::W32,
        vgprs: 256,
        sgprs: 106,
        lds_bytes: 0,
        layout: Vec::new(),
        used: Vec::new(),
        io: StageIo::Cs(ComputeIo { rsrc2: u32::from(user) << 1 | 1 << 7 | 2 << 11, threads: [64, 1, 1] }),
        code,
    }
}

enum Item {
    I(Inst),
    Label(&'static str),
    Branch(Op, &'static str),
}

fn assemble(items: Vec<Item>) -> Vec<u32> {
    let mut at = BTreeMap::new();
    let mut pos = 0u32;
    for item in &items {
        match item {
            Item::I(i) => pos += i.encode().len() as u32,
            Item::Label(l) => {
                at.insert(*l, pos);
            }
            Item::Branch(..) => pos += 1,
        }
    }
    let mut out = Vec::new();
    for item in items {
        match item {
            Item::I(i) => out.extend(i.encode()),
            Item::Label(_) => {}
            Item::Branch(op, l) => {
                let here = out.len() as i64;
                let simm16 = (i64::from(at[l]) - here - 1) as i16 as u16;
                out.extend(sopp(op, simm16).encode());
            }
        }
    }
    out
}

fn inst(op: Op, fields: Fields) -> Inst {
    Inst { op, words: 0, fields }
}

fn sop1(op: Op, sdst: Operand, src0: Operand) -> Item {
    Item::I(inst(op, Fields::Sop1 { sdst, src0 }))
}

fn sop2(op: Op, sdst: Operand, src0: Operand, src1: Operand) -> Item {
    Item::I(inst(op, Fields::Sop2 { sdst, src0, src1 }))
}

fn sopc(op: Op, src0: Operand, src1: Operand) -> Item {
    Item::I(inst(op, Fields::Sopc { src0, src1 }))
}

fn sopp(op: Op, simm16: u16) -> Inst {
    inst(op, Fields::Sopp { simm16 })
}

fn vop(op: Op, enc: ValuEnc, vdst: u8, src: &[Operand]) -> Item {
    let mut v = Valu { enc: Some(enc), vdst, ..Valu::default() };
    for (i, s) in src.iter().enumerate() {
        v.src[i] = Some(*s);
    }
    if enc == ValuEnc::Vopc {
        v.sdst = Some(Operand::VccLo);
    }
    if op == Op::VCndmaskB32 && enc == ValuEnc::Vop2 {
        v.src[2] = Some(Operand::VccLo);
    }
    Item::I(inst(op, Fields::Valu(v)))
}

fn check(name: &str, t: &Translated) {
    if let Some(verdict) = dxv(name, &t.container) {
        assert_eq!(verdict, Ok(()), "{name}");
    }
}

thread_local! {
    /// The module and main function of the last program translated on this thread.
    pub(super) static LAST: std::cell::RefCell<Option<(Module, crate::dxil::FuncId)>> = const { std::cell::RefCell::new(None) };
}

/// Of the last program translated, how many of main's conditional branches test `WaveReadLaneFirst`'s result, and
/// how many test anything else.
fn branches_through_first_lane() -> (usize, usize) {
    LAST.with(|last| {
        let last = last.borrow();
        let (m, main) = last.as_ref().expect("a program was translated");
        let body = m.function(*main).body.as_ref().expect("main has a body");
        let op = |v: Value| match v {
            Value::Inst(id) => Some(body.op(id)),
            _ => None,
        };
        let first_lane = |c: Value| match op(c) {
            Some(&crate::dxil::Op::Cmp(Pred::INe, w, _)) => {
                matches!(op(w), Some(&crate::dxil::Op::Call(f, _)) if m.function(f).name == "dx.op.waveReadLaneFirst.i32")
            }
            _ => false,
        };
        let conds: Vec<Value> = body
            .insts
            .iter()
            .filter_map(|i| match i.op {
                crate::dxil::Op::CondBr { cond, .. } => Some(cond),
                _ => None,
            })
            .collect();
        let uniform = conds.iter().filter(|&&c| first_lane(c)).count();
        (uniform, conds.len() - uniform)
    })
}

/// How many selects main of the last program translated has.
fn selects() -> usize {
    LAST.with(|last| {
        let last = last.borrow();
        let (m, main) = last.as_ref().expect("a program was translated");
        let body = m.function(*main).body.as_ref().expect("main has a body");
        body.blocks.iter().flatten().filter(|&&id| matches!(body.op(id), crate::dxil::Op::Select { .. })).count()
    })
}

/// A vector write where EXEC is the launch mask writes without a select: from the start, not inside an
/// `s_and_saveexec` region, and again once the region's saved mask is back.
#[test]
fn writes_where_exec_is_whole_leave_out_the_select() {
    use Op::*;
    use Operand::*;
    let writes = |d: u8| [vop(VAddNcU32, ValuEnc::Vop2, d, &[Int(3), Vgpr(0)]), vop(VMulLoU32, ValuEnc::Vop3, d + 1, &[Vgpr(d), Vgpr(0)])];
    let region = || [vop(VCmpGtU32, ValuEnc::Vopc, 0, &[Int(16), Vgpr(0)]), sop1(SAndSaveexecB32, Sgpr(6), VccLo)];
    let selects_of = |items: Vec<Item>| {
        let mut items = items;
        items.push(Item::I(sopp(SEndpgm, 0)));
        let t = translate_dumping(&cs(assemble(items), 0), &[Vgpr(1), Vgpr(2), Vgpr(3), Vgpr(4)]).unwrap();
        check("exec-whole", &t);
        selects()
    };
    assert_eq!(selects_of(writes(1).into_iter().collect()), 0);
    assert_eq!(selects_of(region().into_iter().chain(writes(1)).collect()), 2);
    for restore in [sop1(SMovB32, ExecLo, Sgpr(6)), sop2(SOrB32, ExecLo, ExecLo, Sgpr(6))] {
        let restored: Vec<Item> = region().into_iter().chain(writes(1)).chain([restore]).chain(writes(3)).collect();
        assert_eq!(selects_of(restored), 2);
    }
}

/// Where the float mode flushes fp32 denormals, a subnormal constant reaches an operation as a zero of its sign: the
/// host's compiler may fold an operation of constants without the mode.
#[test]
fn subnormal_constants_are_flushed_where_the_mode_flushes() {
    use Op::*;
    use Operand::*;
    let items = vec![
        Item::I(sopp(SDenormMode, 0xC)),
        vop(VMovB32, ValuEnc::Vop1, 8, &[Literal(0x0040_0000)]),
        vop(VMovB32, ValuEnc::Vop1, 9, &[Literal(0x4000_0000)]),
        vop(VFmacF32, ValuEnc::Vop2, 8, &[Literal(0x0080_0000), Vgpr(9)]),
        vop(VAddF32, ValuEnc::Vop2, 10, &[Literal(0x8040_0000), Vgpr(9)]),
        vop(VMovB32, ValuEnc::Vop1, 11, &[Literal(0x0040_0000)]),
        vop(VCubeidF32, ValuEnc::Vop3, 12, &[Vgpr(11), Int(0), Int(0)]),
        vop(VFmaMixF32, ValuEnc::Vop3p, 13, &[Vgpr(11), Vgpr(9), Vgpr(9)]),
        Item::I(sopp(SEndpgm, 0)),
    ];
    let t = translate_dumping(&cs(assemble(items), 0), &[Vgpr(8), Vgpr(10), Vgpr(12), Vgpr(13)]).unwrap();
    check("flushed-subnormals", &t);
    LAST.with(|last| {
        let mut last = last.borrow_mut();
        let (m, main) = last.as_mut().expect("a program was translated");
        let subnormals = [m.f32(f32::from_bits(0x0040_0000)), m.f32(f32::from_bits(0x8040_0000))];
        let body = m.function(*main).body.as_ref().expect("main has a body");
        let reads = |&id: &crate::dxil::module::InstId| match body.op(id) {
            crate::dxil::Op::Call(_, args) => args.iter().any(|a| subnormals.contains(a)),
            crate::dxil::Op::Bin(_, a, b, _) | crate::dxil::Op::Cmp(_, a, b) => subnormals.contains(a) || subnormals.contains(b),
            _ => false,
        };
        assert!(!body.blocks.iter().flatten().any(reads));
    });
}

/// The operations the ISA defines on a denormal input as it is keep a subnormal constant whatever the float mode: a
/// class compare classifies it as one, and `v_div_fmas_f32` multiplies and adds it.
#[test]
fn operations_on_denormal_inputs_keep_a_subnormal_constant() {
    use Operand::*;
    let mut a = crate::testing::Asm::new();
    a.inst(Op::SDenormMode, Fields::Sopp { simm16: 0xC });
    a.sop1("s_mov_b32", Sgpr(20), Literal(0x80));
    a.v3("v_cmp_class_f32", 0, Some(VccLo), &[Literal(0x0040_0000), Sgpr(20)], 0, 0);
    a.v3("v_cndmask_b32", 13, None, &[Int(0), Int(1), VccLo], 0, 0);
    a.v3("v_div_fmas_f32", 14, None, &[Literal(0x0040_0000), Vgpr(0), Vgpr(0)], 0, 0);
    let t = translate_dumping(&cs(a.finish(), 0), &[Vgpr(13), Vgpr(14)]).unwrap();
    check("denormal-inputs", &t);
    LAST.with(|last| {
        let mut last = last.borrow_mut();
        let (m, main) = last.as_mut().expect("a program was translated");
        let no = m.i1(false);
        let subnormal = m.f32(f32::from_bits(0x0040_0000));
        let body = m.function(*main).body.as_ref().expect("main has a body");
        let ballots_false = body.blocks.iter().flatten().any(|&id| match body.op(id) {
            crate::dxil::Op::Call(f, args) => m.function(*f).name == "dx.op.waveActiveBallot" && args.contains(&no),
            _ => false,
        });
        assert!(!ballots_false, "the class compare is true in every lane");
        let fmas =
            body.blocks.iter().flatten().any(|&id| matches!(body.op(id), crate::dxil::Op::Call(_, args) if args.contains(&subnormal)));
        assert!(fmas, "v_div_fmas_f32 reads the subnormal as it is");
    });
}

/// A loop on a user SGPR, a branch on EXEC around a divergent section, conversions and lane reads.
#[test]
fn loops_and_divergence_translate_to_valid_dxil() {
    use Item::*;
    use Op::*;
    use Operand::*;
    let code = assemble(vec![
        sop1(SMovB32, Sgpr(4), Int(0)),
        Label("loop"),
        sop2(SAddU32, Sgpr(4), Sgpr(4), Int(1)),
        sopc(SCmpLtU32, Sgpr(4), Sgpr(0)),
        Branch(SCbranchScc1, "loop"),
        vop(VCmpGtU32, ValuEnc::Vopc, 0, &[Int(16), Vgpr(0)]),
        sop1(SAndSaveexecB32, Sgpr(5), VccLo),
        Branch(SCbranchExecz, "skip"),
        vop(VCvtF32U32, ValuEnc::Vop1, 1, &[Vgpr(0)]),
        vop(VMulF32, ValuEnc::Vop2, 1, &[Float(crate::isa::InlineFloat::Half), Vgpr(1)]),
        vop(VCvtU32F32, ValuEnc::Vop1, 1, &[Vgpr(1)]),
        vop(VReadfirstlaneB32, ValuEnc::Vop1, 6, &[Vgpr(1)]),
        vop(VAddNcU32, ValuEnc::Vop2, 2, &[Sgpr(6), Vgpr(1)]),
        Label("skip"),
        sop2(SOrB32, ExecLo, ExecLo, Sgpr(5)),
        vop(VMbcntLoU32B32, ValuEnc::Vop3, 3, &[Int(-1), Int(0)]),
        vop(VCndmaskB32, ValuEnc::Vop2, 4, &[Vgpr(2), Vgpr(3)]),
        Item::I(sopp(SEndpgm, 0)),
    ]);
    let t = translate(&cs(code, 2)).unwrap();
    assert_eq!(t.user_sgprs, 2);
    check("loops", &t);
    assert_eq!(branches_through_first_lane().0, 2, "the loop's SCC test and the EXEC skip read their condition's first lane");
}

/// A console branch reads its condition's first lane, so the host sees it's uniform; the per-lane branch the translator
/// adds round a dump store tests the lane's own condition.
#[test]
fn console_branches_read_their_conditions_first_lane() {
    use Item::*;
    use Op::*;
    use Operand::*;
    let code = assemble(vec![
        sopc(SCmpLtU32, Sgpr(0), Int(4)),
        Branch(SCbranchScc1, "skip"),
        vop(VAddNcU32, ValuEnc::Vop2, 1, &[Int(1), Vgpr(0)]),
        Label("skip"),
        Item::I(sopp(SEndpgm, 0)),
    ]);
    let t = translate_dumping(&cs(code, 1), &[Vgpr(1)]).unwrap();
    check("uniform-branches", &t);
    let (uniform, per_lane) = branches_through_first_lane();
    assert_eq!(uniform, 1, "the SCC branch");
    assert!(per_lane > 0, "the dump stores where the thread is in the group");
}

#[test]
fn what_isnt_translated_is_refused_by_name() {
    let p = cs(assemble(vec![Item::I(sopp(Op::SSendmsg, 0)), Item::I(sopp(Op::SEndpgm, 0))]), 0);
    assert_eq!(translate(&p).unwrap_err(), Refusal::Op(Op::SSendmsg));
}

#[test]
fn dispatch_settings_the_host_cant_run_are_refused_by_name() {
    let with = |rsrc2: u32, threads: [u32; 3]| {
        let mut p = cs(assemble(vec![Item::I(sopp(Op::SEndpgm, 0))]), 0);
        p.io = StageIo::Cs(ComputeIo { rsrc2, threads });
        translate(&p)
    };
    assert!(with(2 << 11, [32, 32, 1]).is_ok(), "1024 threads, three thread ids");
    assert_eq!(with(3 << 11, [64, 1, 1]).unwrap_err(), Refusal::Dispatch("thread ids of the reserved TIDIG_COMP_CNT 3"));
    let over = Refusal::Dispatch("a thread group over the host's 1024 threads");
    assert_eq!(with(0, [1025, 1, 1]).unwrap_err(), over);
    assert_eq!(with(0, [u32::MAX, u32::MAX, u32::MAX]).unwrap_err(), over, "no product overflows");
}

/// VOP3 `v_fmac_f16` with `opsel` on its destination or third source is refused: which half the implicit accumulator
/// reads then is unknown on GFX10, and LLVM never emits it.
#[test]
fn fmac_f16_with_a_selected_accumulator_half_is_refused() {
    use Operand::*;
    for opsel in [0b0100, 0b1000] {
        let v = Valu { enc: Some(ValuEnc::Vop3), vdst: 2, opsel, src: [Some(Vgpr(0)), Some(Vgpr(1)), None], ..Valu::default() };
        let p = cs(assemble(vec![Item::I(inst(Op::VFmacF16, Fields::Valu(v))), Item::I(sopp(Op::SEndpgm, 0))]), 0);
        assert_eq!(translate(&p).unwrap_err(), Refusal::Form(Op::VFmacF16, "a half-selected accumulator"));
    }
}

/// DPP on a 64-bit compare, whose sources are register pairs, is refused rather than read without its lane shuffle.
#[test]
fn dpp_on_a_64_bit_compare_is_refused() {
    use Operand::*;
    let dpp = crate::isa::Dpp::Row { ctrl: 0x111, fetch_inactive: false, bound_ctrl: true, bank_mask: 0xF, row_mask: 0xF };
    for op in [Op::VCmpEqU64, Op::VCmpLtI64, Op::VCmpGtF64] {
        let v = Valu {
            enc: Some(ValuEnc::Vopc),
            sdst: Some(VccLo),
            dpp: Some(dpp),
            src: [Some(Vgpr(0)), Some(Vgpr(2)), None],
            ..Valu::default()
        };
        let p = cs(assemble(vec![Item::I(inst(op, Fields::Valu(v))), Item::I(sopp(Op::SEndpgm, 0))]), 0);
        assert_eq!(translate(&p).unwrap_err(), Refusal::Form(op, "DPP on a carry, a lane mask or a 64-bit operand"));
    }
}

/// SDWA forms the translator doesn't take are refused by what they are.
#[test]
fn sdwa_it_cant_take_is_refused_by_form() {
    use Op::*;
    use Operand::*;
    let sdwa = |op, enc, sdst, src: &[Operand], s: crate::isa::Sdwa| {
        let mut v = Valu { enc: Some(enc), vdst: 2, sdst, sdwa: Some(s), ..Valu::default() };
        for (i, o) in src.iter().enumerate() {
            v.src[i] = Some(*o);
        }
        Item::I(inst(op, Fields::Valu(v)))
    };
    let s = |src0_sel, src0_sext| crate::isa::Sdwa { dst_sel: 6, dst_unused: 0, src0_sel, src0_sext, src1_sel: 6, src1_sext: false };
    let cases = [
        (sdwa(VAddF32, ValuEnc::Vop2, None, &[Vgpr(0), Vgpr(1)], s(1, true)), "SDWA sign extension of a float source"),
        (sdwa(VCmpxGtU32, ValuEnc::Vopc, Some(Sgpr(4)), &[Vgpr(0), Vgpr(1)], s(0, false)), "SDWA v_cmpx with a scalar destination"),
        (sdwa(VReadfirstlaneB32, ValuEnc::Vop1, None, &[Vgpr(0)], s(0, false)), "SDWA on a double or a once-per-wave operation"),
        (sdwa(VMovB32, ValuEnc::Vop1, None, &[Vgpr(0)], s(7, false)), "an SDWA selection past the dword"),
    ];
    for (item, why) in cases {
        let Item::I(i) = &item else { unreachable!() };
        let op = i.op;
        let p = cs(assemble(vec![item, Item::I(sopp(SEndpgm, 0))]), 0);
        assert_eq!(translate(&p).unwrap_err(), Refusal::Form(op, why));
    }
}

/// The float mode set in the prologue becomes the function's denormal mode; every write or read the host can't take is
/// refused with its field and value.
#[test]
fn hardware_registers_are_tracked_or_refused_with_their_values() {
    use Op::*;
    use Operand::*;
    let hw = |id: u16, offset: u16, size: u16| id | offset << 6 | (size - 1) << 11;
    let setreg = |simm16, value| Item::I(inst(SSetregImm32B32, Fields::Sopk { sdst: Sgpr(0), simm16, imm32: Some(value) }));
    let k = |op, sdst, simm16| Item::I(inst(op, Fields::Sopk { sdst, simm16, imm32: None }));
    let nop = || vop(VNop, ValuEnc::Vop1, 0, &[]);
    let run = |items: Vec<Item>| {
        let mut items = items;
        items.push(Item::I(sopp(SEndpgm, 0)));
        let p = cs(assemble(items), 1);
        let program = Program::build(&p.code, p.stage, p.wave).unwrap();
        hwreg::scan(&program).map_err(Refusals::from).and_then(|f| translate(&p).map(|t| (f.mode, t)))
    };
    let refused = |items, want: &str| match run(items) {
        Err(e) => assert_eq!(e.to_string(), want),
        Ok(_) => panic!("{want}: translated"),
    };

    let (mode, t) = run(vec![setreg(hw(20, 0, 32), 0), setreg(hw(21, 0, 32), 0x400), Item::I(sopp(SDenormMode, 0xC)), nop()]).unwrap();
    assert_eq!(mode.denorm(), Some(Attr::Fp32DenormFtz));
    check("hwreg-ftz", &t);
    let (mode, t) = run(vec![setreg(hw(1, 0, 8), 0xF0), k(SGetregB32, Sgpr(4), hw(1, 4, 4)), nop(), setreg(hw(1, 4, 2), 3)]).unwrap();
    assert_eq!(mode.denorm(), Some(Attr::Fp32DenormPreserve));
    check("hwreg-preserve", &t);
    let (mode, _) = run(vec![k(SSetregB32, Sgpr(0), hw(20, 0, 32)), Item::I(sopp(SRoundMode, 0)), nop()]).unwrap();
    assert_eq!(mode.denorm(), None);
    let (mode, _) = run(vec![nop(), setreg(hw(1, 2, 2), 0), k(SGetregB32, Sgpr(4), hw(1, 2, 2))]).unwrap();
    assert_eq!(mode.denorm(), None);

    let (mode, _) =
        run(vec![nop(), Item::I(sopp(SRoundMode, 0xC)), nop(), setreg(hw(1, 2, 2), 1), nop(), Item::I(sopp(SRoundMode, 0))]).unwrap();
    assert_eq!(mode.denorm(), None);

    refused(vec![Item::I(sopp(SRoundMode, 1))], "s_round_mode of hwreg 1 [0:4] = 0x1 rounds fp32 other than to nearest even");
    refused(vec![setreg(hw(1, 0, 2), 3)], "s_setreg_imm32_b32 of hwreg 1 [0:2] = 0x3 rounds fp32 other than to nearest even");
    let branch = |after: Vec<Item>| {
        let mut items =
            vec![sopc(SCmpEqU32, Sgpr(0), Int(0)), Item::Branch(SCbranchScc1, "join"), Item::I(sopp(SRoundMode, 0xC)), Item::Label("join")];
        items.extend(after);
        items
    };
    let add = || vop(VAddF16, ValuEnc::Vop2, 2, &[Vgpr(0), Vgpr(1)]);
    run(branch(vec![nop(), Item::I(sopp(SRoundMode, 0)), add()])).unwrap();
    run(branch(vec![vop(VMinF16, ValuEnc::Vop2, 2, &[Vgpr(0), Vgpr(1)]), vop(VCvtF32F16, ValuEnc::Vop1, 3, &[Vgpr(2)])])).unwrap();
    refused(branch(vec![add()]), "v_add_f16 with fp16 rounding that differs by the path to it");
    refused(branch(vec![k(SGetregB32, Sgpr(4), hw(1, 2, 2))]), "s_getreg_b32 of hwreg 1 [2:4] reads float mode bits no write set");
    refused(
        vec![Item::I(sopp(SRoundMode, 0x4)), vop(VAddF64, ValuEnc::Vop3, 2, &[Vgpr(0), Vgpr(0)])],
        "v_add_f64 with fp64 rounding other than to nearest even",
    );
    refused(vec![setreg(hw(1, 4, 2), 1)], "s_setreg_imm32_b32 of hwreg 1 [4:6] = 0x1 flushes fp32 denormals on input or output alone");
    refused(vec![Item::I(sopp(SDenormMode, 3))], "s_denorm_mode of hwreg 1 [4:8] = 0x3 flushes fp16/fp64 denormals");
    refused(vec![setreg(hw(1, 8, 1), 1)], "s_setreg_imm32_b32 of hwreg 1 [8:9] = 0x1 sets MODE bits past the float mode");
    refused(
        vec![Item::I(sopp(SDenormMode, 0xC)), nop(), Item::I(sopp(SDenormMode, 0xF))],
        "s_denorm_mode of hwreg 1 [4:8] = 0xf changes the float mode after the program's start",
    );
    refused(vec![k(SSetregB32, Sgpr(0), hw(1, 4, 4))], "s_setreg_b32 of hwreg 1 [4:8] writes the float mode from a register");
    refused(vec![setreg(hw(4, 0, 32), 0)], "s_setreg_imm32_b32 of hwreg 4 [0:32] = 0x0 writes a register the translator doesn't model");
    refused(vec![k(SGetregB32, Sgpr(4), hw(4, 0, 32))], "s_getreg_b32 of hwreg 4 [0:32] reads a register the translator doesn't model");
    refused(vec![k(SGetregB32, Sgpr(4), hw(1, 4, 4))], "s_getreg_b32 of hwreg 1 [4:8] reads float mode bits no write set");
}

/// The walk goes past what it can't take: one attempt names every refused instruction, with how often each came up.
#[test]
fn every_refused_instruction_is_listed_with_its_count() {
    use Op::*;
    use Operand::*;
    let p = cs(
        assemble(vec![
            Item::I(sopp(SSendmsg, 0)),
            vop(VMqsadPkU16U8, ValuEnc::Vop3, 2, &[Int(2), Vgpr(0)]),
            sop2(SAddU32, Sgpr(4), Sgpr(0), Int(1)),
            Item::I(sopp(SSendmsg, 0)),
            vop(VNop, ValuEnc::Vop1, 0, &[]),
            Item::I(sopp(SEndpgm, 0)),
        ]),
        1,
    );
    let e = translate(&p).unwrap_err();
    assert_eq!(e.0, vec![(Refusal::Op(SSendmsg), 2), (Refusal::Op(VMqsadPkU16U8), 1)]);
    assert_eq!(e.to_string(), "s_sendmsg isn't translated yet (2); v_mqsad_pk_u16_u8 isn't translated yet");
}

#[test]
fn vector_memory_past_v255_is_refused() {
    let buf = |vaddr, vdata| crate::isa::Buf {
        offset: 0,
        offen: true,
        idxen: true,
        glc: false,
        dlc: false,
        slc: false,
        tfe: false,
        lds: false,
        vaddr,
        vdata,
        srsrc: 0,
        soffset: Operand::Null,
        format: None,
    };
    let flat =
        |addr, vdst| crate::isa::Flat { offset: 0, dlc: false, lds: false, glc: false, slc: false, addr, data: 0, saddr: None, vdst };
    for (op, fields) in [
        (Op::BufferLoadDwordx4, Fields::Buf(buf(0, 253))),
        (Op::BufferLoadDword, Fields::Buf(buf(255, 0))),
        (Op::GlobalLoadDwordx2, Fields::Flat(flat(0, 255))),
        (Op::GlobalLoadDword, Fields::Flat(flat(255, 0))),
    ] {
        let p = cs(assemble(vec![Item::I(inst(op, fields)), Item::I(sopp(Op::SEndpgm, 0))]), 0);
        assert_eq!(translate(&p).unwrap_err(), Refusal::Form(op, "VGPRs past v255"));
    }
    let cmpswap = |data, glc| crate::isa::Flat { glc, data, ..flat(0, 255) };
    let p = |f| cs(assemble(vec![Item::I(inst(Op::GlobalAtomicCmpswap, Fields::Flat(f))), Item::I(sopp(Op::SEndpgm, 0))]), 0);
    assert!(translate(&p(cmpswap(2, true))).is_ok(), "a compare-swap returns one dword, which fits in v255");
    assert_eq!(
        translate(&p(cmpswap(255, true))).unwrap_err(),
        Refusal::Form(Op::GlobalAtomicCmpswap, "VGPRs past v255"),
        "its new and compare values need two"
    );
}

/// A 64-lane program whose masks only steer its lanes runs as two 32-lane halves: compares and carries into register
/// pairs, a 64-bit saveexec and restore, a select and a carry-in on the masks. With a branch on EXEC, forward or back,
/// it runs as pairs.
#[test]
fn a_64_lane_program_runs_as_two_halves() {
    use Item::*;
    use Op::*;
    use Operand::*;
    let body = |branch: Option<Item>| {
        let mut items = vec![vop(VCmpGtU32, ValuEnc::Vopc, 0, &[Int(16), Vgpr(0)]), sop1(SAndSaveexecB64, Sgpr(6), VccLo)];
        items.extend(branch);
        items.extend([
            vop(VAddCoU32, ValuEnc::Vop3, 1, &[Vgpr(0), Int(-1)]),
            vop(VAddCoCiU32, ValuEnc::Vop3, 2, &[Vgpr(0), Int(0), Sgpr(8)]),
            Label("skip"),
            sop2(SOrB64, ExecLo, ExecLo, Sgpr(6)),
            vop(VCndmaskB32, ValuEnc::Vop2, 4, &[Vgpr(1), Vgpr(2)]),
            Item::I(sopp(SEndpgm, 0)),
        ]);
        let mut p = cs(assemble(items), 0);
        p.wave = Wave::W64;
        p
    };
    let layout_of = |p: &NativeProgram| layout(&Program::build(&p.code, p.stage, p.wave).unwrap());
    let plain = body(None);
    assert_eq!(layout_of(&plain), Layout::Halves);
    check("wave64-halves", &translate(&plain).unwrap());
    let skip = body(Some(Branch(SCbranchExecz, "skip")));
    assert_eq!(layout_of(&skip), Layout::Pairs);
    check("wave64-skip", &translate(&skip).unwrap());
    let code = assemble(vec![
        sop1(SMovB64, ExecLo, Int(-1)),
        Label("loop"),
        vop(VCmpGtU32, ValuEnc::Vopc, 0, &[Int(16), Vgpr(0)]),
        sop2(SAndn2B64, ExecLo, ExecLo, VccLo),
        Branch(SCbranchExecnz, "loop"),
        Item::I(sopp(SEndpgm, 0)),
    ]);
    let mut p = cs(code, 0);
    p.wave = Wave::W64;
    assert_eq!(layout_of(&p), Layout::Pairs);
    check("wave64-loop", &translate(&p).unwrap());
}

/// A 64-lane program with operations across its halves runs as pairs, two console lanes per host thread: first-lane,
/// lane reads and writes in both halves, `v_mbcnt` over the whole mask, a branch on VCCZ, and a mask counted.
#[test]
fn a_64_lane_program_with_cross_half_operations_runs_as_pairs() {
    use Item::*;
    use Op::*;
    use Operand::*;
    let code = assemble(vec![
        vop(VCmpGtU32, ValuEnc::Vopc, 0, &[Int(40), Vgpr(0)]),
        Branch(SCbranchVccz, "end"),
        vop(VReadfirstlaneB32, ValuEnc::Vop1, 6, &[Vgpr(0)]),
        vop(VReadlaneB32, ValuEnc::Vop3, 7, &[Vgpr(0), Literal(40)]),
        vop(VWritelaneB32, ValuEnc::Vop3, 1, &[Sgpr(7), Int(33)]),
        vop(VMbcntLoU32B32, ValuEnc::Vop3, 2, &[VccLo, Int(0)]),
        vop(VMbcntHiU32B32, ValuEnc::Vop3, 2, &[VccHi, Vgpr(2)]),
        sop1(SBcnt1I32B64, Sgpr(8), VccLo),
        vop(VAddNcU32, ValuEnc::Vop2, 3, &[Sgpr(8), Vgpr(2)]),
        Label("end"),
        Item::I(sopp(SEndpgm, 0)),
    ]);
    let mut p = cs(code, 0);
    p.wave = Wave::W64;
    let program = Program::build(&p.code, p.stage, p.wave).unwrap();
    assert_eq!(layout(&program), Layout::Pairs);
    let t = translate(&p).unwrap();
    check("wave64-pairs", &t);
}

/// `v_nop` and its kind carry a hash in their fields, modifiers included; they translate to nothing.
#[test]
fn an_operand_free_operation_ignores_its_hashed_fields() {
    let v = Valu { enc: Some(ValuEnc::Vop3), vdst: 0x55, opsel: 0b1010, abs: 3, neg: 5, clamp: true, ..Valu::default() };
    let p = cs(assemble(vec![Item::I(inst(Op::VNop, Fields::Valu(v))), Item::I(sopp(Op::SEndpgm, 0))]), 0);
    check("hashed-nop", &translate(&p).unwrap());
}

/// Every operation in every sample form of the decoder's tests, alone before `s_endpgm`: it is refused or translated,
/// never a panic, and what is translated passes the validator when one is set up.
#[test]
fn every_form_is_refused_or_valid() {
    let (mut done, mut refused) = (0, 0);
    let mut translated_ops = std::collections::BTreeSet::new();
    for &op in Op::ALL {
        for (n, form) in crate::isa::sample_forms(op).into_iter().enumerate() {
            let mut code = form.encode();
            code.extend(sopp(Op::SEndpgm, 0).encode());
            match translate(&cs(code, 4)) {
                Ok(t) => {
                    done += 1;
                    translated_ops.insert(op.name());
                    check(&format!("{}-{n}", op.name()), &t);
                }
                Err(_) => refused += 1,
            }
        }
    }
    eprintln!("{done} forms translated ({} operations), {refused} refused", translated_ops.len());
    assert!(translated_ops.len() > 200, "{}", translated_ops.len());
}

/// Every sample form after a first-lane read, as a 64-lane program, so it runs as pairs: each form lowered once per
/// console lane of a thread. What translates as a 32-lane program translates here too, and passes the validator.
#[test]
fn every_form_runs_as_pairs() {
    let mut done = 0;
    for &op in Op::ALL {
        for (n, form) in crate::isa::sample_forms(op).into_iter().enumerate() {
            let mut code = form.encode();
            code.extend(sopp(Op::SEndpgm, 0).encode());
            if translate(&cs(code.clone(), 4)).is_err() {
                continue;
            }
            let Item::I(first) = vop(Op::VReadfirstlaneB32, ValuEnc::Vop1, 100, &[Operand::Vgpr(0)]) else { unreachable!() };
            let mut p = cs([first.encode(), code].concat(), 4);
            p.wave = Wave::W64;
            assert_eq!(layout(&Program::build(&p.code, p.stage, p.wave).unwrap()), Layout::Pairs);
            let t = translate(&p).unwrap_or_else(|e| panic!("{}-{n}: {e}", op.name()));
            check(&format!("pairs-{}-{n}", op.name()), &t);
            done += 1;
        }
    }
    assert!(done > 300, "{done}");
}

/// Every operation in its plain form is refused or translated, and what is translated passes the validator when one is
/// set up. With `XSEMU_COVERAGE` set, prints each operation's verdict.
#[test]
fn every_operation_in_its_plain_form_is_refused_or_valid() {
    let list = std::env::var_os("XSEMU_COVERAGE").is_some();
    let mut done = 0;
    for &op in Op::ALL {
        let verdict = match super::coverage::coverage(op) {
            Ok(t) => {
                done += 1;
                check(&format!("plain-{}", op.name()), &t);
                "translated".to_owned()
            }
            Err(e) => e.to_string(),
        };
        if list {
            eprintln!("coverage {} {:?} {verdict}", op.name(), op.format());
        }
    }
    eprintln!("{done} of {} operations translated in their plain form", Op::ALL.len());
    assert!(done > 300, "{done}");
}

/// A pixel program with `input_addr`'s system values, 64 lanes or 32.
fn ps(code: Vec<u32>, wave: Wave, input_addr: u32) -> NativeProgram {
    NativeProgram {
        stage: HwStage::Ps,
        wave,
        vgprs: 256,
        sgprs: 106,
        lds_bytes: 0,
        layout: Vec::new(),
        used: Vec::new(),
        io: StageIo::Ps { inputs: Vec::new(), input_addr, db_shader_control: 0, patches: Vec::new(), exports: Default::default() },
        code,
    }
}

fn exp(target: u8, enable: u8, src: [u8; 4], valid_mask: bool) -> Item {
    Item::I(inst(Op::Exp, Fields::Exp(crate::isa::Exp { enable, target, compr: false, done: valid_mask, valid_mask, src })))
}

/// Barycentrics, the position as floats and fixed point, and coverage in; two colour targets and depth out, from a
/// branch on EXEC, and the valid-mask export's lanes kept.
#[test]
fn pixel_programs_translate_to_valid_dxil() {
    use Item::*;
    use Op::*;
    use Operand::*;
    // PERSP_CENTER (v0, v1), POS_X_FLOAT (v2), POS_Y_FLOAT (v3), SAMPLE_COVERAGE (v4), POS_FIXED_PT (v5).
    let addr = 1 << 1 | 1 << 8 | 1 << 9 | 1 << 14 | 1 << 15;
    for wave in [Wave::W64, Wave::W32] {
        let save = if wave == Wave::W64 { SAndSaveexecB64 } else { SAndSaveexecB32 };
        let code = assemble(vec![
            vop(VCmpGtF32, ValuEnc::Vopc, 0, &[Float(crate::isa::InlineFloat::Half), Vgpr(0)]),
            sop1(save, Sgpr(6), VccLo),
            Branch(SCbranchExecz, "skip"),
            vop(VMulF32, ValuEnc::Vop2, 6, &[Vgpr(1), Vgpr(2)]),
            exp(0, 0xF, [6, 3, 4, 5], false),
            exp(2, 0x3, [0, 1, 0, 0], false),
            Label("skip"),
            exp(8, 0x1, [2, 0, 0, 0], true),
            Item::I(sopp(SEndpgm, 0)),
        ]);
        let t = translate(&ps(code.clone(), wave, addr)).unwrap();
        check(&format!("pixel {wave:?}"), &t);
        let t = translate_dumping(&ps(code, wave, addr), &[Operand::Vgpr(0), Operand::Vgpr(6), Operand::Sgpr(6)]).unwrap();
        check(&format!("pixel {wave:?}, dumping"), &t);
    }
    let null = assemble(vec![exp(9, 0, [0; 4], true), Item::I(sopp(SEndpgm, 0))]);
    check("pixel, a null export alone", &translate(&ps(null, Wave::W64, 0)).unwrap());
    // PERSP_SAMPLE (v0, v1) and LINEAR_SAMPLE (v2, v3): a shader run per sample.
    let sample = assemble(vec![exp(0, 0xF, [0, 1, 2, 3], true), Item::I(sopp(SEndpgm, 0))]);
    check("pixel, sample barycentrics", &translate(&ps(sample, Wave::W32, 1 | 1 << 4)).unwrap());
    // A lane write to the upper half of a 64-lane pixel program, which has no pixels, and a read from it.
    let lanes = assemble(vec![
        vop(VWritelaneB32, ValuEnc::Vop3, 0, &[Int(7), Literal(32)]),
        vop(VReadlaneB32, ValuEnc::Vop3, 4, &[Vgpr(0), Literal(40)]),
        exp(0, 0x1, [0, 0, 0, 0], true),
        Item::I(sopp(SEndpgm, 0)),
    ]);
    check("pixel, upper-half lanes", &translate(&ps(lanes, Wave::W64, 0)).unwrap());
}

/// The line stipple coordinate, W, the front face and the ancillary word, read into a colour export, in both wave
/// sizes; and the front face and the ancillary word (its sample index) in a program that runs per sample.
#[test]
fn pixel_system_values_translate_to_valid_dxil() {
    for wave in [Wave::W32, Wave::W64] {
        let code = assemble(vec![exp(0, 0xF, [2, 3, 4, 5], true), Item::I(sopp(Op::SEndpgm, 0))]);
        let p = ps(code.clone(), wave, 1 << 1 | 1 << 7 | 1 << 11 | 1 << 12 | 1 << 13);
        check(&format!("pixel system values {wave:?}"), &translate(&p).unwrap());
        let per_sample = ps(code, wave, 1 << 0 | 1 << 12 | 1 << 13);
        check(&format!("pixel system values per sample {wave:?}"), &translate(&per_sample).unwrap());
    }
}

#[test]
fn what_a_pixel_program_needs_and_isnt_in_is_refused_by_name() {
    let end = || Item::I(sopp(Op::SEndpgm, 0));
    let pull_model = ps(assemble(vec![exp(0, 1, [0; 4], true), end()]), Wave::W64, 1 << 3);
    assert_eq!(translate(&pull_model).unwrap_err(), Refusal::Form(Op::SNop, "PERSP_PULL_MODEL"));
    let two = ps(assemble(vec![exp(0, 1, [0; 4], true), end()]), Wave::W64, 1 << 1 | 1 << 2);
    assert_eq!(translate(&two).unwrap_err(), Refusal::Form(Op::SNop, "two perspective or two linear barycentric sets"));
    let compr = Item::I(inst(
        Op::Exp,
        Fields::Exp(crate::isa::Exp { enable: 3, target: 0, compr: true, done: true, valid_mask: true, src: [0; 4] }),
    ));
    assert_eq!(
        translate(&ps(assemble(vec![compr, end()]), Wave::W32, 0)).unwrap_err(),
        Refusal::Form(Op::Exp, "a 16-bit export to a target without a 16-bit export format")
    );
}

/// `v_interp_p1`/`p2` and `v_interp_mov` of two attributes, one flat, into a colour export.
#[test]
fn interpolation_translates_to_valid_dxil() {
    use crate::container::native::{PsInput, Usage};
    let interp = |op, vdst, vsrc, attr, chan| Item::I(inst(op, Fields::Vintrp { vdst, vsrc, attr, chan }));
    let code = assemble(vec![
        interp(Op::VInterpP1F32, 2, 0, 0, 1),
        interp(Op::VInterpP2F32, 2, 1, 0, 1),
        interp(Op::VInterpMovF32, 3, 2, 1, 0),
        interp(Op::VInterpMovF32, 4, 0, 1, 2),
        exp(0, 0x7, [2, 3, 4, 0], true),
        Item::I(sopp(Op::SEndpgm, 0)),
    ]);
    let input =
        |attr, row, flat| PsInput { usage: Usage::Generic, row, mask: 0xF, attr, flat, linear: false, fp16: false, pack2: false, row2: 0 };
    let mut p = ps(code, Wave::W64, 1 << 1);
    if let StageIo::Ps { inputs, .. } = &mut p.io {
        *inputs = vec![input(0, 1, false), input(1, 3, true)];
    }
    check("interpolation", &translate(&p).unwrap());
    let flat = assemble(vec![interp(Op::VInterpMovF32, 0, 2, 0, 0), exp(0, 0x1, [0, 0, 0, 0], true), Item::I(sopp(Op::SEndpgm, 0))]);
    let mut q = ps(flat, Wave::W32, 0);
    q.io = p.io.clone();
    if let StageIo::Ps { input_addr, .. } = &mut q.io {
        *input_addr = 0;
    }
    check("flat interpolation alone", &translate(&q).unwrap());
    if let StageIo::Ps { inputs, .. } = &mut p.io {
        inputs.pop();
    }
    assert_eq!(translate(&p).unwrap_err(), Refusal::Form(Op::VInterpP1F32, "an attribute the stage data doesn't name"));
}

/// `v_interp_p1ll_f16` and `v_interp_p2_f16` of both halves of a 16-bit attribute (`_hi` writing the high half of the
/// result), and of a flat one, into a colour export; then the forms refused by name.
#[test]
fn half_interpolation_translates_to_valid_dxil() {
    use crate::container::native::{PsInput, Usage};
    use crate::isa::{Valu, ValuEnc};
    let interp = |a: &mut crate::testing::Asm, op: Op, vdst: u8, field: u16, i: u8, p1: Option<u8>, opsel: u8| {
        let attr = if field < 256 { Operand::Sgpr(field as u8) } else { Operand::Vgpr((field - 256) as u8) };
        let mut v = Valu { enc: Some(ValuEnc::Vop3), vdst, opsel, ..Valu::default() };
        v.src = [Some(attr), Some(Operand::Vgpr(i)), p1.map(Operand::Vgpr)];
        a.inst(op, Fields::Valu(v));
    };
    let program = |extra: &dyn Fn(&mut crate::testing::Asm)| {
        let mut a = crate::testing::Asm::new();
        interp(&mut a, Op::VInterpP1llF16, 2, 0x40, 0, None, 0);
        interp(&mut a, Op::VInterpP2F16, 3, 0x40, 1, Some(2), 0);
        interp(&mut a, Op::VInterpP1llF16, 4, 0x140, 0, None, 0);
        interp(&mut a, Op::VInterpP2F16, 3, 0x140, 1, Some(4), 8);
        interp(&mut a, Op::VInterpP1llF16, 5, 0x01, 0, None, 0);
        interp(&mut a, Op::VInterpP2F16, 5, 0x01, 1, Some(5), 0);
        extra(&mut a);
        a.inst(
            Op::Exp,
            Fields::Exp(crate::isa::Exp { enable: 0x3, target: 0, compr: false, done: true, valid_mask: true, src: [3, 5, 0, 0] }),
        );
        a.inst(Op::SEndpgm, Fields::Sopp { simm16: 0 });
        let mut p = ps(a.finish(), Wave::W64, 1 << 1);
        let input = |attr, row, flat, pack2| PsInput {
            usage: Usage::Generic,
            row,
            mask: 0xF,
            attr,
            flat,
            linear: false,
            fp16: true,
            pack2,
            row2: row,
        };
        if let StageIo::Ps { inputs, .. } = &mut p.io {
            *inputs = vec![input(0, 0, false, true), input(1, 1, true, false)];
        }
        p
    };
    check("half interpolation", &translate(&program(&|_| {})).unwrap());
    let refused = |extra: &dyn Fn(&mut crate::testing::Asm)| translate(&program(extra)).unwrap_err();
    assert_eq!(
        refused(&|a| interp(a, Op::VInterpP1llF16, 6, 0x40, 0, None, 1)),
        Refusal::Form(Op::VInterpP1llF16, "modifiers on a 16-bit interpolation")
    );
    assert_eq!(refused(&|a| interp(a, Op::VInterpP1lvF16, 6, 0x40, 0, Some(2), 0)), Refusal::Op(Op::VInterpP1lvF16));
    let mut split = program(&|_| {});
    if let StageIo::Ps { inputs, .. } = &mut split.io {
        inputs[0].row2 = 2;
    }
    assert_eq!(translate(&split).unwrap_err(), Refusal::Form(Op::VInterpP1F32, "a 16-bit attribute whose halves are in two registers"));
}

/// A wave32 compute program whose root layout has a table at `s4` (root slot 1) and a resource heap at `s6` (root slot
/// 2), the console's T#s loaded from them.
fn with_images(code: Vec<u32>) -> NativeProgram {
    use crate::container::native::{RootParam, RootType};
    let param = |root, user_data, slot| RootParam { root, table_offset_dwords: 0, sgprs: 1, base_register: 0, user_data, slot };
    let mut p = cs(code, 8);
    p.layout = vec![param(RootType::Table, 4, 1), param(RootType::ResourceHeap, 6, 2)];
    p
}

/// `s[8:15]` from the table, 32 bytes in, `s[16:23]` from the heap at the slot `s0` names, and `s[24:31]` from the
/// table, 64 bytes in.
fn image_descriptors(a: &mut crate::testing::Asm) {
    a.sop1("s_mov_b32", Operand::Sgpr(5), Operand::Int(0));
    a.sop1("s_mov_b32", Operand::Sgpr(7), Operand::Int(0));
    a.smem("s_load_dwordx8", 8, 4, 32, None);
    a.smem("s_load_dwordx8", 16, 6, 0, Some(Operand::Sgpr(0)));
    a.smem("s_load_dwordx8", 24, 4, 64, None);
}

#[test]
fn images_through_a_table_and_a_heap_translate_to_valid_dxil() {
    for wave in [Wave::W32, Wave::W64] {
        let mut a = crate::testing::Asm::new();
        if wave == Wave::W64 {
            a.v("v_readfirstlane_b32", 100, &[Operand::Vgpr(0)]);
        }
        image_descriptors(&mut a);
        let mut b = a.clone();
        let mut c = a.clone();
        let mut d = a.clone();
        a.image("image_load", 4, 0, 8, 0, 0xF, 1);
        a.image("image_load_mip", 9, 0, 8, 0, 0x2, 1);
        a.image("image_load", 10, 0, 16, 0, 0x5, 4);
        a.image("image_load", 10, 0, 16, 0, 0x8, 2);
        b.image("image_load", 4, 0, 8, 0, 0xF, 5);
        b.image("image_store", 4, 0, 24, 0, 0xF, 5);
        b.image("image_store", 4, 0, 24, 0, 0xF, 2);
        b.image("image_store", 4, 0, 24, 0, 0xF, 0);
        c.image("image_store", 4, 0, 8, 0, 0xF, 1);
        c.image("image_load", 4, 0, 8, 0, 0xF, 1);
        c.image("image_load", 8, 0, 24, 0, 0x3, 5);
        d.image("image_store", 4, 0, 8, 0, 0xF, 1);
        d.image("image_load", 4, 0, 16, 0, 0xF, 1);
        d.image("image_load", 8, 0, 24, 0, 0x3, 1);
        let cases = [
            ("loads", a, &[1, 2][..], false),
            ("stores", b, &[1][..], false),
            ("loads-of-stored", c, &[1][..], true),
            ("loads-beside-stores", d, &[1, 2][..], true),
        ];
        for (name, a, slots, uav_loads) in cases {
            let mut p = with_images(a.finish());
            p.wave = wave;
            let t = translate(&p).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(t.heap_slots, slots);
            assert_eq!(t.uav_loads, uav_loads, "{name}");
            check(&format!("images-{name}-{wave:?}"), &t);
        }
    }
}

/// Samples of each dimension with a static S# (constant in the code), one from a sampler table (root slot 0, at `s0`)
/// and one from a sampler heap (root slot 3, at `s2`).
#[test]
fn samples_translate_to_valid_dxil() {
    use crate::container::native::{RootParam, RootType};
    let param = |root, user_data, slot| RootParam { root, table_offset_dwords: 0, sgprs: 1, base_register: 0, user_data, slot };
    for wave in [Wave::W32, Wave::W64] {
        let mut a = crate::testing::Asm::new();
        image_descriptors(&mut a);
        for (k, x) in [0x0009_0000u32, 0x0000_0000, 0x0000_0000, 0x0000_0000].into_iter().enumerate() {
            a.sop1("s_mov_b32", Operand::Sgpr(40 + k as u8), Operand::Literal(x));
        }
        a.sopk("s_movk_i32", Operand::Sgpr(41), 0x7FFF);
        a.sop1("s_mov_b32", Operand::Sgpr(1), Operand::Int(0));
        a.sop1("s_mov_b32", Operand::Sgpr(3), Operand::Int(0));
        a.smem("s_load_dwordx4", 44, 0, 16, None);
        a.smem("s_load_dwordx4", 48, 2, 0, Some(Operand::Sgpr(10)));
        a.image("image_sample_lz", 4, 0, 8, 40, 0xF, 1);
        a.image("image_sample_l", 8, 0, 24, 40, 0x3, 5);
        a.image("image_sample_lz", 12, 0, 8, 44, 0x1, 0);
        a.image("image_sample_lz", 13, 0, 16, 48, 0x7, 2);
        a.image("image_sample_l", 16, 0, 8, 44, 0x1, 4);
        let mut p = cs(a.finish(), 8);
        p.wave = wave;
        p.layout = vec![
            param(RootType::Table, 0, 0),
            param(RootType::SamplerHeap, 2, 3),
            param(RootType::Table, 4, 1),
            param(RootType::ResourceHeap, 6, 2),
        ];
        let t = translate(&p).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(t.heap_slots, [0, 1, 2, 3]);
        assert_eq!((t.samplers.len(), t.samples), (1, 5));
        assert!(!t.uav_loads);
        check(&format!("samples-{wave:?}"), &t);
    }
}

/// A static S# whose last two words the code puts in VCC, as a compiler short of SGPRs does, and one carried round a
/// loop by copies: each folds to its words.
#[test]
fn static_samplers_in_vcc_and_copied_round_a_loop_translate_to_valid_dxil() {
    use crate::container::native::{RootParam, RootType};
    let param = |root, user_data, slot| RootParam { root, table_offset_dwords: 0, sgprs: 1, base_register: 0, user_data, slot };
    for wave in [Wave::W32, Wave::W64] {
        let mut a = crate::testing::Asm::new();
        image_descriptors(&mut a);
        a.sopk("s_movk_i32", Operand::Sgpr(104), 0x92);
        a.sop2("s_bfm_b32", Operand::Sgpr(105), Operand::Int(4), Operand::Int(4));
        a.sop1("s_mov_b64", Operand::VccLo, Operand::Literal(0x9_0000));
        a.sop1("s_mov_b64", Operand::Sgpr(76), Operand::Sgpr(104));
        a.sop1("s_mov_b64", Operand::Sgpr(78), Operand::Int(0));
        let top = a.label();
        a.place(top);
        a.sop1("s_mov_b64", Operand::Sgpr(88), Operand::Sgpr(76));
        a.sop1("s_mov_b64", Operand::Sgpr(90), Operand::Sgpr(78));
        a.image("image_sample_lz", 4, 0, 8, 88, 0xF, 1);
        a.sop1("s_mov_b64", Operand::Sgpr(76), Operand::Sgpr(88));
        a.sop1("s_mov_b64", Operand::Sgpr(78), Operand::Sgpr(90));
        a.branch("s_cbranch_scc0", top);
        a.image("image_sample_lz", 8, 0, 8, 104, 0xF, 1);
        let mut p = cs(a.finish(), 8);
        p.wave = wave;
        p.layout = vec![param(RootType::Table, 4, 1), param(RootType::ResourceHeap, 6, 2)];
        let t = translate(&p).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(t.samplers, [[0x92, 0xF0, 0, 0], [0x92, 0xF0, 0x9_0000, 0]], "{wave:?}");
        check(&format!("samplers-vcc-loop-{wave:?}"), &t);
    }
}

/// Static S#s the code builds with 64-bit scalar operations, as a compiler may: `s_bfm_b64`, the 64-bit shifts and
/// bitwise operations and `s_not_b64`, each register one half of a 64-bit result. Each folds to its words, a definition
/// several operands reach once (sixteen `s_or_b64`s of a pair with itself), but a value made through more definitions
/// than the fold looks through (300 `s_add_u32`s) is refused.
#[test]
fn static_samplers_built_with_64_bit_operations_translate_to_valid_dxil() {
    use crate::container::native::{RootParam, RootType};
    let param = |root, user_data, slot| RootParam { root, table_offset_dwords: 0, sgprs: 1, base_register: 0, user_data, slot };
    let pair = |r: u8| Operand::Sgpr(r);
    for wave in [Wave::W32, Wave::W64] {
        let mut a = crate::testing::Asm::new();
        image_descriptors(&mut a);
        a.sop2("s_bfm_b64", pair(40), Operand::Int(4), Operand::Int(36));
        a.sop2("s_lshr_b64", pair(42), pair(40), Operand::Int(36));
        a.sop1("s_not_b64", pair(44), pair(42));
        a.sop2("s_and_b64", pair(42), pair(44), Operand::Literal(0x9_0000));
        a.sop2("s_xor_b64", pair(46), pair(40), pair(40));
        a.sop2("s_orn2_b64", pair(46), pair(46), pair(44));
        a.sop2("s_andn2_b64", pair(46), pair(46), Operand::Int(3));
        a.sop2("s_lshl_b64", pair(46), pair(46), Operand::Int(30));
        a.sop2("s_or_b64", pair(48), pair(46), pair(40));
        a.sop1("s_mov_b64", pair(50), pair(42));
        a.image("image_sample_lz", 4, 0, 8, 40, 0xF, 1);
        a.image("image_sample_lz", 8, 0, 8, 48, 0xF, 1);
        let mut p = cs(a.finish(), 8);
        p.wave = wave;
        p.layout = vec![param(RootType::Table, 4, 1), param(RootType::ResourceHeap, 6, 2)];
        let t = translate(&p).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(t.samplers, [[0, 0xF0, 0x9_0000, 0], [0, 0xF3, 0x9_0000, 0]], "{wave:?}");
        check(&format!("samplers-64-bit-{wave:?}"), &t);
    }
    let program = |body: &dyn Fn(&mut crate::testing::Asm)| {
        let mut a = crate::testing::Asm::new();
        image_descriptors(&mut a);
        a.sop1("s_mov_b64", pair(40), Operand::Literal(0x9_0000));
        a.sop1("s_mov_b64", pair(42), Operand::Int(0));
        body(&mut a);
        a.image("image_sample_lz", 4, 0, 8, 40, 0xF, 1);
        let mut p = cs(a.finish(), 8);
        p.layout = vec![param(RootType::Table, 4, 1), param(RootType::ResourceHeap, 6, 2)];
        translate(&p).map(|t| t.samplers)
    };
    let shared = program(&|a| {
        for _ in 0..16 {
            a.sop2("s_or_b64", pair(40), pair(40), pair(40));
        }
    });
    assert_eq!(shared.map_err(|e| e.to_string()), Ok(vec![[0x9_0000, 0, 0, 0]]));
    let long = program(&|a| {
        for _ in 0..300 {
            a.sop2("s_add_u32", pair(40), pair(40), Operand::Int(0));
        }
    });
    let e = long.expect_err("a value made through more definitions than the fold looks through");
    assert!(e.to_string().ends_with("written by s_add_u32"), "{e}");
}

/// Descriptors read through a table whose address the program takes from root constants (root slot 0, `s0`-`s2`): an S#
/// through constant 2 with a high half the code sets and an SGPR offset, an S# through constants 0 and 1 (a 64-bit
/// address), a T# through constant 2, and S#s through both. Each lists its table for the binder: one table of a parameter
/// at the root slot's own entry, as an S# through each of two parameters (root slot 3, `s40`-`s41`) has, and several at
/// their constants' entries. Two parameters that each hold several, at the same constant, are refused by name.
#[test]
fn descriptors_through_table_addresses_in_root_constants_translate_to_valid_dxil() {
    use crate::binding::{ConstantTable, MAX_TABLES};
    use crate::container::native::{RootParam, RootType};
    let param = |root, user_data, sgprs, slot| RootParam { root, table_offset_dwords: 0, sgprs, base_register: 0, user_data, slot };
    let high_set = |a: &mut crate::testing::Asm, sdata: u8, name: &str| {
        a.sop1("s_mov_b32", Operand::Sgpr(20), Operand::Sgpr(2));
        a.sop1("s_mov_b32", Operand::Sgpr(21), Operand::Int(0));
        a.smem(name, sdata, 20, 0, Some(Operand::Sgpr(10)));
    };
    let wide = |a: &mut crate::testing::Asm| a.smem("s_load_dwordx4", 44, 0, 16, None);
    let table = |slot, dword, high, entry| ConstantTable { slot, dword, high, entry };
    let (at2, at0) = (table(0, 2, Some(0), 0), table(0, 0, None, 0));
    let entry = |t: ConstantTable| ConstantTable { entry: MAX_TABLES as u32 + u32::from(t.dword), ..t };
    type Body<'a> = &'a dyn Fn(&mut crate::testing::Asm);
    type Expected<'a> = std::result::Result<Vec<ConstantTable>, &'a str>;
    let programs: [(&str, Body, Expected); 6] = [
        (
            "sampler-high-set",
            &|a| {
                high_set(a, 48, "s_load_dwordx4");
                a.image("image_sample_lz", 4, 0, 8, 48, 0xF, 1);
            },
            Ok(vec![at2]),
        ),
        (
            "sampler-wide",
            &|a| {
                wide(a);
                a.image("image_sample_l", 4, 0, 24, 44, 0x3, 1);
            },
            Ok(vec![at0]),
        ),
        (
            "image",
            &|a| {
                high_set(a, 32, "s_load_dwordx8");
                a.image("image_load", 4, 0, 32, 0, 0xF, 1);
            },
            Ok(vec![at2]),
        ),
        (
            "two",
            &|a| {
                high_set(a, 48, "s_load_dwordx4");
                wide(a);
                a.image("image_sample_lz", 4, 0, 8, 48, 0xF, 1);
                a.image("image_sample_lz", 8, 0, 8, 44, 0xF, 1);
            },
            Ok(vec![entry(at0), entry(at2)]),
        ),
        (
            "two-parameters",
            &|a| {
                wide(a);
                a.smem("s_load_dwordx4", 48, 40, 0, None);
                a.image("image_sample_lz", 4, 0, 8, 44, 0xF, 1);
                a.image("image_sample_lz", 8, 0, 8, 48, 0xF, 1);
            },
            Ok(vec![at0, table(3, 0, None, 3)]),
        ),
        (
            "same-constant",
            &|a| {
                high_set(a, 48, "s_load_dwordx4");
                wide(a);
                a.smem("s_load_dwordx4", 52, 40, 0, None);
                a.sop1("s_mov_b32", Operand::Sgpr(22), Operand::Sgpr(41));
                a.sop1("s_mov_b32", Operand::Sgpr(23), Operand::Int(0));
                a.smem("s_load_dwordx4", 56, 22, 0, None);
                for (vdata, ssamp) in [(4, 48), (8, 44), (12, 52), (16, 56)] {
                    a.image("image_sample_lz", vdata, 0, 8, ssamp, 0xF, 1);
                }
            },
            Err("image_sample_lz with descriptors read through table addresses at the same constant of two root constants parameters"),
        ),
    ];
    for wave in [Wave::W32, Wave::W64] {
        for (name, body, expected) in &programs {
            let mut a = crate::testing::Asm::new();
            image_descriptors(&mut a);
            body(&mut a);
            let mut p = cs(a.finish(), 8);
            p.wave = wave;
            p.layout = vec![
                param(RootType::Constants, 0, 3, 0),
                param(RootType::Table, 4, 1, 1),
                param(RootType::ResourceHeap, 6, 1, 2),
                param(RootType::Constants, 40, 2, 3),
            ];
            match (translate(&p), expected) {
                (Ok(t), Ok(tables)) => {
                    assert_eq!(&t.constant_tables, tables, "{name}");
                    for table in tables {
                        assert!(t.heap_slots.contains(&table.entry), "{name}: {:?}", t.heap_slots);
                    }
                    check(&format!("constant-tables-{name}-{wave:?}"), &t);
                }
                (Err(e), Err(why)) => assert_eq!(e.to_string(), *why),
                (r, _) => panic!("{name}: {:?}", r.map(|t| t.constant_tables)),
            }
        }
    }
}

/// Samples beside a store whose T#s the translation tells apart from the store's only as it runs, one with an S# from a
/// sampler table and one from a sampler heap: through the write view each filters in the shader as its S# says then.
#[test]
fn samples_beside_a_store_with_an_s_sharp_from_a_table_or_heap_translate_to_valid_dxil() {
    use crate::container::native::{RootParam, RootType};
    let param = |root, user_data, slot| RootParam { root, table_offset_dwords: 0, sgprs: 1, base_register: 0, user_data, slot };
    for wave in [Wave::W32, Wave::W64] {
        let mut a = crate::testing::Asm::new();
        image_descriptors(&mut a);
        a.sop1("s_mov_b32", Operand::Sgpr(1), Operand::Int(0));
        a.sop1("s_mov_b32", Operand::Sgpr(3), Operand::Int(0));
        a.smem("s_load_dwordx4", 44, 0, 16, None);
        a.smem("s_load_dwordx4", 48, 2, 0, Some(Operand::Sgpr(10)));
        a.image("image_store", 4, 0, 24, 0, 0x1, 1);
        a.image("image_sample_lz", 4, 0, 16, 44, 0xF, 1);
        a.image("image_sample_l", 8, 0, 16, 48, 0xF, 1);
        let mut p = cs(a.finish(), 8);
        p.wave = wave;
        p.layout = vec![
            param(RootType::Table, 0, 0),
            param(RootType::SamplerHeap, 2, 3),
            param(RootType::Table, 4, 1),
            param(RootType::ResourceHeap, 6, 2),
        ];
        let t = translate(&p).unwrap_or_else(|e| panic!("{e}"));
        assert!(t.samplers.is_empty());
        check(&format!("samples-beside-a-store-{wave:?}"), &t);
    }
}

/// A sample and a load beside a store, their T#s at fixed places of the heap and the store's in a table, make image pairs;
/// a bind that finds them apart reads the image's own view, with no copy that filters the write view in the shader: what
/// it builds is the size of the same reads beside a store at another place of their own slot, which the translation
/// tells apart itself.
#[test]
fn reads_beside_a_store_through_another_slot_read_their_own_view_when_apart() {
    use crate::container::native::{RootParam, RootType};
    use crate::translate::{ImagePair, image_pairs, translate_on_host};
    let param = |root, user_data, slot| RootParam { root, table_offset_dwords: 0, sgprs: 1, base_register: 0, user_data, slot };
    for wave in [Wave::W32, Wave::W64] {
        let program = |store_base: u8, store_offset: i32| {
            let mut a = crate::testing::Asm::new();
            image_descriptors(&mut a);
            a.sop1("s_mov_b32", Operand::Sgpr(1), Operand::Int(0));
            a.smem("s_load_dwordx8", 32, 6, 0x40, None);
            a.smem("s_load_dwordx8", 24, store_base, store_offset, None);
            a.smem("s_load_dwordx4", 44, 0, 16, None);
            a.image("image_store", 4, 0, 24, 0, 0x1, 1);
            a.image("image_sample_lz", 4, 0, 32, 44, 0xF, 1);
            a.image("image_load", 8, 0, 32, 0, 0x1, 1);
            let mut p = cs(a.finish(), 8);
            p.wave = wave;
            p.layout = vec![param(RootType::Table, 0, 0), param(RootType::Table, 4, 1), param(RootType::ResourceHeap, 6, 2)];
            p
        };
        let (p, own_slot) = (program(4, 64), program(6, 0x80));
        assert_eq!(image_pairs(&p), [ImagePair { read: (2, 0x40), store: (1, 64) }]);
        assert!(image_pairs(&own_slot).is_empty());
        let built = |p: &NativeProgram, apart| {
            let known = Known { images_apart: apart, ..Known::default() };
            translate_on_host(p, None, &[], &mut |_| Some(0), &known).unwrap_or_else(|e| panic!("{e}"))
        };
        let (checked, apart, told) = (built(&p, false), built(&p, true), built(&own_slot, false));
        let (a, t) = (apart.container.len(), told.container.len());
        assert!(a.abs_diff(t) * 100 <= t, "{a} against {t} told apart by the translation");
        assert!(checked.container.len() > a + a / 8, "{} against {a}", checked.container.len());
        check(&format!("reads-beside-a-store-apart-{wave:?}"), &apart);
    }
}

/// Descriptors loaded on two paths, from different places and root parameters, followed as the program runs: a sample's
/// T# from two places of the table that no store reaches and its S# from the sampler table or the sampler heap, spilled
/// to VGPR lanes and back, a store's T# from two other places of the table, and loads beside it, from the table and from
/// the table or the resource heap, told apart from the store's by console slot.
#[test]
fn descriptors_chosen_as_the_program_runs_translate_to_valid_dxil() {
    use crate::container::native::{RootParam, RootType};
    let param = |root, user_data, slot| RootParam { root, table_offset_dwords: 0, sgprs: 1, base_register: 0, user_data, slot };
    for wave in [Wave::W32, Wave::W64] {
        let mut a = crate::testing::Asm::new();
        image_descriptors(&mut a);
        a.sop1("s_mov_b32", Operand::Sgpr(1), Operand::Int(0));
        a.sop1("s_mov_b32", Operand::Sgpr(3), Operand::Int(0));
        let (other, join) = (a.label(), a.label());
        a.sopc("s_cmp_eq_u32", Operand::Sgpr(11), Operand::Int(0));
        a.branch("s_cbranch_scc1", other);
        a.smem("s_load_dwordx8", 24, 4, 0x40, None);
        a.smem("s_load_dwordx4", 44, 0, 16, None);
        a.smem("s_load_dwordx8", 32, 4, 0x80, None);
        a.smem("s_load_dwordx8", 64, 4, 0x40, None);
        a.branch("s_branch", join);
        a.place(other);
        a.smem("s_load_dwordx8", 24, 4, 0x60, None);
        a.smem("s_load_dwordx4", 44, 2, 0, Some(Operand::Sgpr(10)));
        a.smem("s_load_dwordx8", 32, 4, 0xA0, None);
        a.smem("s_load_dwordx8", 64, 6, 0, Some(Operand::Sgpr(12)));
        a.place(join);
        for k in 0..4u8 {
            a.v("v_writelane_b32", 60, &[Operand::Sgpr(44 + k), Operand::Int(k as i8 + 20)]);
        }
        a.sop1("s_mov_b64", Operand::Sgpr(44), Operand::Int(0));
        for k in 0..4u8 {
            a.v("v_readlane_b32", 52 + k, &[Operand::Vgpr(60), Operand::Int(k as i8 + 20)]);
        }
        a.image("image_sample_lz", 4, 0, 24, 52, 0xF, 1);
        a.image("image_store", 4, 0, 32, 0, 0xF, 1);
        a.image("image_load", 8, 0, 8, 0, 0xF, 1);
        a.image("image_sample_l", 12, 0, 24, 52, 0x1, 1);
        a.image("image_load", 13, 0, 64, 0, 0x3, 1);
        let mut p = cs(a.finish(), 8);
        p.wave = wave;
        p.layout = vec![
            param(RootType::Table, 0, 0),
            param(RootType::SamplerHeap, 2, 3),
            param(RootType::Table, 4, 1),
            param(RootType::ResourceHeap, 6, 2),
        ];
        let t = translate(&p).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(t.heap_slots, [0, 1, 2, 3]);
        assert_eq!((t.samplers.len(), t.samples), (0, 2));
        assert!(t.uav_loads);
        check(&format!("descriptors-chosen-as-it-runs-{wave:?}"), &t);
    }
}

/// Gathers of one channel at level 0, plain and compared, of a 2D image and a 2D array, with D16 results and A16
/// addresses, with a static S# and one from a sampler heap; a compared gather whose S# compares with NEVER gives 0.
#[test]
fn gathers_translate_to_valid_dxil() {
    use crate::container::native::{RootParam, RootType};
    let param = |root, user_data, slot| RootParam { root, table_offset_dwords: 0, sgprs: 1, base_register: 0, user_data, slot };
    for wave in [Wave::W32, Wave::W64] {
        let mut a = crate::testing::Asm::new();
        image_descriptors(&mut a);
        for (k, x) in [2 | 2 << 3 | 1 << 12, 0xFFF << 12, 0, 0].into_iter().enumerate() {
            a.sop1("s_mov_b32", Operand::Sgpr(40 + k as u8), Operand::Literal(x));
        }
        a.sop1("s_mov_b32", Operand::Sgpr(3), Operand::Int(0));
        a.smem("s_load_dwordx4", 48, 2, 0, Some(Operand::Sgpr(10)));
        a.image("image_gather4_lz", 4, 0, 8, 40, 0x1, 1);
        a.image("image_gather4_lz", 8, 0, 24, 48, 0x8, 5);
        a.image("image_gather4_c_lz", 12, 0, 8, 40, 0x1, 1);
        a.image("image_gather4_c_lz", 16, 0, 16, 48, 0x2, 5);
        for (k, x) in [2 | 2 << 3, 0xFFF << 12, 0, 0].into_iter().enumerate() {
            a.sop1("s_mov_b32", Operand::Sgpr(52 + k as u8), Operand::Literal(x));
        }
        a.image("image_gather4_c_lz", 24, 0, 8, 52, 0x1, 1);
        let mut b = a.clone();
        let m = crate::isa::Mimg {
            dmask: 0x4,
            dim: 1,
            unorm: false,
            glc: false,
            dlc: false,
            slc: false,
            r128: false,
            tfe: false,
            lwe: false,
            a16: true,
            d16: true,
            vaddr: vec![0],
            nsa: false,
            vdata: 20,
            srsrc: 8,
            ssamp: 40,
        };
        b.inst(crate::isa::Op::ImageGather4Lz, crate::isa::Fields::Mimg(m));
        for (name, a) in [("gathers", a), ("gathers-d16-a16", b)] {
            let mut p = cs(a.finish(), 8);
            p.wave = wave;
            p.layout = vec![
                param(RootType::Table, 0, 0),
                param(RootType::SamplerHeap, 2, 3),
                param(RootType::Table, 4, 1),
                param(RootType::ResourceHeap, 6, 2),
            ];
            let t = translate(&p).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!((t.samplers.len(), t.samples), (2, 0), "{name}");
            assert!(!t.uav_loads, "{name}");
            check(&format!("{name}-{wave:?}"), &t);
        }
    }
}

/// Samples whose T# a store may reach through another descriptor, filtered through the write view where it does: each
/// address mode, point, bilinear and the two apart (magnifying and minifying), a constant border colour, of each dimension.
#[test]
fn samples_beside_stores_filter_the_write_view_in_valid_dxil() {
    for dim in [0, 1, 2, 4, 5] {
        for (filtering, filter) in [("point", 0), ("bilinear", 1 << 20 | 1 << 22), ("point-bilinear", 1 << 22)] {
            let mut a = crate::testing::Asm::new();
            image_descriptors(&mut a);
            for mode in 0..8u32 {
                let words = [mode | mode << 3 | mode << 6, 0xFFF << 12, filter, (mode % 3) << 30];
                for (k, &x) in words.iter().enumerate() {
                    a.sop1("s_mov_b32", Operand::Sgpr(48 + 4 * mode as u8 + k as u8), Operand::Literal(x));
                }
            }
            a.image("image_store", 4, 0, 8, 0, 0x1, dim);
            for mode in 0..8u8 {
                a.image("image_sample_lz", 8 + 4 * mode, 0, 16, 48 + 4 * mode, 0xF, dim);
            }
            let name = format!("samples-beside-stores-{dim}-{filtering}");
            let t = translate(&with_images(a.finish())).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!((t.samplers.len(), t.samples), (8, 8), "{name}");
            assert!(t.uav_loads, "{name}");
            check(&name, &t);
        }
    }
}

/// Cube samples whose T# a store may reach through another descriptor (the store through the cube's T# as a 2D array,
/// as the write view is), filtered through the write view where it does: point, bilinear and the two apart, with the
/// S#'s cube wrap (and its address modes, which the wrap ignores) and without it (each mode), at level 0, at a level
/// and from the quad's derivatives (plain and biased, their level from the cube-array read view at the direction), and
/// compared (percentage-closer, under the S#'s comparison) at level 0, at a level and from the quad's derivatives, in a
/// compute program and in a pixel program.
#[test]
fn cube_samples_beside_stores_filter_the_write_view_in_valid_dxil() {
    use crate::container::native::{RootParam, RootType};
    let param = |root, user_data, slot| RootParam { root, table_offset_dwords: 0, sgprs: 1, base_register: 0, user_data, slot };
    for (filtering, filter) in [("point", 0), ("bilinear", 1 << 20 | 1 << 22), ("point-bilinear", 1 << 22)] {
        let mut a = crate::testing::Asm::new();
        image_descriptors(&mut a);
        for mode in 0..8u32 {
            let words = [mode | mode << 3 | mode << 6 | mode << 12 | (mode & 1) << 28, 0xFFF << 12, filter, (mode % 3) << 30];
            for (k, &x) in words.iter().enumerate() {
                a.sop1("s_mov_b32", Operand::Sgpr(48 + 4 * mode as u8 + k as u8), Operand::Literal(x));
            }
        }
        a.image("image_store", 4, 0, 8, 0, 0x1, 5);
        for mode in 0..8u8 {
            let name = [
                "image_sample_lz",
                "image_sample_l",
                "image_sample",
                "image_sample_b",
                "image_sample_c_lz",
                "image_sample_c_l",
                "image_sample_c",
                "image_sample_lz",
            ][usize::from(mode)];
            a.image(name, 8 + 4 * mode, 0, 16, 48 + 4 * mode, 0xF, 3);
        }
        let code = a.finish();
        let name = format!("cube-samples-beside-stores-{filtering}");
        let t = translate(&with_images(code.clone())).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!((t.samplers.len(), t.samples), (8, 8), "{name}");
        assert!(t.uav_loads, "{name}");
        check(&name, &t);
        for wave in [Wave::W32, Wave::W64] {
            let mut p = ps(code.clone(), wave, 1);
            p.layout = vec![param(RootType::Table, 4, 1), param(RootType::ResourceHeap, 6, 2)];
            let name = format!("cube-samples-beside-stores-{filtering}-pixel-{wave:?}");
            let t = translate(&p).unwrap_or_else(|e| panic!("{name}: {e}"));
            check(&name, &t);
        }
    }
}

/// Compared samples at level 0, at a level and from the quad's derivatives beside a store, of each image kind D3D
/// compares, through a T# the translation tells apart from the store's only as it runs, under every comparison and
/// address mode, point and bilinear, in a compute program and (all from the quad's derivatives) a pixel program: where
/// it names the stored image, each of the write view's texels is compared and then filtered in the shader.
#[test]
fn compared_samples_beside_stores_filter_the_write_view_in_valid_dxil() {
    use crate::container::native::{RootParam, RootType};
    let param = |root, user_data, slot| RootParam { root, table_offset_dwords: 0, sgprs: 1, base_register: 0, user_data, slot };
    for dim in [0, 1, 4, 5] {
        for (filtering, filter) in [("point", 0), ("bilinear", 1 << 20 | 1 << 22)] {
            let code = |names: &[&str]| {
                let mut a = crate::testing::Asm::new();
                image_descriptors(&mut a);
                for k in 0..8u32 {
                    let words = [k | k << 3 | k << 6 | k << 12, 0xFFF << 12, filter, (k % 3) << 30];
                    for (n, &x) in words.iter().enumerate() {
                        a.sop1("s_mov_b32", Operand::Sgpr(48 + 4 * k as u8 + n as u8), Operand::Literal(x));
                    }
                }
                a.image("image_store", 4, 0, 8, 0, 0x1, dim);
                for k in 0..8u8 {
                    a.image(names[usize::from(k) % names.len()], 8 + k, 0, 16, 48 + 4 * k, 0x1, dim);
                }
                a.finish()
            };
            let name = format!("compared-samples-beside-stores-{dim}-{filtering}");
            let t = translate(&with_images(code(&["image_sample_c_lz", "image_sample_c_l", "image_sample_c"])))
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!((t.samplers.len(), t.samples), (8, 8), "{name}");
            assert!(t.uav_loads, "{name}");
            check(&name, &t);
            let mut p = ps(code(&["image_sample_c"]), Wave::W32, 1);
            p.layout = vec![param(RootType::Table, 4, 1), param(RootType::ResourceHeap, 6, 2)];
            let name = format!("compared-implicit-samples-beside-stores-ps-{dim}-{filtering}");
            let t = translate(&p).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!((t.samplers.len(), t.samples), (8, 8), "{name}");
            check(&name, &t);
        }
    }
}

/// Samples with implicit derivatives (plain and biased, of 1D, 2D and 2D array images) beside a store in a pixel
/// program and in a compute program (its quads shader model 6.6's), through T#s the translation tells apart from the
/// store's only as it runs: the level they pick from the read view decides between filtering the write view at level 0
/// and sampling the read view.
#[test]
fn implicit_samples_beside_stores_pick_their_view_by_level_in_valid_dxil() {
    use crate::container::native::{RootParam, RootType};
    let param = |root, user_data, slot| RootParam { root, table_offset_dwords: 0, sgprs: 1, base_register: 0, user_data, slot };
    for wave in [Wave::W32, Wave::W64] {
        let mut a = crate::testing::Asm::new();
        image_descriptors(&mut a);
        for (k, x) in [2 | 2 << 3, 0xFFF << 12, 1 << 20 | 1 << 22, 0].into_iter().enumerate() {
            a.sop1("s_mov_b32", Operand::Sgpr(48 + k as u8), Operand::Literal(x));
        }
        a.image("image_store", 4, 0, 8, 0, 0x1, 1);
        for (k, dim) in [0u8, 1, 5].into_iter().enumerate() {
            a.image("image_sample", 8 + 8 * k as u8, 0, 16, 48, 0xF, dim);
            a.image("image_sample_b", 12 + 8 * k as u8, 0, 16, 48, 0xF, dim);
        }
        let mut p = ps(a.finish(), wave, 1);
        p.layout = vec![param(RootType::Table, 4, 1), param(RootType::ResourceHeap, 6, 2)];
        let t = translate(&p).unwrap_or_else(|e| panic!("{wave:?}: {e}"));
        assert_eq!((t.samplers.len(), t.samples), (1, 6), "{wave:?}");
        assert!(t.uav_loads, "{wave:?}");
        check(&format!("implicit-samples-beside-stores-{wave:?}"), &t);
        let mut c = with_images(p.code.clone());
        c.wave = wave;
        let t = translate(&c).unwrap_or_else(|e| panic!("compute {wave:?}: {e}"));
        check(&format!("implicit-samples-beside-stores-compute-{wave:?}"), &t);
    }
}

/// Cube samples of every level form (from the quad's derivatives, with a bias, given derivatives, level 0, a level) and
/// compared ones, a compared sample from the quad's derivatives of a 2D array, and offset gathers, in a pixel program;
/// and a compared sample at a level in a compute program, which takes shader model 6.7.
#[test]
fn cube_compared_and_offset_samples_translate_to_valid_dxil() {
    for wave in [Wave::W32, Wave::W64] {
        let mut a = crate::testing::Asm::new();
        image_descriptors(&mut a);
        for (k, x) in [2 | 2 << 3 | 1 << 12, 0xFFF << 12, 1 << 20 | 1 << 22, 0].into_iter().enumerate() {
            a.sop1("s_mov_b32", Operand::Sgpr(40 + k as u8), Operand::Literal(x));
        }
        a.image("image_sample", 4, 0, 8, 40, 0xF, 3);
        a.image("image_sample_b", 4, 0, 8, 40, 0xF, 3);
        a.image("image_sample_d", 4, 0, 8, 40, 0x3, 3);
        a.image("image_sample_lz", 4, 0, 8, 40, 0x1, 3);
        a.image("image_sample_l", 5, 0, 16, 40, 0x1, 3);
        a.image("image_sample_c", 6, 0, 8, 40, 0x1, 3);
        a.image("image_sample_c_lz", 7, 0, 16, 40, 0x1, 3);
        a.image("image_sample_c_l", 8, 0, 24, 40, 0x1, 3);
        a.image("image_sample_c", 9, 0, 24, 40, 0x1, 5);
        a.image("image_gather4_lz_o", 10, 0, 8, 40, 0x2, 1);
        a.v("v_mov_b32", 5, &[Operand::Int(0)]);
        a.image("image_gather4_c_l_o", 14, 0, 24, 40, 0x1, 5);
        let e = crate::isa::Exp { enable: 0xF, target: 0, compr: false, done: true, valid_mask: true, src: [4, 6, 8, 10] };
        a.inst(Op::Exp, Fields::Exp(e));
        let mut p = with_images(a.finish());
        let q = ps(Vec::new(), wave, 1 << 1);
        (p.stage, p.wave, p.io) = (q.stage, wave, q.io);
        let t = translate(&p).unwrap_or_else(|e| panic!("{e}"));
        check(&format!("cubes-compares-offsets-{wave:?}"), &t);
    }
    let mut a = crate::testing::Asm::new();
    image_descriptors(&mut a);
    for (k, x) in [1 << 12, 0xFFF << 12, 0, 0].into_iter().enumerate() {
        a.sop1("s_mov_b32", Operand::Sgpr(40 + k as u8), Operand::Literal(x));
    }
    a.image("image_sample_c_l", 4, 0, 8, 40, 0x1, 1);
    let t = translate(&with_images(a.finish())).unwrap_or_else(|e| panic!("{e}"));
    check("compared-at-a-level", &t);
}

/// `image_get_lod` of 1D, 2D, 3D, cube, 1D array and 2D array images, both channels and each alone, in pixel programs
/// and compute programs, and beside a store of the same image: worked out in the shader from quad reads, valid DXIL.
#[test]
fn level_of_detail_queries_translate_to_valid_dxil() {
    for wave in [Wave::W32, Wave::W64] {
        let mut a = crate::testing::Asm::new();
        image_descriptors(&mut a);
        for (k, x) in [2 | 2 << 3 | 1 << 12, 0xFFF << 12, 1 << 20 | 1 << 22, 0].into_iter().enumerate() {
            a.sop1("s_mov_b32", Operand::Sgpr(40 + k as u8), Operand::Literal(x));
        }
        a.image("image_store", 4, 0, 8, 0, 0x1, 1);
        for (k, dim) in [0u8, 1, 2, 3, 4, 5].into_iter().enumerate() {
            a.image("image_get_lod", 8 + 2 * k as u8, 0, 16, 40, [0x3, 0x1, 0x2][k % 3], dim);
        }
        let code = a.finish();
        let t = translate(&with_images(code.clone())).unwrap_or_else(|e| panic!("compute {wave:?}: {e}"));
        check(&format!("lod-queries-compute-{wave:?}"), &t);
        let mut p = with_images(code);
        let q = ps(Vec::new(), wave, 1);
        (p.stage, p.wave, p.io) = (q.stage, wave, q.io);
        let t = translate(&p).unwrap_or_else(|e| panic!("pixel {wave:?}: {e}"));
        check(&format!("lod-queries-pixel-{wave:?}"), &t);
    }
}

#[test]
fn images_that_arent_heap_indexed_or_taken_are_refused_by_name() {
    let refusal = |f: &dyn Fn(&mut crate::testing::Asm)| {
        let mut a = crate::testing::Asm::new();
        image_descriptors(&mut a);
        f(&mut a);
        translate(&with_images(a.finish())).map_or_else(|e| e.to_string(), |_| "translated".into())
    };
    assert_eq!(
        refusal(&|a| {
            a.image("image_store", 4, 0, 8, 0, 0xF, 1);
            a.image("image_load_mip", 4, 0, 8, 0, 0xF, 1);
        }),
        "image_load_mip with a mip load from an image the program also stores to"
    );
    assert_eq!(
        refusal(&|a| {
            a.image("image_store", 4, 0, 16, 0, 0xF, 1);
            a.image("image_load", 4, 0, 8, 0, 0xF, 1);
        }),
        "image_load with a load beside a store through a T# at an SGPR offset"
    );
    assert_eq!(
        refusal(&|a| {
            for k in 0..8 {
                a.sop1("s_mov_b32", Operand::Sgpr(40 + k), Operand::Int(0));
            }
            a.image("image_load", 4, 0, 40, 0, 0xF, 1);
        }),
        "image_load with a T# of constant zeros (a null descriptor)"
    );
    assert_eq!(
        refusal(&|a| {
            for k in 0..8 {
                a.sop1("s_mov_b32", Operand::Sgpr(40 + k), Operand::Literal(0x100 + u32::from(k)));
            }
            a.image("image_store", 4, 0, 40, 0, 0xF, 1);
        }),
        "image_store with a T# built from constants (an image at a fixed address)"
    );
    assert_eq!(
        refusal(&|a| {
            let (other, join) = (a.label(), a.label());
            a.sopc("s_cmp_eq_u32", Operand::Sgpr(11), Operand::Int(0));
            a.branch("s_cbranch_scc1", other);
            a.smem("s_load_dwordx8", 32, 6, 0, Some(Operand::Sgpr(12)));
            a.branch("s_branch", join);
            a.place(other);
            a.smem("s_load_dwordx8", 32, 6, 0, Some(Operand::Sgpr(13)));
            a.place(join);
            a.image("image_store", 4, 0, 32, 0, 0xF, 1);
            a.image("image_load", 4, 0, 8, 0, 0xF, 1);
        }),
        "image_load with a load beside a store through a T# chosen as the program runs at an SGPR offset"
    );
    assert_eq!(
        refusal(&|a| {
            let join = a.label();
            a.sopc("s_cmp_eq_u32", Operand::Sgpr(11), Operand::Int(0));
            a.branch("s_cbranch_scc1", join);
            a.smem("s_load_dwordx8", 32, 4, 0, None);
            a.place(join);
            a.image("image_store", 4, 0, 32, 0, 0xF, 1);
        }),
        "image_store with a T# not read from a table or a resource heap: several definitions, one of them user SGPRs (no parameter)"
    );
    assert_eq!(
        refusal(&|a| {
            a.image("image_store", 4, 0, 8, 0, 0xF, 1);
            a.image("image_load_mip", 4, 0, 16, 0, 0xF, 1);
        }),
        "translated"
    );
    let beside = "from an image a store may reach through another descriptor";
    let sample_beside = |name: &str, words: [u32; 4]| {
        refusal(&|a| {
            for (k, &x) in words.iter().enumerate() {
                a.sop1("s_mov_b32", Operand::Sgpr(48 + k as u8), Operand::Literal(x));
            }
            a.image("image_store", 4, 0, 8, 0, 0x1, 1);
            a.image(name, 8, 0, 16, 48, 0xF, 1);
        })
    };
    for name in ["image_sample_c_b", "image_sample_c_d", "image_sample_lz_o"] {
        assert_eq!(
            sample_beside(name, [0, 0xFFF << 12, 0, 0]),
            format!("{name} with a compared sample with a bias or derivatives or a sample with texel offsets {beside}")
        );
    }
    assert_eq!(sample_beside("image_sample_d", [0, 0xFFF << 12, 0, 0]), "translated");
    for name in ["image_sample_c_lz", "image_sample_c_l", "image_sample_c"] {
        assert_eq!(sample_beside(name, [3 << 12, 0xFFF << 12, 0, 0]), "translated", "{name}");
    }
    let cube_beside = |name: &str| {
        refusal(&|a| {
            for (k, x) in [3 << 12, 0xFFF << 12, 0, 0].into_iter().enumerate() {
                a.sop1("s_mov_b32", Operand::Sgpr(48 + k as u8), Operand::Literal(x));
            }
            a.image("image_store", 4, 0, 8, 0, 0x1, 5);
            a.image(name, 8, 0, 16, 48, 0xF, 3);
        })
    };
    for name in [
        "image_sample_lz",
        "image_sample_l",
        "image_sample",
        "image_sample_b",
        "image_sample_d",
        "image_sample_c_lz",
        "image_sample_c_l",
        "image_sample_c",
    ] {
        assert_eq!(cube_beside(name), "translated", "a cube {name} beside a store");
    }
    assert_eq!(
        cube_beside("image_sample_c_b"),
        format!("image_sample_c_b with a compared sample with a bias or derivatives or a sample with texel offsets {beside}")
    );
    assert_eq!(
        refusal(&|a| {
            for (k, x) in [0, 0xFFF << 12, 0, 0].into_iter().enumerate() {
                a.sop1("s_mov_b32", Operand::Sgpr(48 + k as u8), Operand::Literal(x));
            }
            a.image("image_store", 4, 0, 8, 0, 0x1, 5);
            a.image("image_sample_lz", 8, 0, 8, 48, 0xF, 3);
        }),
        "image_sample_lz with a sample from an image the program also stores to"
    );
    for words in [
        [1 << 9, 0xFFF << 12, 0, 0],
        [0, 0xFFF << 12, 2 << 20, 0],
        [0, 0xFFF << 12, 2 << 22, 0],
        [1 << 29, 0xFFF << 12, 0, 0],
        [0, 0xFFF << 12 | 0x100, 0, 0],
        [0, 0xFFF << 12, 0x80, 0],
        [0, 0xFFF << 12, 0, 3 << 30],
    ] {
        assert_eq!(sample_beside("image_sample_lz", words), "translated", "the S# is read as the program runs: {words:x?}");
    }
    let gather = |a: &mut crate::testing::Asm, name: &str, srsrc: u8, dmask: u8, dim: u8| {
        for (k, x) in [0, 0xFFF << 12, 0, 0].into_iter().enumerate() {
            a.sop1("s_mov_b32", Operand::Sgpr(48 + k as u8), Operand::Literal(x));
        }
        a.image(name, 8, 0, srsrc, 48, dmask, dim);
    };
    assert_eq!(
        refusal(&|a| {
            a.image("image_store", 4, 0, 8, 0, 0x1, 1);
            gather(a, "image_gather4_lz", 8, 0x1, 1);
        }),
        "image_gather4_lz with a gather from an image the program also stores to"
    );
    for name in ["image_gather4_lz", "image_gather4_c_lz"] {
        let beside = refusal(&|a| {
            a.image("image_store", 4, 0, 8, 0, 0x1, 1);
            gather(a, name, 16, 0x1, 1);
        });
        assert_eq!(beside, "translated", "{name} beside a store it is told apart from as the program runs");
    }
    for name in ["image_gather4_l", "image_gather4_c_l"] {
        let beside = refusal(&|a| {
            a.v("v_mov_b32", 2, &[Operand::Int(0)]);
            a.v("v_mov_b32", 3, &[Operand::Int(0)]);
            a.image("image_store", 4, 0, 8, 0, 0x1, 1);
            gather(a, name, 16, 0x1, 1);
        });
        assert_eq!(beside, "translated", "{name} at the constant level 0 beside a store told apart as the program runs");
    }
    for name in ["image_gather4_lz_o", "image_gather4_c_lz_o"] {
        let beside = refusal(&|a| {
            a.image("image_store", 4, 0, 8, 0, 0x1, 1);
            gather(a, name, 16, 0x1, 1);
        });
        assert_eq!(beside, format!("{name} with a gather with texel offsets from an image a store may reach through another descriptor"));
    }
    assert_eq!(refusal(&|a| gather(a, "image_gather4_lz", 8, 0x3, 1)), "image_gather4_lz with a gather of other than one channel");
    assert_eq!(
        refusal(&|a| gather(a, "image_gather4_c_lz", 8, 0x1, 2)),
        "image_gather4_c_lz with a gather of other than a 2D image or 2D array"
    );
    let at_level = |a: &mut crate::testing::Asm, level: Operand| {
        a.sop1("s_mov_b32", Operand::Sgpr(60), Operand::Int(0));
        a.v("v_mov_b32", 2, &[level]);
    };
    for zero in [Operand::Int(0), Operand::Literal(0x8000_0000), Operand::Sgpr(60)] {
        assert_eq!(
            refusal(&|a| {
                at_level(a, zero);
                gather(a, "image_gather4_l", 8, 0x1, 1);
            }),
            "translated",
            "{zero:?}"
        );
    }
    assert_eq!(refusal(&|a| gather(a, "image_gather4_l", 8, 0x1, 1)), "translated", "a level the program reads");
    for name in ["image_gather4_l", "image_gather4_c_l"] {
        assert_eq!(
            refusal(&|a| {
                at_level(a, Operand::Float(crate::isa::InlineFloat::One));
                gather(a, name, 8, 0x1, 1);
            }),
            "translated",
            "{name} at level 1"
        );
    }
    assert_eq!(
        refusal(&|a| {
            at_level(a, Operand::Int(0));
            a.sop1("s_mov_b32", Operand::ExecLo, Operand::Int(1));
            gather(a, "image_gather4_l", 8, 0x1, 1);
        }),
        "translated",
        "a level written under another EXEC"
    );
    let deeper = |name: &str| format!("{name} with a gather at a level other than 0 of a cube or from an image a store may reach");
    assert_eq!(refusal(&|a| gather(a, "image_gather4_l_o", 8, 0x1, 1)), "translated", "with texel offsets");
    assert_eq!(
        refusal(&|a| {
            a.image("image_store", 4, 0, 8, 0, 0x1, 1);
            gather(a, "image_gather4_l", 16, 0x1, 1);
        }),
        deeper("image_gather4_l"),
        "beside a store"
    );
    assert_eq!(refusal(&|a| gather(a, "image_gather4", 8, 0x1, 1)), "image_gather4 with a gather at a level from derivatives or a bias");
    assert_eq!(refusal(&|a| gather(a, "image_gather4_c_lz_o", 8, 0x1, 3)), "image_gather4_c_lz_o with a cube or multisampled image");
    assert_eq!(refusal(&|a| gather(a, "image_sample_o", 8, 0xF, 1)), "image_sample_o with a sample with texel offsets");
    assert_eq!(
        refusal(&|a| gather(a, "image_sample_c_d", 8, 0x1, 1)),
        "image_sample_c_d with a compared sample with a bias or derivatives"
    );
    for name in ["image_sample_c_lz", "image_sample_c_l", "image_sample_c"] {
        assert_eq!(refusal(&|a| gather(a, name, 8, 0x1, 2)), format!("{name} with a compared sample of a 3D image"));
    }
    assert_eq!(refusal(&|a| gather(a, "image_sample_l", 8, 0x1, 6)), "image_sample_l with a sample or gather of a multisampled image");
    for name in ["image_sample_cl", "image_sample_b_cl", "image_sample_c_cl", "image_sample_d_cl"] {
        assert_eq!(refusal(&|a| gather(a, name, 8, 0x1, 1)), "translated", "{name}");
    }
    assert_eq!(
        refusal(&|a| {
            a.image("image_store", 4, 0, 8, 0, 0x1, 1);
            gather(a, "image_sample_cl", 16, 0x1, 1);
        }),
        "image_sample_cl with a sample with a level clamp from an image a store may reach"
    );
    assert_eq!(refusal(&|a| gather(a, "image_sample_c_cd", 8, 0x1, 1)), "image_sample_c_cd isn't translated yet");
    assert_eq!(
        refusal(&|a| a.image("image_load", 4, 0, 32, 0, 0xF, 1)),
        "image_load with a T# not read from a table or a resource heap: user SGPRs (no parameter)"
    );
    assert_eq!(refusal(&|a| a.image("image_load", 4, 0, 8, 0, 0xF, 3)), "image_load with a cube or multisampled image");
    assert_eq!(refusal(&|a| a.image("image_store", 4, 0, 8, 0, 0x7, 1)), "translated", "a store of fewer than four channels");
    assert_eq!(refusal(&|a| a.image("image_load", 4, 0, 8, 0, 0, 1)), "image_load with no channels");
    assert_eq!(refusal(&|a| gather(a, "image_sample", 8, 0xF, 1)), "translated", "a compute program's quads are the console's");
    assert_eq!(
        refusal(&|a| a.image("image_sample_c", 4, 0, 8, 0, 0xF, 1)),
        "image_sample_c with an S# neither constant nor read from a table or a sampler heap: user SGPRs (no parameter)"
    );
}

#[test]
fn lds_up_to_the_hosts_32_kib_translates_and_past_it_is_refused() {
    let ds = crate::isa::Ds { offset0: 0, offset1: 0, gds: false, addr: 0, data0: 0, data1: 0, vdst: 1 };
    let code = assemble(vec![
        Item::I(inst(Op::DsWriteB32, Fields::Ds(ds))),
        Item::I(inst(Op::DsAddRtnU32, Fields::Ds(ds))),
        Item::I(sopp(Op::SEndpgm, 0)),
    ]);
    let program = |lds_bytes| NativeProgram { lds_bytes, ..cs(code.clone(), 0) };
    for bytes in [0, 4, 4093, lds::HOST_BYTES] {
        let t = translate(&program(bytes)).unwrap_or_else(|e| panic!("{bytes} bytes: {e}"));
        check(&format!("lds-{bytes}"), &t);
    }
    assert_eq!(
        translate(&program(lds::HOST_BYTES + 4)).unwrap_err().to_string(),
        "ds_write_b32 with more LDS than a host workgroup's 32 KiB; ds_add_rtn_u32 with more LDS than a host workgroup's 32 KiB"
    );
}

#[test]
fn an_lds_counter_translates_and_one_on_gds_is_refused_by_name() {
    let counter = |gds: bool| {
        let ds = crate::isa::Ds { offset0: 4, offset1: 0, gds, addr: 0, data0: 0, data1: 0, vdst: 1 };
        let code = assemble(vec![
            Item::I(inst(Op::DsAppend, Fields::Ds(ds))),
            Item::I(inst(Op::DsConsume, Fields::Ds(ds))),
            Item::I(sopp(Op::SEndpgm, 0)),
        ]);
        NativeProgram { lds_bytes: 64, ..cs(code, 0) }
    };
    let t = translate(&counter(false)).unwrap_or_else(|e| panic!("{e}"));
    check("lds-counter", &t);
    assert_eq!(translate(&counter(true)).unwrap_err().to_string(), "ds_append with GDS; ds_consume with GDS");
}

/// A 64-lane or 32-lane vertex program with the stage data's `outputs` (param, row) and `inputs` vertex inputs.
pub(super) fn vs(code: Vec<u32>, wave: Wave, outputs: &[(u8, u8)], inputs: usize) -> NativeProgram {
    use crate::container::native::{RootParam, RootType, Usage, VsInput, VsOutput};
    let outputs = outputs
        .iter()
        .map(|&(param, row)| VsOutput { usage: Usage::Generic, row, param, per_primitive: false, fp16: false, pack2: false })
        .collect();
    let inputs = (0..inputs as u8).map(|k| VsInput { usage: Usage::Generic, row: k, mask: 0xF, vgpr: 4 + 4 * k }).collect();
    let user = RootParam { root: RootType::Constants, table_offset_dwords: 0, sgprs: 2, base_register: 0, user_data: 0, slot: 0 };
    NativeProgram {
        stage: HwStage::Vs,
        wave,
        vgprs: 256,
        sgprs: 106,
        lds_bytes: 0,
        layout: vec![user],
        used: Vec::new(),
        io: StageIo::Vs { inputs, outputs, clip_cntl: None },
        code,
    }
}

/// The vertex index and instance and a user SGPR in, the position and two parameters out: each parameter as the
/// pixel input row it's linked to, or its own row, and one no pixel input reads left out. Each parameter is four
/// columns, as the pixel translation's inputs are, whichever components the program exports.
#[test]
fn vertex_programs_translate_to_valid_dxil() {
    use Operand::*;
    let program = || {
        let mut a = crate::testing::Asm::new();
        a.v("v_cvt_f32_u32", 8, &[Vgpr(0)]);
        a.v("v_cvt_f32_u32", 9, &[Vgpr(3)]);
        a.v("v_mov_b32", 10, &[Sgpr(1)]);
        a.v("v_mov_b32", 11, &[Float(crate::isa::InlineFloat::One)]);
        a.inst(
            Op::Exp,
            Fields::Exp(crate::isa::Exp { enable: 0xF, target: 12, compr: false, done: true, valid_mask: false, src: [8, 9, 10, 11] }),
        );
        a.inst(
            Op::Exp,
            Fields::Exp(crate::isa::Exp { enable: 0x3, target: 32, compr: false, done: false, valid_mask: false, src: [10, 11, 0, 0] }),
        );
        a.inst(
            Op::Exp,
            Fields::Exp(crate::isa::Exp { enable: 0xF, target: 33, compr: false, done: false, valid_mask: false, src: [8, 9, 10, 11] }),
        );
        a.inst(
            Op::Exp,
            Fields::Exp(crate::isa::Exp { enable: 0x1, target: 34, compr: false, done: false, valid_mask: false, src: [8, 0, 0, 0] }),
        );
        a.finish()
    };
    for wave in [Wave::W32, Wave::W64] {
        let native = vs(program(), wave, &[(0, 0), (1, 1), (2, 2)], 0);
        for (name, t) in [("own", translate(&native)), ("linked", super::translate_vertex(&native, &[(1, 0), (0, 3)], &[]))] {
            let t = t.unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(t.user_sgprs, 2);
            check(&format!("vertex-{name}-{wave:?}"), &t);
            let shader = crate::container::Shader::parse(&t.container).unwrap();
            let attrs: Vec<u8> = shader.outputs.elements.iter().filter(|e| e.name == "ATTR").map(|e| e.mask).collect();
            assert!(!attrs.is_empty() && attrs.iter().all(|&m| m == 0xF), "{name}: ATTR masks {attrs:?}");
        }
    }
    let refused = |native: &NativeProgram| translate(native).map_or_else(|e| e.to_string(), |_| "translated".into());
    assert_eq!(refused(&vs(program(), Wave::W64, &[], 1)), "s_swappc_b64 with vertex inputs with no input layout to fetch them from");
    let mut a = crate::testing::Asm::new();
    a.inst(Op::Exp, Fields::Exp(crate::isa::Exp { enable: 0x1, target: 13, compr: false, done: true, valid_mask: false, src: [0; 4] }));
    assert_eq!(refused(&vs(a.finish(), Wave::W64, &[], 0)), "exp with a position export past pos0 with no PA_CL_VS_OUT_CNTL");
    let mut a = crate::testing::Asm::new();
    a.v("v_mov_b32", 1, &[Vgpr(0)]);
    a.inst(Op::Exp, Fields::Exp(crate::isa::Exp { enable: 0x1, target: 32, compr: false, done: false, valid_mask: false, src: [1; 4] }));
    a.inst(Op::Exp, Fields::Exp(crate::isa::Exp { enable: 0x1, target: 33, compr: false, done: true, valid_mask: false, src: [1; 4] }));
    let two = vs(a.finish(), Wave::W32, &[(0, 0), (1, 0)], 0);
    assert_eq!(refused(&two), "exp with two parameters linked to one pixel input");
}

/// A vertex program the console's driver finalized: it fetches its own vertices through the vertex-buffer table in
/// `s[0:1]` (slot 0's V#, copied and its high half masked as the driver does), adds the base vertex in `s2` and the start
/// instance in `s3`, and reads a constant in `s4`. Each load from the table reads `b1`'s V#s, and the base vertex `b1`'s first vertex.
#[test]
fn a_vertex_program_with_the_drivers_own_user_sgprs_translates_to_valid_dxil() {
    use crate::container::native::{RootParam, RootType};
    use Operand::*;
    let mut a = crate::testing::Asm::new();
    a.sop1("s_mov_b64", Sgpr(8), Sgpr(0));
    a.sop2("s_bfe_u32", Sgpr(9), Sgpr(9), Literal(0x80000));
    a.smem("s_load_dwordx4", 8, 8, 0, None);
    a.smem("s_load_dwordx4", 12, 8, 16, None);
    a.v("v_add_nc_u32", 0, &[Sgpr(2), Vgpr(0)]);
    a.v("v_add_nc_u32", 3, &[Sgpr(3), Vgpr(3)]);
    a.buffer("buffer_load_dwordx3", 4, 0, 8, Int(0), 0, true, false);
    a.buffer("buffer_load_dwordx2", 7, 3, 12, Int(0), 16, true, false);
    a.v("v_mov_b32", 9, &[Sgpr(4)]);
    a.inst(
        Op::Exp,
        Fields::Exp(crate::isa::Exp { enable: 0xF, target: 12, compr: false, done: true, valid_mask: false, src: [4, 5, 6, 9] }),
    );
    a.inst(
        Op::Exp,
        Fields::Exp(crate::isa::Exp { enable: 0x3, target: 32, compr: false, done: false, valid_mask: false, src: [7, 8, 0, 0] }),
    );
    let param = |root, user_data, sgprs| RootParam { root, table_offset_dwords: 0, sgprs, base_register: 0, user_data, slot: 0 };
    for wave in [Wave::W32, Wave::W64] {
        let mut native = vs(a.clone().finish(), wave, &[(0, 0)], 0);
        native.layout = vec![
            param(RootType::VertexBuffers, 0, 2),
            param(RootType::BaseVertex, 2, 1),
            param(RootType::StartInstance, 3, 1),
            param(RootType::Constants, 4, 1),
        ];
        let t = translate(&native).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(t.user_sgprs, 5);
        check(&format!("vertex-driver-sgprs-{wave:?}"), &t);
    }
}

/// A vertex program that reads only the start instance among the driver's SGPRs, with no memory operations, still
/// declares the `b1` it reads it from.
#[test]
fn a_vertex_program_reading_only_the_start_instance_declares_b1() {
    use crate::container::native::{RootParam, RootType};
    use Operand::*;
    let mut a = crate::testing::Asm::new();
    a.v("v_add_nc_u32", 3, &[Sgpr(0), Vgpr(3)]);
    a.v("v_cvt_f32_u32", 4, &[Vgpr(3)]);
    a.inst(
        Op::Exp,
        Fields::Exp(crate::isa::Exp { enable: 0xF, target: 12, compr: false, done: true, valid_mask: false, src: [4, 4, 4, 4] }),
    );
    let mut native = vs(a.finish(), Wave::W32, &[], 0);
    native.layout =
        vec![RootParam { root: RootType::StartInstance, table_offset_dwords: 0, sgprs: 1, base_register: 0, user_data: 0, slot: 0 }];
    let t = translate(&native).unwrap_or_else(|e| panic!("{e}"));
    check("vertex-start-instance", &t);
    let psv = crate::container::Dxbc::parse(&t.container).unwrap().part(crate::container::FourCC(*b"PSV0")).unwrap().to_vec();
    let word = |at: usize| u32::from_le_bytes(psv[at..at + 4].try_into().unwrap());
    let at = 4 + word(0) as usize;
    let binds: Vec<[u32; 3]> = (0..word(at) as usize).map(|k| at + 8 + 24 * k).map(|b| [word(b), word(b + 4), word(b + 8)]).collect();
    assert!(binds.contains(&[2, crate::binding::SPACE, crate::binding::BINDINGS]), "b1 among {binds:?}");
}

/// Compressed exports to UINT16 and SINT16 targets are integer outputs, stored as integers.
#[test]
fn compressed_integer_exports_translate_to_valid_dxil() {
    use crate::container::native::ExportFormat;
    let compr = |target, src: [u8; 4], last| {
        Item::I(inst(Op::Exp, Fields::Exp(crate::isa::Exp { enable: 0xF, target, compr: true, done: last, valid_mask: last, src })))
    };
    let mut p =
        ps(assemble(vec![compr(0, [0, 1, 0, 0], false), compr(1, [1, 0, 0, 0], true), Item::I(sopp(Op::SEndpgm, 0))]), Wave::W32, 1 << 15);
    let StageIo::Ps { exports, .. } = &mut p.io else { unreachable!() };
    exports[..2].copy_from_slice(&[ExportFormat::Uint16, ExportFormat::Sint16]);
    let t = translate(&p).unwrap_or_else(|e| panic!("{e}"));
    check("compressed-integer-exports", &t);
}

/// A pixel input links to the vertex output of its semantic and index, wherever each signature puts it, and through
/// it to the parameter that output is exported as; one no vertex output matches is named.
#[test]
fn vertex_parameters_link_to_pixel_inputs_by_semantic() {
    use crate::container::Signature;
    use crate::container::native::{PsInput, Usage, VsOutput};
    use crate::container::signature::Element;
    let element = |name: &str, index, register| Element {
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
    let vs_sig = Signature { elements: vec![element("SV_Position", 0, 0), element("TEXCOORD", 0, 1), element("COLOR", 1, 2)] };
    let outputs: Vec<VsOutput> = [(1, 5), (2, 7)]
        .into_iter()
        .map(|(row, param)| VsOutput { usage: Usage::Generic, row, param, per_primitive: false, fp16: false, pack2: false })
        .collect();
    let ps_sig = Signature { elements: vec![element("color", 1, 0), element("TEXCOORD", 0, 3)] };
    let input =
        |row| PsInput { usage: Usage::Generic, row, mask: 0xF, attr: row, flat: false, linear: false, fp16: false, pack2: false, row2: 0 };
    assert_eq!(super::link(&vs_sig, &outputs, &ps_sig, &[input(0), input(3)]), Ok(vec![(7, 0), (5, 3)]));
    let missing = Signature { elements: vec![element("NORMAL", 0, 0)] };
    assert_eq!(
        super::link(&vs_sig, &outputs, &missing, &[input(0)]),
        Err("the pixel shader reads NORMAL0, which the vertex shader doesn't write".into())
    );
    assert_eq!(super::link(&Signature::default(), &outputs, &ps_sig, &[input(1)]), Ok(vec![(5, 1)]), "by register");
    let masked = |mut e: Element, mask| {
        e.mask = mask;
        e
    };
    let packed = Signature { elements: vec![masked(element("TEXCOORD", 0, 1), 0x3), masked(element("COLOR", 1, 1), 0xC)] };
    let moved = Signature { elements: vec![masked(element("COLOR", 1, 0), 0x3)] };
    assert_eq!(
        super::link(&packed, &outputs, &moved, &[input(0)]),
        Err("the pixel shader reads COLOR1 in components 0x3 of its register, which the vertex shader writes in 0xc".into())
    );
    let kept = Signature { elements: vec![masked(element("COLOR", 1, 0), 0x4)] };
    assert_eq!(super::link(&packed, &outputs, &kept, &[input(0)]), Ok(vec![(5, 0)]), "a subset in place");
}

/// A vertex program that calls its fetch: each input loaded from the input layout's element in its slot, the
/// per-instance one at the start instance plus the instance over its step rate; the call where its loads can't stand
/// for it is refused by name, as is a layout that doesn't name an input's semantic or names a format the fetch lacks.
#[test]
fn a_vertex_program_that_calls_its_fetch_translates_to_valid_dxil() {
    use super::{APPEND_ALIGNED, LayoutElement, attributes};
    use Operand::*;
    let code = |before: &dyn Fn(&mut crate::testing::Asm)| {
        let mut a = crate::testing::Asm::new();
        before(&mut a);
        a.sop1("s_swappc_b64", Sgpr(4), Sgpr(4));
        a.inst(
            Op::Exp,
            Fields::Exp(crate::isa::Exp { enable: 0xF, target: 12, compr: false, done: true, valid_mask: false, src: [4, 5, 6, 7] }),
        );
        for (k, target) in [32u8, 33].into_iter().enumerate() {
            let v = 8 + 4 * k as u8;
            let e = crate::isa::Exp { enable: 0xF, target, compr: false, done: false, valid_mask: false, src: [v, v + 1, v + 2, v + 3] };
            a.inst(Op::Exp, Fields::Exp(e));
        }
        a.finish()
    };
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
    let signature =
        crate::container::Signature { elements: vec![element("POSITION", 0, 0), element("COLOR", 0, 1), element("COLOR", 1, 2)] };
    let layout = |colour1: u32| {
        let e = |name: &str, index, format, slot, offset, per_instance, step_rate| LayoutElement {
            name: String::from(name),
            index,
            format,
            slot,
            offset,
            per_instance,
            step_rate,
        };
        vec![e("Position", 0, 6, 0, 0, false, 0), e("color", 0, 87, 0, APPEND_ALIGNED, false, 0), e("COLOR", 1, colour1, 3, 8, true, 2)]
    };
    let native = vs(code(&|a| a.v3("v_nop", 0, None, &[], 0, 0)), Wave::W64, &[(0, 0), (1, 1)], 3);
    let StageIo::Vs { inputs, .. } = &native.io else { unreachable!() };
    let fetched = attributes(&signature, inputs, &layout(35)).unwrap();
    assert_eq!(
        fetched.iter().map(|a| (a.slot, a.offset, a.instance_rate)).collect::<Vec<_>>(),
        [(0, 0, None), (0, 12, None), (3, 8, Some(2))]
    );
    assert_eq!(fetched.iter().map(|a| a.select).collect::<Vec<_>>(), [[4, 5, 6, 1], [6, 5, 4, 7], [4, 5, 0, 1]]);
    assert_eq!(
        fetched.iter().map(|a| super::formats::format(a.format.into())).collect::<Vec<_>>(),
        [Some((13, super::formats::FLOAT)), Some((10, super::formats::UNORM)), Some((5, super::formats::UNORM))]
    );
    for wave in [Wave::W32, Wave::W64] {
        let native = NativeProgram { wave, ..native.clone() };
        let t = super::translate_vertex(&native, &[(0, 0), (1, 1)], &fetched).unwrap_or_else(|e| panic!("{e}"));
        check(&format!("vertex-fetch-{wave:?}"), &t);
    }
    assert_eq!(attributes(&signature, inputs, &layout(29)).unwrap_err(), "COLOR1 has DXGI format 29");
    let mut packed = layout(35);
    packed.insert(1, LayoutElement { name: "BLENDWEIGHT".into(), format: 85, offset: 12, ..packed[1].clone() });
    packed[2].offset = 13;
    packed.insert(3, LayoutElement { name: "TANGENT".into(), format: 61, offset: APPEND_ALIGNED, slot: 1, ..packed[1].clone() });
    packed.insert(4, LayoutElement { name: "BINORMAL".into(), format: 41, offset: APPEND_ALIGNED, slot: 1, ..packed[1].clone() });
    let offsets = |l: &[LayoutElement]| attributes(&signature, inputs, l).map(|a| a.iter().map(|a| a.offset).collect::<Vec<_>>());
    assert_eq!(offsets(&packed), Ok(vec![0, 13, 8]), "an element of a format the fetch lacks that no input reads is no matter");
    packed[2].offset = APPEND_ALIGNED;
    assert_eq!(offsets(&packed).unwrap_err(), "color0 is appended after an element of a format the fetch doesn't take");
    let slot1 = attributes(
        &signature,
        inputs,
        &[
            layout(35)[0].clone(),
            packed[3].clone(),
            LayoutElement { name: "COLOR".into(), index: 0, ..packed[4].clone() },
            layout(35)[2].clone(),
        ],
    );
    assert_eq!(slot1.unwrap()[1].offset, 4, "appended after an R8_UNORM, an R32_FLOAT starts 4-byte aligned");
    assert_eq!(attributes(&signature, inputs, &layout(35)[..2]).unwrap_err(), "the input layout has no COLOR1");
    let refused = |native: &NativeProgram| {
        super::translate_vertex(native, &[(0, 0), (1, 1)], &fetched).map_or_else(|e| e.to_string(), |_| "translated".into())
    };
    let written = vs(code(&|a| a.v("v_mov_b32", 9, &[Int(1)])), Wave::W64, &[(0, 0), (1, 1)], 3);
    assert_eq!(refused(&written), "s_swappc_b64 with a fetch call after the program writes a VGPR");
    let stored = vs(code(&|a| a.buffer("buffer_store_dword", 0, 0, 8, Int(0), 0, true, false)), Wave::W64, &[(0, 0), (1, 1)], 3);
    assert_eq!(refused(&stored), "s_swappc_b64 with a fetch call after the program writes memory");
    let looped = vs(
        code(&|a| {
            let top = a.label();
            a.place(top);
            a.branch("s_cbranch_scc1", top);
        }),
        Wave::W64,
        &[(0, 0), (1, 1)],
        3,
    );
    assert_eq!(refused(&looped), "s_swappc_b64 with a fetch call in a block a branch returns to");
    let mut a = crate::testing::Asm::new();
    a.inst(
        Op::Exp,
        Fields::Exp(crate::isa::Exp { enable: 0xF, target: 12, compr: false, done: true, valid_mask: false, src: [4, 5, 6, 7] }),
    );
    let uncalled = vs(a.finish(), Wave::W64, &[], 3);
    assert_eq!(refused(&uncalled), "s_swappc_b64 with vertex inputs with no fetch call in the program's first block");
    let twice = vs(code(&|a| a.sop1("s_swappc_b64", Sgpr(4), Sgpr(4))), Wave::W64, &[(0, 0), (1, 1)], 3);
    assert_eq!(refused(&twice), "s_swappc_b64 with more than one fetch call");
    let elsewhere = vs(code(&|a| a.sop1("s_swappc_b64", Sgpr(6), Sgpr(6))), Wave::W64, &[(0, 0), (1, 1)], 3);
    assert_eq!(refused(&elsewhere), "control flow: s_swappc_b64 jumps to a register");
    let mut high = vs(code(&|_| {}), Wave::W64, &[(0, 0), (1, 1)], 3);
    if let StageIo::Vs { inputs, .. } = &mut high.io {
        inputs[2].vgpr = 253;
    }
    assert_eq!(refused(&high), "s_swappc_b64 with vertex inputs past v255");
}

/// Position exports past pos0 as `PA_CL_VS_OUT_CNTL` makes them: the clip and cull distances of the first vector after
/// the misc vector when it's on (whose point size is left out), each distance a clip distance where its clip bit is set
/// (with its cull bit too, as the console's compiler sets them) and a cull distance where only its cull bit is; the
/// second vector's after it; packed into two rows, clip distances first; an export the register doesn't enable
/// dropped. A render target index is refused by name.
#[test]
fn position_exports_past_pos0_are_the_clip_and_cull_distances_the_register_names() {
    use Operand::*;
    let exp = |a: &mut crate::testing::Asm, target: u8, done: bool| {
        a.inst(Op::Exp, Fields::Exp(crate::isa::Exp { enable: 0xF, target, compr: false, done, valid_mask: false, src: [8, 9, 10, 11] }));
    };
    let mut a = crate::testing::Asm::new();
    for (k, x) in [0.5f32, -1.0, 2.0, 1.0].into_iter().enumerate() {
        a.v("v_mov_b32", 8 + k as u8, &[Literal(x.to_bits())]);
    }
    exp(&mut a, 12, false);
    for target in 13..=15 {
        exp(&mut a, target, target == 15);
    }
    let code = a.finish();
    let outputs = |cntl: u32| {
        let native = NativeProgram {
            io: StageIo::Vs { inputs: Vec::new(), outputs: Vec::new(), clip_cntl: Some(cntl) },
            ..vs(code.clone(), Wave::W64, &[], 0)
        };
        let t = translate(&native).map_err(|e| e.to_string())?;
        check(&format!("vertex-distances-{cntl:x}"), &t);
        for (name, gs) in [("rect", super::rect_gs(&t.container)?), ("quad", super::quad_gs(&t.container)?)] {
            if let Some(verdict) = dxv(&format!("vertex-distances-{cntl:x}-{name}"), &gs) {
                assert_eq!(verdict, Ok(()), "{name}");
            }
        }
        let shader = crate::container::Shader::parse(&t.container).unwrap();
        Ok::<_, String>(shader.outputs.elements.iter().map(|e| (e.name.clone(), e.semantic_index, e.register, e.mask)).collect::<Vec<_>>())
    };
    let position = ("SV_Position".to_string(), 0, 0, 0xF);
    let named = |n: &str, i, r, m| (n.to_string(), i, r, m);
    assert_eq!(outputs(0x0140_0101).unwrap(), [position.clone(), named("SV_ClipDistance", 0, 1, 1)]);
    assert_eq!(
        outputs(1 << 21 | 1 << 16 | 1 << 22 | 1 << 23 | 0b0101 | 0b1111 << 8 | 1 << 4 | 1 << 12).unwrap(),
        [
            position.clone(),
            named("SV_ClipDistance", 0, 1, 0b0111),
            named("SV_CullDistance", 0, 1, 0b1000),
            named("SV_CullDistance", 1, 2, 1)
        ]
    );
    assert_eq!(outputs(0).unwrap(), [position]);
    assert_eq!(outputs(1 << 22 | 1 << 18).unwrap_err(), "exp with a render target or viewport index from the vertex program");
}

/// A T# spilled to lanes of a VGPR and read back after more places than a register's definitions are listed at, each on
/// a path of its own, spill other values to other lanes of that VGPR: only the writes of the T#'s own lanes define it.
#[test]
fn a_spill_lane_is_defined_only_by_the_writes_of_that_lane() {
    let mut a = crate::testing::Asm::new();
    image_descriptors(&mut a);
    for k in 0..8u8 {
        a.v("v_writelane_b32", 60, &[Operand::Sgpr(8 + k), Operand::Int(k as i8)]);
    }
    for r in 0..crate::ir::sources::MAX_DEFINITIONS as u8 + 4 {
        let skip = a.label();
        a.sopc("s_cmp_eq_u32", Operand::Sgpr(11), Operand::Literal(r as u32));
        a.branch("s_cbranch_scc1", skip);
        a.v("v_writelane_b32", 60, &[Operand::Sgpr(0), Operand::Int(8 + r as i8)]);
        a.place(skip);
    }
    for k in 0..8u8 {
        a.v("v_readlane_b32", 32 + k, &[Operand::Vgpr(60), Operand::Int(k as i8)]);
    }
    a.image("image_load", 4, 0, 32, 0, 0x1, 1);
    let t = translate(&with_images(a.finish())).unwrap_or_else(|e| panic!("{e}"));
    check("spill-lane-defined-by-its-lane", &t);
}

/// A program of about `insts` instructions with one image load per 25 of them, each in a block of its own behind a
/// branch: the T# loaded once at the start, read back from VGPR lanes before each load where `spill`.
fn readers(insts: usize, spill: bool) -> NativeProgram {
    let mut a = crate::testing::Asm::new();
    image_descriptors(&mut a);
    if spill {
        for k in 0..8u8 {
            a.v("v_writelane_b32", 60, &[Operand::Sgpr(8 + k), Operand::Int(k as i8)]);
        }
    }
    let pad = if spill { 25 - 12 } else { 25 - 4 };
    for r in 0..insts / 25 {
        let skip = a.label();
        a.sopc("s_cmp_eq_u32", Operand::Sgpr(11), Operand::Literal(r as u32));
        a.branch("s_cbranch_scc1", skip);
        for _ in 0..pad {
            a.v("v_add_nc_u32", 1, &[Operand::Int(1), Operand::Vgpr(1)]);
        }
        a.place(skip);
        if spill {
            for k in 0..8u8 {
                a.v("v_readlane_b32", 32 + k, &[Operand::Vgpr(60), Operand::Int(k as i8)]);
            }
        }
        a.image("image_load", 4, 0, if spill { 32 } else { 8 }, 0, 0x1, 1);
    }
    with_images(a.finish())
}

/// Traces every image load's T# in a [`readers`] program, returning how many and the time it took.
fn trace_readers(n: &NativeProgram) -> (usize, std::time::Duration) {
    let p = crate::ir::Program::build(&n.code, n.stage, n.wave).unwrap();
    let start = std::time::Instant::now();
    let sources = crate::ir::sources::Sources::new(&p);
    let mut count = 0;
    for (b, block) in p.blocks.iter().enumerate() {
        for (i, inst) in block.insts.iter().enumerate() {
            if let crate::isa::Fields::Mimg(m) = &inst.fields {
                std::hint::black_box(descriptors::trace(&sources, n, b as u32, i, m.srsrc, 8));
                count += 1;
            }
        }
    }
    (count, start.elapsed())
}

/// Tracing every T# of a program grows with its size, not its square: 4x the instructions and readers take well under 8x
/// the time (the fastest of three runs each), with spill lanes and without.
#[test]
fn descriptor_tracing_grows_linearly() {
    for spill in [false, true] {
        let fastest = |insts| {
            let n = readers(insts, spill);
            (0..3).map(|_| trace_readers(&n).1).min().unwrap_or_default()
        };
        let (small, large) = (fastest(6_000), fastest(24_000));
        assert!(large < small * 8, "spill {spill}: {small:?} for 6k instructions, {large:?} for 24k");
    }
}

#[test]
#[ignore = "timings, by hand: cargo test --release -p xsemu-shader --features testing -- --ignored descriptor_tracing_timings --nocapture"]
fn descriptor_tracing_timings() {
    for spill in [false, true] {
        for insts in [6_000, 12_000, 25_000] {
            let n = readers(insts, spill);
            let (count, traced) = trace_readers(&n);
            let start = std::time::Instant::now();
            let t = translate(&n);
            let whole = start.elapsed();
            println!("spill {spill} insts {insts} readers {count}: trace {traced:?}, translate {whole:?} ({})", t.is_ok());
        }
    }
}

/// A wave64 mesh program of 128 threads as the console's compiler makes them: each thread its index from the wave's
/// index in s3 and its lane, the group from v5's first lane; thread 0 alone sending GS_ALLOC_REQ for `vertices` and
/// `primitives`; after a barrier, each thread below the primitive count a triangle of its vertex and the next two, and
/// each below the vertex count its position and one parameter (and, with `clip`, four clip distances in pos1).
fn mesh_program(vertices: u16, primitives: u16, clip: bool) -> Vec<u32> {
    use Operand::*;
    let v = Vgpr;
    let mut a = crate::testing::Asm::new();
    a.v("v_mbcnt_lo_u32_b32", 0, &[Int(-1), Int(0)]);
    a.v("v_mbcnt_hi_u32_b32", 0, &[Int(-1), v(0)]);
    a.sop2("s_bfe_u32", Sgpr(3), Sgpr(3), Literal(24 | 4 << 16));
    a.v3("v_lshl_add_u32", 0, None, &[Sgpr(3), Int(6), v(0)], 0, 0);
    a.v("v_readfirstlane_b32", 2, &[v(5)]);
    a.sop2("s_lshr_b32", Sgpr(12), Sgpr(2), Int(7));
    a.sopk("s_movk_i32", Sgpr(38), vertices);
    a.sopk("s_movk_i32", Sgpr(40), primitives);
    a.sop1("s_mov_b64", Sgpr(0), ExecLo);
    a.v("v_cmpx_eq_u32", 0, &[Int(0), v(0)]);
    let skip = a.label();
    a.branch("s_cbranch_execz", skip);
    a.sop2("s_lshl_b32", Sgpr(7), Sgpr(40), Int(12));
    a.sop2("s_or_b32", M0, Sgpr(7), Sgpr(38));
    a.inst(Op::SSendmsg, Fields::Sopp { simm16: 9 });
    a.place(skip);
    a.sop1("s_mov_b64", ExecLo, Sgpr(0));
    a.barrier();
    a.v("v_add_nc_u32", 1, &[Int(1), v(0)]);
    a.v("v_add_nc_u32", 2, &[Int(2), v(0)]);
    a.v3("v_lshl_or_b32", 3, None, &[v(1), Int(10), v(0)], 0, 0);
    a.v3("v_lshl_or_b32", 3, None, &[v(2), Int(20), v(3)], 0, 0);
    a.v("v_cmpx_gt_u32", 0, &[Sgpr(40), v(0)]);
    let e = |target, enable, src| Fields::Exp(crate::isa::Exp { enable, target, compr: false, done: true, valid_mask: false, src });
    a.inst(Op::Exp, e(20, 0x1, [3, 0, 0, 0]));
    a.sop1("s_mov_b64", ExecLo, Sgpr(0));
    a.v("v_cmpx_gt_u32", 0, &[Sgpr(40), v(0)]);
    a.v("v_cvt_f32_u32", 4, &[v(0)]);
    a.v("v_cvt_f32_u32", 5, &[Sgpr(12)]);
    a.v("v_mov_b32", 6, &[Int(0)]);
    a.v("v_mov_b32", 7, &[Float(crate::isa::InlineFloat::One)]);
    a.inst(Op::Exp, e(12, 0xF, [4, 5, 6, 7]));
    if clip {
        a.inst(Op::Exp, e(13, 0xF, [4, 5, 6, 7]));
    }
    a.inst(Op::Exp, e(32, 0xF, [7, 6, 5, 4]));
    a.inst(Op::SEndpgm, Fields::Sopp { simm16: 0 });
    a.finish()
}

fn ms(code: Vec<u32>, clip: bool, topology: u8) -> NativeProgram {
    use crate::container::native::{MeshIo, Usage, VsOutput};
    let param = VsOutput { usage: Usage::Generic, row: 1, param: 0, per_primitive: false, fp16: false, pack2: false };
    NativeProgram {
        stage: HwStage::Ms,
        wave: Wave::W64,
        vgprs: 256,
        sgprs: 106,
        lds_bytes: 0,
        layout: Vec::new(),
        used: Vec::new(),
        io: StageIo::Ms(MeshIo {
            outputs: vec![param],
            clip_cntl: if clip { 0xF | 1 << 22 } else { 0 },
            threads: 128,
            max_vertices: 128,
            max_primitives: 128,
            topology,
        }),
        code,
    }
}

/// Mesh programs whose waves' paths meet different numbers of barriers translate, each wave meeting the barriers its
/// path skips as group barriers: a path to its end past no barrier where another meets one, before the end's; a path
/// that skips a barrier and rejoins, where it rejoins (on the branch to the join, only where it's taken). One with a
/// barrier in a loop, which no count bounds, is refused.
#[test]
fn mesh_programs_whose_waves_meet_different_barriers() {
    let pads = |p: &NativeProgram| super::mesh::pads(&Program::build(&p.code, p.stage, p.wave).unwrap()).expect("bounded");

    let mut a = crate::testing::Asm::new();
    let end = a.label();
    a.branch("s_cbranch_scc1", end);
    a.barrier();
    a.inst(Op::SEndpgm, Fields::Sopp { simm16: 0 });
    a.place(end);
    a.inst(Op::SEndpgm, Fields::Sopp { simm16: 0 });
    let p = ms(a.finish(), false, 2);
    assert_eq!(pads(&p), [[0, 0], [0, 0], [1, 0]], "the end past no barrier meets one before the end's");
    check("mesh-early-end", &translate(&p).unwrap_or_else(|e| panic!("{e}")));

    let mut a = crate::testing::Asm::new();
    let join = a.label();
    a.branch("s_cbranch_scc1", join);
    a.barrier();
    a.place(join);
    a.barrier();
    a.inst(Op::SEndpgm, Fields::Sopp { simm16: 0 });
    let p = ms(a.finish(), false, 2);
    assert_eq!(pads(&p), [[1, 0], [0, 0], [0, 0]], "the branch past the barrier meets one where it's taken");
    check("mesh-join", &translate(&p).unwrap_or_else(|e| panic!("{e}")));

    let mut a = crate::testing::Asm::new();
    let top = a.label();
    a.place(top);
    a.barrier();
    a.branch("s_cbranch_scc1", top);
    a.inst(Op::SEndpgm, Fields::Sopp { simm16: 0 });
    let p = ms(a.finish(), false, 2);
    assert_eq!(translate(&p).unwrap_err(), Refusal::Form(Op::SBarrier, "a mesh program with a barrier in a loop"));
}

/// Mesh programs, triangles and lines, with and without clip distances, in both 64-lane layouts.
#[test]
fn mesh_programs_translate_to_valid_dxil() {
    for (clip, topology) in [(false, 2), (true, 2), (false, 1)] {
        let p = ms(mesh_program(100, 98, clip), clip, topology);
        let name = format!("mesh-{clip}-{topology}");
        let t = translate(&p).unwrap_or_else(|e| panic!("{name}: {e}"));
        check(&name, &t);
        let t = translate_dumping_in_pairs(&p, &[]).unwrap_or_else(|e| panic!("{name} in pairs: {e}"));
        check(&format!("{name}-pairs"), &t);
    }
}

#[test]
fn programs_that_trace_rays_are_told_apart() {
    let mut plain = crate::testing::Asm::new();
    plain.sop1("s_mov_b32", Operand::Sgpr(3), Operand::Int(0));
    let mut rays = plain.clone();
    let m = crate::isa::Mimg {
        dmask: 0xf,
        dim: 0,
        unorm: false,
        glc: false,
        dlc: false,
        slc: false,
        r128: true,
        tfe: false,
        lwe: false,
        a16: false,
        d16: false,
        vaddr: vec![0],
        nsa: false,
        vdata: 20,
        srsrc: 8,
        ssamp: 0,
    };
    rays.inst(crate::isa::Op::ImageBvhIntersectRay, crate::isa::Fields::Mimg(m));
    assert!(!traces_rays(&cs(plain.finish(), 8)));
    assert!(traces_rays(&cs(rays.finish(), 8)));
    assert!(!traces_rays(&cs(vec![0xffff_ffff; 3], 8)), "code that doesn't decode traces nothing");
}
