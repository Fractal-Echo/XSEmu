//! The decoder against synthetic encodings: every operation of every encoding, in each form it can take, written by the
//! encoder from fields, decoded back to the same fields, and written again to the same words. A few hand-assembled
//! words pin the field layout to the hardware's, and random words check that decoding never panics and is stable.

use super::decode::implied;
use super::*;

fn round_trip(inst: &Inst) {
    let words = inst.encode();
    assert_eq!(words.len(), usize::from(inst.words), "{inst}: length");
    let back = decode(&words, 0).unwrap_or_else(|e| panic!("{inst}: {e} in {words:08x?}"));
    assert_eq!(&back, inst, "{inst}: {words:08x?}");
    assert_eq!(back.encode(), words, "{inst}");
    for len in 0..words.len() {
        assert_eq!(decode(&words[..len], 0), Err(DecodeError::Truncated), "{inst} cut to {len} words");
    }
}

fn valu(op: Op, enc: ValuEnc, v: Valu) -> Inst {
    let mut v = Valu { enc: Some(enc), ..v };
    if matches!(enc, ValuEnc::Vop1 | ValuEnc::Vop2 | ValuEnc::Vopc) {
        implied(op, &mut v);
    }
    let words = 1
        + u8::from(v.dpp.is_some() || v.sdwa.is_some())
        + u8::from(matches!(enc, ValuEnc::Vop3 | ValuEnc::Vop3p))
        + u8::from(v.src.iter().flatten().any(|s| s.literal().is_some()) || v.k.is_some());
    Inst { op, words, fields: Fields::Valu(v) }
}

const SRCS: [Operand; 3] = [Operand::Vgpr(201), Operand::Sgpr(33), Operand::Float(InlineFloat::NegFour)];

