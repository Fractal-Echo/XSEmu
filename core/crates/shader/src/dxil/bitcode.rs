//! Writes a [`Module`] as LLVM 3.7 bitcode, the form DXIL's `DXIL` part carries. Value numbers follow the reader's
//! order: global variables, functions, the module's constants, then in each function its arguments and the
//! instructions that produce a value. Every constant is a module constant, so function blocks hold instructions only.

use super::bitstream::{Bits, signed};
use super::module::{Body, Const, FuncId, Md, Module, Op, Type, TypeId, Value};

mod block {
    pub const MODULE: u32 = 8;
    pub const PARAMATTR: u32 = 9;
    pub const PARAMATTR_GROUP: u32 = 10;
    pub const CONSTANTS: u32 = 11;
    pub const FUNCTION: u32 = 12;
    pub const VALUE_SYMTAB: u32 = 14;
    pub const METADATA: u32 = 15;
    pub const TYPE: u32 = 17;
}

const WIDTH: u32 = 3;
/// Bit 15 of a call's calling-convention operand: the function type follows.
const CALL_EXPLICIT_TYPE: u64 = 1 << 15;
/// Bit 6 of an alloca's alignment operand: the allocated type is given, not the pointer's.
const ALLOCA_EXPLICIT_TYPE: u64 = 1 << 6;

