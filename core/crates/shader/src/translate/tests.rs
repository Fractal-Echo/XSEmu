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
}

#[test]
fn what_isnt_translated_is_refused_by_name() {
    let p = cs(
        assemble(vec![
            Item::I(inst(Op::SGetpcB64, Fields::Sop1 { sdst: Operand::Sgpr(0), src0: Operand::Null })),
            Item::I(sopp(Op::SEndpgm, 0)),
        ]),
        0,
    );
    assert_eq!(translate(&p).unwrap_err(), Refusal::Op(Op::SGetpcB64));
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
        "its new and compare values take two"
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