/// Every form an operation can be written in, with fields set to values that would show a misplaced bit.
pub(crate) fn forms(op: Op) -> Vec<Inst> {
    let one = |words, fields| vec![Inst { op, words, fields }];
    let lit = Operand::Literal(0xDEAD_BEEF);
    match op.format() {
        Format::Sop2 => vec![
            Inst { op, words: 1, fields: Fields::Sop2 { sdst: Operand::Sgpr(101), src0: Operand::ExecHi, src1: Operand::Int(-16) } },
            Inst { op, words: 2, fields: Fields::Sop2 { sdst: Operand::M0, src0: Operand::Int(64), src1: lit } },
        ],
        Format::Sopk => {
            let imm32 = op.has_imm32().then_some(0x1234_5678);
            one(1 + u8::from(imm32.is_some()), Fields::Sopk { sdst: Operand::Sgpr(77), simm16: 0xBEEF, imm32 })
        }
        Format::Sop1 => vec![
            Inst { op, words: 1, fields: Fields::Sop1 { sdst: Operand::VccHi, src0: Operand::Ttmp(15) } },
            Inst { op, words: 2, fields: Fields::Sop1 { sdst: Operand::Sgpr(0), src0: lit } },
        ],
        Format::Sopc => vec![
            Inst { op, words: 1, fields: Fields::Sopc { src0: Operand::Scc, src1: Operand::Float(InlineFloat::InvTwoPi) } },
            Inst { op, words: 2, fields: Fields::Sopc { src0: lit, src1: Operand::Sgpr(105) } },
        ],
        Format::Sopp => one(1, Fields::Sopp { simm16: 0xFFFE }),
        Format::Smem => vec![
            Inst {
                op,
                words: 2,
                fields: Fields::Smem(Smem { sdata: 99, sbase: 62, offset: -0x10_0000, soffset: Some(Operand::M0), glc: true, dlc: false }),
            },
            Inst {
                op,
                words: 2,
                fields: Fields::Smem(Smem { sdata: 1, sbase: 0, offset: 0xF_FFFF, soffset: None, glc: false, dlc: true }),
            },
        ],
        Format::Vop1 | Format::Vop2 | Format::Vopc => short_forms(op),
        Format::Vop3 => vop3_forms(op),
        Format::Vop3p => {
            let n = op.sources();
            let mut src = [None; 3];
            for (i, s) in SRCS.iter().take(n).enumerate() {
                src[i] = Some(*s);
            }
            let mut with_lit = src;
            with_lit[1] = Some(lit);
            [src, with_lit]
                .into_iter()
                .map(|src| {
                    valu(
                        op,
                        ValuEnc::Vop3p,
                        Valu { vdst: 254, src, neg_hi: 5, opsel: 3, opsel_hi: 6, clamp: true, neg: 2, ..Valu::default() },
                    )
                })
                .collect()
        }
        Format::Vintrp => one(1, Fields::Vintrp { vdst: 250, vsrc: 7, attr: 33, chan: 3 }),
        Format::Ds => vec![
            Inst {
                op,
                words: 2,
                fields: Fields::Ds(Ds { offset0: 0xFE, offset1: 0x01, gds: false, addr: 3, data0: 255, data1: 128, vdst: 64 }),
            },
            Inst { op, words: 2, fields: Fields::Ds(Ds { offset0: 0, offset1: 0xFF, gds: true, addr: 0, data0: 0, data1: 0, vdst: 255 }) },
        ],
        Format::Mubuf | Format::Mtbuf => {
            let typed = op.format() == Format::Mtbuf;
            let b = Buf {
                offset: 0xFFF,
                offen: true,
                idxen: false,
                glc: true,
                dlc: false,
                slc: true,
                tfe: false,
                lds: !typed,
                vaddr: 200,
                vdata: 17,
                srsrc: 124,
                soffset: Operand::Int(0),
                format: typed.then_some(0x7F),
            };
            let c = Buf {
                offset: 0,
                offen: false,
                idxen: true,
                glc: false,
                dlc: true,
                slc: false,
                tfe: true,
                lds: false,
                soffset: Operand::Sgpr(5),
                srsrc: 0,
                format: typed.then_some(1),
                ..b
            };
            vec![Inst { op, words: 2, fields: Fields::Buf(b) }, Inst { op, words: 2, fields: Fields::Buf(c) }]
        }
        Format::Mimg => {
            let m = Mimg {
                dmask: 0xB,
                dim: 7,
                unorm: true,
                glc: false,
                dlc: true,
                slc: true,
                r128: false,
                tfe: true,
                lwe: false,
                a16: true,
                d16: false,
                vaddr: vec![9],
                nsa: false,
                vdata: 250,
                srsrc: 124,
                ssamp: 8,
            };
            let nsa =
                Mimg { vaddr: vec![1, 20, 33, 4, 255, 6, 7, 8, 0], nsa: true, a16: false, d16: true, r128: true, glc: true, ..m.clone() };
            vec![Inst { op, words: 2, fields: Fields::Mimg(m) }, Inst { op, words: 4, fields: Fields::Mimg(nsa) }]
        }
        Format::Exp => {
            one(2, Fields::Exp(Exp { enable: 0xA, target: 63, compr: true, done: false, valid_mask: true, src: [1, 2, 254, 4] }))
        }
        Format::Flat | Format::Global | Format::Scratch => {
            let flat = op.format() == Format::Flat;
            let f = Flat {
                offset: if flat { 0x7FF } else { -0x800 },
                dlc: true,
                lds: false,
                glc: true,
                slc: false,
                addr: 2,
                data: 255,
                saddr: if flat { None } else { Some(Operand::Sgpr(100)) },
                vdst: 129,
            };
            let g = Flat { offset: if flat { 0 } else { 0x7FF }, dlc: false, lds: true, glc: false, slc: true, saddr: None, ..f };
            vec![Inst { op, words: 2, fields: Fields::Flat(f) }, Inst { op, words: 2, fields: Fields::Flat(g) }]
        }
    }
}