pub fn write(m: &Module) -> Vec<u8> {
    let mut b = Bits::new();
    b.enter(block::MODULE, WIDTH);
    b.record(1, &[1]);
    attributes(&mut b, m);
    types(&mut b, m);
    b.text(2, &[], super::module::TRIPLE);
    b.text(3, &[], super::module::DATALAYOUT);
    let globals = m.globals.len() as u64;
    let functions = m.functions.len() as u64;
    let consts_base = globals + functions;
    let id = |v: Value| -> u64 {
        match v {
            Value::Global(g) => g.0.into(),
            Value::Func(f) => globals + u64::from(f.0),
            Value::Const(c) => consts_base + u64::from(c.0),
            Value::Arg(_) | Value::Inst(_) => unreachable!("a local value at module level"),
        }
    };
    for g in &m.globals {
        let init = g.init.map_or(0, |c| id(Value::Const(c)) + 1);
        let linkage = if g.internal { 3 } else { 0 };
        let flags = u64::from(g.addrspace) << 2 | 2 | u64::from(g.constant);
        b.record(7, &[g.ty.0.into(), flags, init, linkage, log2_align(g.align), 0]);
    }
    for f in &m.functions {
        let proto = u64::from(f.body.is_none());
        let attrs = f.attrs.map_or(0, |a| u64::from(a.0) + 1);
        b.record(8, &[f.ty.0.into(), 0, proto, 0, attrs, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    }
    constants(&mut b, m, &id);
    metadata(&mut b, m, &id);
    b.enter(block::VALUE_SYMTAB, WIDTH);
    for (i, g) in m.globals.iter().enumerate() {
        b.text(1, &[i as u64], &g.name);
    }
    for (i, f) in m.functions.iter().enumerate() {
        b.text(1, &[globals + i as u64], &f.name);
    }
    b.exit();
    let locals_base = consts_base + m.consts.len() as u64;
    for (i, f) in m.functions.iter().enumerate() {
        if let Some(body) = &f.body {
            function(&mut b, m, FuncId(i as u32), body, locals_base, &id);
        }
    }
    b.exit();
    b.finish()
}

fn log2_align(align: u32) -> u64 {
    if align == 0 { 0 } else { u64::from(align.trailing_zeros()) + 1 }
}

fn attributes(b: &mut Bits, m: &Module) {
    if m.attrs.is_empty() {
        return;
    }
    b.enter(block::PARAMATTR_GROUP, WIDTH);
    for (i, set) in m.attrs.iter().enumerate() {
        let mut ops = vec![i as u64 + 1, 0xFFFF_FFFF];
        for &a in set {
            match a.string() {
                Some((name, value)) => {
                    ops.push(if value.is_some() { 4 } else { 3 });
                    ops.extend(name.bytes().map(u64::from));
                    ops.push(0);
                    if let Some(value) = value {
                        ops.extend(value.bytes().map(u64::from));
                        ops.push(0);
                    }
                }
                None => ops.extend([0, a as u64]),
            }
        }
        b.record(3, &ops);
    }
    b.exit();
    b.enter(block::PARAMATTR, WIDTH);
    for i in 0..m.attrs.len() {
        b.record(2, &[i as u64 + 1]);
    }
    b.exit();
}

fn types(b: &mut Bits, m: &Module) {
    b.enter(block::TYPE, WIDTH);
    b.record(1, &[m.types.len() as u64]);
    let id = |t: &TypeId| u64::from(t.0);
    for t in &m.types {
        match t {
            Type::Void => b.record(2, &[]),
            Type::Float => b.record(3, &[]),
            Type::Double => b.record(4, &[]),
            Type::Label => b.record(5, &[]),
            Type::Int(bits) => b.record(7, &[(*bits).into()]),
            Type::Pointer(to, space) => b.record(8, &[id(to), (*space).into()]),
            Type::Half => b.record(10, &[]),
            Type::Array(n, e) => b.record(11, &[*n, id(e)]),
            Type::Vector(n, e) => b.record(12, &[(*n).into(), id(e)]),
            Type::Metadata => b.record(16, &[]),
            Type::Struct(None, fields) => b.record(18, &[0].into_iter().chain(fields.iter().map(id)).collect::<Vec<_>>()),
            Type::Struct(Some(name), fields) => {
                b.text(19, &[], name);
                b.record(20, &[0].into_iter().chain(fields.iter().map(id)).collect::<Vec<_>>());
            }
            Type::Function(ret, params) => b.record(21, &[0, id(ret)].into_iter().chain(params.iter().map(id)).collect::<Vec<_>>()),
        }
    }
    b.exit();
}

fn constants(b: &mut Bits, m: &Module, id: &dyn Fn(Value) -> u64) {
    if m.consts.is_empty() {
        return;
    }
    b.enter(block::CONSTANTS, WIDTH);
    let mut current = None;
    for c in &m.consts {
        let ty = match c {
            Const::Int(t, _) | Const::Float(t, _) | Const::Null(t) | Const::Undef(t) | Const::Aggregate(t, _) => *t,
        };
        if current != Some(ty) {
            b.record(1, &[ty.0.into()]);
            current = Some(ty);
        }
        match c {
            Const::Null(_) => b.record(2, &[]),
            Const::Undef(_) => b.record(3, &[]),
            Const::Int(_, v) => b.record(4, &[signed(*v)]),
            Const::Float(_, bits) => b.record(6, &[*bits]),
            Const::Aggregate(_, elements) => {
                b.record(7, &elements.iter().map(|&e| id(Value::Const(e))).collect::<Vec<_>>());
            }
        }
    }
    b.exit();
}

fn metadata(b: &mut Bits, m: &Module, id: &dyn Fn(Value) -> u64) {
    if m.metadata.is_empty() && m.named.is_empty() {
        return;
    }
    b.enter(block::METADATA, WIDTH);
    for md in &m.metadata {
        match md {
            Md::Str(s) => b.text(1, &[], s),
            Md::Value(v) => b.record(2, &[m.value_type(None, *v).0.into(), id(*v)]),
            Md::Node(ops) => b.record(3, &ops.iter().map(|o| o.map_or(0, |n| u64::from(n.0) + 1)).collect::<Vec<_>>()),
        }
    }
    for (name, nodes) in &m.named {
        b.text(4, &[], name);
        b.record(10, &nodes.iter().map(|n| u64::from(n.0)).collect::<Vec<_>>());
    }
    b.exit();
}

/// One function's instructions. `local` numbers arguments and value-producing instructions from `base`.
fn function(b: &mut Bits, m: &Module, func: FuncId, body: &Body, base: u64, module_id: &dyn Fn(Value) -> u64) {
    let args = match m.type_of_id(m.function(func).ty) {
        Type::Function(_, params) => params.len() as u64,
        _ => 0,
    };
    let void = m.types.iter().position(|t| *t == Type::Void).map(|i| TypeId(i as u32));
    let mut inst_ids = vec![u64::MAX; body.insts.len()];
    let mut next = base + args;
    let order: Vec<_> = body.blocks.iter().flatten().copied().collect();
    for &i in &order {
        if Some(body.insts[i.0 as usize].ty) != void {
            inst_ids[i.0 as usize] = next;
            next += 1;
        }
    }
    let id = |v: Value| -> u64 {
        match v {
            Value::Arg(a) => base + u64::from(a),
            Value::Inst(i) => inst_ids[i.0 as usize],
            other => module_id(other),
        }
    };
    let ty_of = |v: Value| -> u64 { m.value_type(Some((func, body)), v).0.into() };

    b.enter(block::FUNCTION, WIDTH);
    b.record(1, &[body.blocks.len() as u64]);
    let mut cur = base + args;
    for &i in &order {
        let inst = &body.insts[i.0 as usize];
        let rel = |v: Value| -> u64 { u64::from((cur as u32).wrapping_sub(id(v) as u32)) };
        let mut ops: Vec<u64> = Vec::new();
        let with_type = |ops: &mut Vec<u64>, v: Value| {
            ops.push(rel(v));
            if id(v) >= cur {
                ops.push(ty_of(v));
            }
        };
        let code = match &inst.op {
            Op::Bin(op, a, c, flags) => {
                with_type(&mut ops, *a);
                ops.extend([rel(*c), *op as u64]);
                if *flags != 0 {
                    ops.push((*flags).into());
                }
                2
            }
            Op::Cast(op, v) => {
                with_type(&mut ops, *v);
                ops.extend([inst.ty.0.into(), *op as u64]);
                3
            }
            Op::Cmp(pred, a, c) => {
                with_type(&mut ops, *a);
                ops.extend([rel(*c), *pred as u64]);
                28
            }
            Op::Select { cond, then, other } => {
                with_type(&mut ops, *then);
                ops.push(rel(*other));
                with_type(&mut ops, *cond);
                29
            }
            Op::ExtractValue(agg, indices) => {
                with_type(&mut ops, *agg);
                ops.extend(indices.iter().map(|&i| u64::from(i)));
                26
            }
            Op::Call(f, args) => {
                ops.extend([0, CALL_EXPLICIT_TYPE, m.function(*f).ty.0.into()]);
                with_type(&mut ops, Value::Func(*f));
                ops.extend(args.iter().map(|&a| rel(a)));
                34
            }
            Op::Alloca { ty, count, align } => {
                ops.extend([ty.0.into(), ty_of(*count), id(*count), log2_align(*align) | ALLOCA_EXPLICIT_TYPE]);
                19
            }
            Op::Load { ptr, align } => {
                with_type(&mut ops, *ptr);
                ops.extend([inst.ty.0.into(), log2_align(*align), 0]);
                20
            }
            Op::Store { ptr, value, align } => {
                with_type(&mut ops, *ptr);
                with_type(&mut ops, *value);
                ops.extend([log2_align(*align), 0]);
                44
            }
            Op::Gep { inbounds, ptr, indices } => {
                let source = match m.type_of_id(m.value_type(Some((func, body)), *ptr)) {
                    Type::Pointer(to, _) => to.0,
                    _ => 0,
                };
                ops.extend([u64::from(*inbounds), source.into()]);
                with_type(&mut ops, *ptr);
                for &index in indices {
                    with_type(&mut ops, index);
                }
                43
            }
            Op::AtomicRmw { op, ptr, value } => {
                with_type(&mut ops, *ptr);
                ops.push(rel(*value));
                // Not volatile, sequentially consistent, across threads.
                ops.extend([*op as u64, 0, 6, 1]);
                38
            }
            Op::CmpXchg { ptr, cmp, new } => {
                with_type(&mut ops, *ptr);
                ops.extend([rel(*cmp), rel(*new)]);
                // Not volatile, sequentially consistent on success, across threads, sequentially consistent on failure,
                // strong.
                ops.extend([0, 6, 1, 6, 0]);
                46
            }
            Op::Phi(incoming) => {
                ops.push(inst.ty.0.into());
                for &(v, from) in incoming {
                    ops.push(signed(cur as i64 - id(v) as i64));
                    ops.push(from.0.into());
                }
                16
            }
            Op::Br(to) => {
                ops.push(to.0.into());
                11
            }
            Op::CondBr { cond, then, other } => {
                ops.extend([then.0.into(), other.0.into(), rel(*cond)]);
                11
            }
            Op::Switch { value, default, cases } => {
                ops.extend([ty_of(*value), rel(*value), default.0.into()]);
                for &(c, to) in cases {
                    ops.extend([id(Value::Const(c)), to.0.into()]);
                }
                12
            }
            Op::Ret(None) => 10,
            Op::Ret(Some(v)) => {
                with_type(&mut ops, *v);
                10
            }
            Op::Unreachable => 15,
        };
        b.record(code, &ops);
        if Some(inst.ty) != void {
            cur += 1;
        }
    }
    b.exit();
}