fn short_forms(op: Op) -> Vec<Inst> {
    let (enc, reads) = match op.format() {
        Format::Vop1 => (ValuEnc::Vop1, op.sources()),
        Format::Vop2 => (ValuEnc::Vop2, 2),
        _ => (ValuEnc::Vopc, 2),
    };
    let vdst = if enc == ValuEnc::Vopc { 0 } else { 255 };
    let src = |s0: Operand| {
        let mut src = [None; 3];
        if reads > 0 {
            src[0] = Some(s0);
        }
        if reads > 1 {
            src[1] = Some(Operand::Vgpr(254));
        }
        src
    };
    let mut out = vec![valu(op, enc, Valu { vdst, src: src(Operand::Sgpr(3)), k: op.has_k().then_some(0x3F80_0000), ..Valu::default() })];
    if reads > 0 {
        let k = op.has_k().then_some(7);
        out.push(valu(op, enc, Valu { vdst, src: src(Operand::Literal(7)), k, ..Valu::default() }));
    }
    if reads > 0 && !op.has_k() {
        let dpp = Dpp::Row { ctrl: 0x1FF, fetch_inactive: true, bound_ctrl: false, bank_mask: 0xA, row_mask: 0x5 };
        out.push(valu(
            op,
            enc,
            Valu { vdst, src: src(Operand::Vgpr(128)), dpp: Some(dpp), neg: 0b01, abs: 0b10 & ((1 << reads) - 1), ..Valu::default() },
        ));
        for fetch_inactive in [false, true] {
            let dpp = Dpp::Lanes { selectors: 0xFA_C688, fetch_inactive };
            out.push(valu(op, enc, Valu { vdst, src: src(Operand::Vgpr(1)), dpp: Some(dpp), ..Valu::default() }));
        }
        let sdwa = Sdwa { dst_sel: 5, dst_unused: 2, src0_sel: 3, src0_sext: true, src1_sel: 6, src1_sext: false };
        let mut v =
            Valu { vdst, src: src(Operand::Sgpr(40)), sdwa: Some(sdwa), neg: 0b10 & ((1 << reads) - 1), abs: 0b01, ..Valu::default() };
        if enc == ValuEnc::Vopc {
            v.sdwa = Some(Sdwa { dst_sel: 0, dst_unused: 0, ..sdwa });
            v.sdst = Some(Operand::Sgpr(20));
        } else {
            v.clamp = true;
            v.omod = 3;
        }
        if reads > 1 {
            v.src[1] = Some(Operand::Sgpr(9));
        }
        out.push(valu(op, enc, v));
    }
    out.extend(vop3_forms(op));
    out
}

fn vop3_forms(op: Op) -> Vec<Inst> {
    let n = op.sources();
    let mut src = [None; 3];
    for (i, s) in SRCS.iter().take(n).enumerate() {
        src[i] = Some(*s);
    }
    let (vdst, sdst) = match op.format() {
        Format::Vopc if op.name().starts_with("v_cmpx") => (106, Some(Operand::ExecLo)),
        Format::Vopc => (106, Some(Operand::VccLo)),
        _ => (200, None),
    };
    let mut v = Valu { vdst, sdst, src, clamp: true, omod: 2, neg: 0b101 & ((1 << n) - 1), ..Valu::default() };
    if op.vop3b() {
        v.sdst = Some(Operand::Sgpr(100));
    } else {
        v.abs = 0b011 & ((1 << n) - 1);
        v.opsel = 0b1010;
    }
    let mut forms = vec![valu(op, ValuEnc::Vop3, v.clone())];
    if n > 0 {
        let mut l = v;
        l.src[n - 1] = Some(Operand::Literal(0x8000_0001));
        forms.push(valu(op, ValuEnc::Vop3, l));
    }
    forms
}

#[test]
fn every_operation_round_trips_in_every_form() {
    let mut count = 0;
    for &op in Op::ALL {
        for inst in forms(op) {
            round_trip(&inst);
            count += 1;
        }
    }
    assert!(count > 3000, "{count} forms");
}

#[test]
fn the_tables_agree_with_each_other() {
    let mut names = std::collections::HashSet::new();
    for (i, &op) in Op::ALL.iter().enumerate() {
        assert_eq!(op as usize, i);
        assert!(names.insert(op.name()), "{} twice", op.name());
        assert_eq!(Op::lookup(op.format(), op.code()), Some(op), "{}", op.name());
        if let Some(code) = op.vop3_code() {
            assert_eq!(Op::lookup(Format::Vop3, code), Some(op), "{} at VOP3 {code:#x}", op.name());
        }
    }
    for f in Format::ALL {
        let t = f.table();
        assert!(t.windows(2).all(|w| w[0].0 < w[1].0), "{} is sorted and unique", f.label());
    }
    assert_eq!(Op::lookup(Format::Sopp, 1), Some(Op::SEndpgm));
    assert_eq!(Op::VAddF32.vop3_code(), Some(0x103));
    assert_eq!(Op::VMovB32.vop3_code(), Some(0x181));
    assert_eq!(Op::VFmacLegacyF32.code(), 6, "GFX10.3's name wins");
}

#[test]
fn every_source_code_is_an_operand_or_a_marker() {
    for code in 0..512u16 {
        match Operand::from_code(code, 0x55) {
            Some(o) => assert_eq!(o.code(), code),
            None => assert!(matches!(code, 209..=234 | 249 | 250), "{code}"),
        }
    }
    assert_eq!(Operand::from_code(193, 0), Some(Operand::Int(-1)));
    assert_eq!(Operand::from_code(208, 0), Some(Operand::Int(-16)));
    assert_eq!(Operand::from_code(255, 9), Some(Operand::Literal(9)));
    assert_eq!(Operand::scalar(125), Some(Operand::Null));
    assert_eq!(Operand::scalar(128), None);
}

/// Words written out by hand from the hardware's field tables.
#[test]
fn known_words_decode_to_their_instructions() {
    let one = |words: &[u32]| decode(words, 0).unwrap();
    assert_eq!(one(&[0xBF81_0000]).op, Op::SEndpgm);
    let mov = one(&[0xBE80_0301]);
    assert_eq!((mov.op, mov.fields), (Op::SMovB32, Fields::Sop1 { sdst: Operand::Sgpr(0), src0: Operand::Sgpr(1) }));
    let add = one(&[0x0600_0501]);
    assert_eq!(add.op, Op::VAddF32);
    let Fields::Valu(v) = add.fields else { panic!() };
    assert_eq!((v.vdst, v.src), (0, [Some(Operand::Vgpr(1)), Some(Operand::Vgpr(2)), None]));
    assert_eq!(one(&[0x7E00_0301]).op, Op::VMovB32);
    let cmp = one(&[0x7C02_0501]);
    assert_eq!(cmp.op, Op::VCmpLtF32);
    let Fields::Valu(v) = cmp.fields else { panic!() };
    assert_eq!(v.sdst, Some(Operand::VccLo));
    let load = one(&[0xF408_0001, 0xFA00_0010]);
    assert_eq!(load.op, Op::SLoadDwordx4);
    assert_eq!(load.fields, Fields::Smem(Smem { sdata: 0, sbase: 2, offset: 0x10, soffset: None, glc: false, dlc: false }));
    let exp = one(&[0xF800_180F, 0]);
    assert_eq!(exp.fields, Fields::Exp(Exp { enable: 0xF, target: 0, compr: false, done: true, valid_mask: true, src: [0; 4] }));
    let lit = one(&[0x7E00_02FF, 0x3F80_0000]);
    assert_eq!((lit.op, lit.words), (Op::VMovB32, 2));
    // Three sources, the third in the second word's top field.
    let pk = one(&[0xD55E_00FF, 0x040E_0501]);
    assert_eq!((pk.op, pk.words), (Op::VCvtPkU8F32, 2));
    let Fields::Valu(v) = &pk.fields else { panic!() };
    assert_eq!(v.src, [Some(Operand::Vgpr(1)), Some(Operand::Vgpr(2)), Some(Operand::Vgpr(3))]);
    assert_eq!(pk.encode(), vec![0xD55E_00FF, 0x040E_0501]);
    // A VOP3 CMPX writes EXEC, whatever its destination field holds.
    let cmpx = one(&[0xD498_0000, 0x0001_0300]);
    assert_eq!(cmpx.op, Op::VCmpxClassF32);
    let Fields::Valu(v) = &cmpx.fields else { panic!() };
    assert_eq!(v.sdst, Some(Operand::ExecLo));
    assert_eq!(cmpx.encode(), vec![0xD498_0000, 0x0001_0300]);
}

/// The console's compiler stores a hash in the fields of operand-free operations: its src0 code still sets the length.
#[test]
fn an_operand_free_operation_takes_the_dword_its_src0_code_asks_for() {
    for (src0, words) in [(0x01, 1), (0xFF, 2), (0xF9, 2), (0xFA, 2), (0xE9, 2), (0xEA, 2)] {
        let nop = decode(&[0x7E00_0000 | (0x55 << 17) | src0, 0xFFFF_FFFF], 0).unwrap();
        assert_eq!((nop.op, nop.words), (Op::VNop, words), "src0 {src0:#x}");
        let Fields::Valu(v) = nop.fields else { panic!() };
        assert_eq!((v.src, v.dpp, v.sdwa), ([None; 3], None, None), "src0 {src0:#x}");
    }
    let vop3 = decode(&[0xD580_0000, 0x0000_00FF, 0x1234_5678], 0).unwrap();
    assert_eq!((vop3.op, vop3.words), (Op::VNop, 3));
    let mut code = vec![0x7E00_00FF, 0xC000_0000];
    code.extend(Inst { op: Op::SEndpgm, words: 1, fields: Fields::Sopp { simm16: 0 } }.encode());
    let walked: Vec<(usize, bool)> = Decoder::new(&code).map(|(at, r)| (at, r.is_ok())).collect();
    assert_eq!(walked, [(0, true), (2, true)]);
}

#[test]
fn unknown_and_invalid_words_are_errors() {
    assert_eq!(decode(&[0xC000_0000], 0), Err(DecodeError::Encoding(0b11_0000)));
    assert_eq!(decode(&[0xBF80_0000 | (0x7F << 16)], 0), Err(DecodeError::Unknown(Format::Sopp, 0x7F)));
    assert_eq!(decode(&[0xDC00_C000, 0], 0), Err(DecodeError::Invalid(Format::Flat, "segment 3")));
    assert_eq!(decode(&[], 0), Err(DecodeError::Truncated));
    let reserved = 0x7E00_0000 | (1 << 9) | 220;
    assert!(matches!(decode(&[reserved], 0), Err(DecodeError::Invalid(Format::Vop1, _))));
}

#[test]
fn the_decoder_walks_a_program_and_steps_over_bad_words() {
    let mut code = vec![0x7E00_02FF, 0x3F80_0000, 0xC000_0000];
    code.extend(Inst { op: Op::SEndpgm, words: 1, fields: Fields::Sopp { simm16: 0 } }.encode());
    let walked: Vec<(usize, bool)> = Decoder::new(&code).map(|(at, r)| (at, r.is_ok())).collect();
    assert_eq!(walked, [(0, true), (2, false), (3, true)]);
}

/// Random words: decoding never panics, and what decodes writes back to words that decode the same.
#[test]
fn random_words_decode_stably() {
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x as u32
    };
    let mut ok = 0;
    for _ in 0..300_000 {
        let words = [next(), next(), next(), next(), next()];
        if let Ok(inst) = decode(&words, 0) {
            ok += 1;
            let again = inst.encode();
            assert_eq!(decode(&again, 0).as_ref(), Ok(&inst), "{inst} from {words:08x?}");
        }
    }
    assert!(ok > 100_000, "{ok}");
    for top in 0..64u32 {
        for op in 0..1024u32 {
            let _ = decode(&[(top << 26) | (op << 16), 0, 0, 0], 0);
            let _ = decode(&[(top << 26) | (op << 18) | 1, u32::MAX, 0, 0], 0);
        }
    }
}

#[test]
fn instructions_print_readably() {
    let i = decode(&[0x0600_0501], 0).unwrap();
    assert_eq!(i.to_string(), "v_add_f32 v0, v1, v2");
    let s = decode(&[0xBE80_0301], 0).unwrap();
    assert_eq!(s.to_string(), "s_mov_b32 s0, s1");
}

/// LLVM's GFX10 disassembler vectors (`vectors.txt`, scripts/extract_gfx10_vectors.py): each decodes to its mnemonic,
/// in exactly its words, and writes back to words that decode the same.
#[test]
fn llvm_vectors_decode_to_their_mnemonics() {
    let mut n = 0;
    for line in include_str!("vectors.txt").lines().filter(|l| !l.starts_with('#')) {
        let mut parts = line.split(' ');
        let name = parts.next().unwrap();
        let words: Vec<u32> = parts.map(|w| u32::from_str_radix(w, 16).unwrap()).collect();
        let inst = decode(&words, 0).unwrap_or_else(|e| panic!("{line}: {e}"));
        assert_eq!((inst.op.name(), usize::from(inst.words)), (name, words.len()), "{line}");
        assert_eq!(decode(&inst.encode(), 0).as_ref(), Ok(&inst), "{line}");
        n += 1;
    }
    assert!(n > 2000, "{n} vectors");
}
