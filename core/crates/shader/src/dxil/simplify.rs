//! The cleanup a function body gets before it is written: phis whose incoming values are all one value (or the phi
//! itself) are that value, an integer operation of constants is its constant (and the identities of 0, 1 and all ones
//! are their operand), an instruction that repeats one which dominates it is that one, and an instruction whose
//! value nothing uses and which has no effect is dropped. The translator writes each console instruction on its own,
//! so a value it needs again is made again, a register it reads at a join is a phi whether the paths changed it or not,
//! and a flag it sets is set whether anything reads it; the host compiler would remove all of these, but its time grows
//! with what it is given. Calls are repeated or dropped only where their function reads no memory (dropped where it
//! reads only memory too), never wave or quad operations, whose lanes depend on where they run.

use super::module::{Attr, BinOp, BlockId, Body, CastOp, FuncId, InstId, Module, Op, Pred, TypeId, Value};
use super::module::{Const, Md, Type};
use crate::hash::FxMap;

/// What an instruction's value is made of, for finding a repeat.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Key {
    Bin(BinOp, Value, Value, u8),
    Cast(CastOp, Value),
    Cmp(Pred, Value, Value),
    Select(Value, Value, Value),
    Extract(Value, Vec<u32>),
    Gep(bool, Value, Vec<Value>),
    Call(FuncId, Vec<Value>),
}

#[derive(Clone, Copy, PartialEq)]
enum Purity {
    /// Reads no memory: may be repeated or dropped.
    Pure,
    /// Reads memory only: may be dropped.
    ReadOnly,
    Effect,
}

fn purity(m: &Module, f: FuncId) -> Purity {
    let func = &m.functions[f.0 as usize];
    if func.name.starts_with("dx.op.wave") || func.name.starts_with("dx.op.quad") {
        return Purity::Effect;
    }
    let attrs = func.attrs.map_or(&[][..], |a| &m.attrs[a.0 as usize][..]);
    if attrs.contains(&Attr::ReadNone) {
        Purity::Pure
    } else if attrs.contains(&Attr::ReadOnly) {
        Purity::ReadOnly
    } else {
        Purity::Effect
    }
}

fn operands_mut(op: &mut Op, mut f: impl FnMut(&mut Value)) {
    match op {
        Op::Bin(_, a, b, _) | Op::Cmp(_, a, b) => {
            f(a);
            f(b);
        }
        Op::Cast(_, a) | Op::ExtractValue(a, _) | Op::Load { ptr: a, .. } | Op::Alloca { count: a, .. } => f(a),
        Op::Select { cond, then, other } => {
            f(cond);
            f(then);
            f(other);
        }
        Op::Call(_, args) => args.iter_mut().for_each(f),
        Op::Store { ptr, value, .. } | Op::AtomicRmw { ptr, value, .. } => {
            f(ptr);
            f(value);
        }
        Op::Gep { ptr, indices, .. } => {
            f(ptr);
            indices.iter_mut().for_each(f);
        }
        Op::CmpXchg { ptr, cmp, new } => {
            f(ptr);
            f(cmp);
            f(new);
        }
        Op::Phi(incoming) => incoming.iter_mut().for_each(|(v, _)| f(v)),
        Op::CondBr { cond: v, .. } | Op::Switch { value: v, .. } | Op::Ret(Some(v)) => f(v),
        Op::Br(_) | Op::Ret(None) | Op::Unreachable => {}
    }
}

fn successors(op: &Op) -> Vec<BlockId> {
    match op {
        Op::Br(to) => vec![*to],
        Op::CondBr { then, other, .. } => vec![*then, *other],
        Op::Switch { default, cases, .. } => std::iter::once(*default).chain(cases.iter().map(|c| c.1)).collect(),
        _ => Vec::new(),
    }
}

fn resolve(map: &FxMap<InstId, Value>, mut v: Value) -> Value {
    while let Value::Inst(id) = v {
        match map.get(&id) {
            Some(&to) => v = to,
            None => break,
        }
    }
    v
}

/// The immediate dominator of each block reachable from the entry (Cooper, Harvey and Kennedy), and the blocks in
/// reverse post-order.
fn dominators(body: &Body) -> (Vec<Option<usize>>, Vec<usize>) {
    let n = body.blocks.len();
    let succ: Vec<Vec<usize>> = body
        .blocks
        .iter()
        .map(|b| b.last().map_or(Vec::new(), |t| successors(&body.insts[t.0 as usize].op).iter().map(|b| b.0 as usize).collect()))
        .collect();
    let mut post = Vec::with_capacity(n);
    let mut seen = vec![false; n];
    let mut stack = vec![(0usize, 0usize)];
    seen[0] = true;
    while let Some((b, i)) = stack.last_mut() {
        if let Some(&s) = succ[*b].get(*i) {
            *i += 1;
            if !seen[s] {
                seen[s] = true;
                stack.push((s, 0));
            }
        } else {
            post.push(*b);
            stack.pop();
        }
    }
    let mut order = vec![usize::MAX; n];
    for (i, &b) in post.iter().enumerate() {
        order[b] = i;
    }
    let mut preds = vec![Vec::new(); n];
    for (b, s) in succ.iter().enumerate() {
        if seen[b] {
            s.iter().for_each(|&s| preds[s].push(b));
        }
    }
    let rpo: Vec<usize> = post.iter().rev().copied().collect();
    let mut idom: Vec<Option<usize>> = vec![None; n];
    idom[0] = Some(0);
    let mut changed = true;
    while changed {
        changed = false;
        for &b in rpo.iter().skip(1) {
            let mut new: Option<usize> = None;
            for &p in &preds[b] {
                if idom[p].is_none() {
                    continue;
                }
                new = Some(match new {
                    None => p,
                    Some(mut a) => {
                        let mut c = p;
                        while a != c {
                            while order[a] < order[c] {
                                a = idom[a].expect("processed");
                            }
                            while order[c] < order[a] {
                                c = idom[c].expect("processed");
                            }
                        }
                        a
                    }
                });
            }
            if new.is_some() && idom[b] != new {
                idom[b] = new;
                changed = true;
            }
        }
    }
    (idom, rpo)
}

/// Phis made trivial by `map`, added to it; whether any was.
fn trivial_phis(body: &Body, map: &mut FxMap<InstId, Value>) -> bool {
    let mut any = false;
    loop {
        let mut changed = false;
        for &id in body.blocks.iter().flatten() {
            if map.contains_key(&id) {
                continue;
            }
            let Op::Phi(incoming) = &body.insts[id.0 as usize].op else { continue };
            let mut same = None;
            let mut trivial = true;
            for &(v, _) in incoming {
                let v = resolve(map, v);
                if v == Value::Inst(id) || same == Some(v) {
                    continue;
                }
                if same.is_some() {
                    trivial = false;
                    break;
                }
                same = Some(v);
            }
            if trivial && let Some(v) = same {
                map.insert(id, v);
                changed = true;
            }
        }
        if !changed {
            return any;
        }
        any = true;
    }
}

/// Repeats of a dominating instruction, added to `map`; whether any was found.
fn repeats(m: &mut Module, body: &Body, idom: &[Option<usize>], rpo: &[usize], map: &mut FxMap<InstId, Value>) -> bool {
    let mut children = vec![Vec::new(); body.blocks.len()];
    for &b in rpo.iter().skip(1) {
        if let Some(d) = idom[b] {
            children[d].push(b);
        }
    }
    let mut table: FxMap<(Key, TypeId), InstId> = FxMap::default();
    let mut undo: Vec<(Key, TypeId)> = Vec::new();
    let mut any = false;
    // Each block's keys are taken out of the table once its dominator subtree is done.
    enum Step {
        Enter(usize),
        Leave,
    }
    let mut stack = vec![Step::Enter(0)];
    let mut marks = Vec::new();
    while let Some(step) = stack.pop() {
        let b = match step {
            Step::Leave => {
                let mark = marks.pop().expect("entered");
                for k in undo.drain(mark..) {
                    table.remove(&k);
                }
                continue;
            }
            Step::Enter(b) => b,
        };
        marks.push(undo.len());
        for &id in &body.blocks[b] {
            if map.contains_key(&id) {
                continue;
            }
            let inst = &body.insts[id.0 as usize];
            if let Some(v) = fold(m, &inst.op, inst.ty, |v| resolve(map, v)) {
                map.insert(id, v);
                any = true;
                continue;
            }
            let r = |v: Value| resolve(map, v);
            let key = match &inst.op {
                Op::Bin(op, a, b, flags) => Key::Bin(*op, r(*a), r(*b), *flags),
                Op::Cast(op, a) => Key::Cast(*op, r(*a)),
                Op::Cmp(p, a, b) => Key::Cmp(*p, r(*a), r(*b)),
                Op::Select { cond, then, other } => Key::Select(r(*cond), r(*then), r(*other)),
                Op::ExtractValue(a, at) => Key::Extract(r(*a), at.clone()),
                Op::Gep { inbounds, ptr, indices } => Key::Gep(*inbounds, r(*ptr), indices.iter().map(|&v| r(v)).collect()),
                Op::Call(f, args) if purity(m, *f) == Purity::Pure => Key::Call(*f, args.iter().map(|&v| r(v)).collect()),
                _ => continue,
            };
            let key = (key, inst.ty);
            match table.get(&key) {
                Some(&first) => {
                    map.insert(id, Value::Inst(first));
                    any = true;
                }
                None => {
                    table.insert(key.clone(), id);
                    undo.push(key);
                }
            }
        }
        stack.push(Step::Leave);
        for &c in children[b].iter().rev() {
            stack.push(Step::Enter(c));
        }
    }
    any
}

/// An integer constant's bits, and its width; none for anything else.
fn int(m: &Module, v: Value) -> Option<(u64, u32)> {
    let Value::Const(c) = v else { return None };
    let Const::Int(ty, value) = &m.consts[c.0 as usize] else { return None };
    let Type::Int(bits) = m.types[ty.0 as usize] else { return None };
    Some((*value as u64 & mask(bits), bits))
}

/// A floating constant as a double (exactly, from a float), and its width; none for anything else, or for a
/// subnormal one, which the shader's denormal mode may flush.
fn float(m: &Module, v: Value) -> Option<(f64, u32)> {
    let Value::Const(c) = v else { return None };
    let Const::Float(ty, bits) = &m.consts[c.0 as usize] else { return None };
    let x = match m.types[ty.0 as usize] {
        Type::Float => f64::from(f32::from_bits(*bits as u32)),
        Type::Double => f64::from_bits(*bits),
        _ => return None,
    };
    let subnormal = match m.types[ty.0 as usize] {
        Type::Float => (x as f32).is_subnormal(),
        _ => x.is_subnormal(),
    };
    (!subnormal).then_some((x, if matches!(m.types[ty.0 as usize], Type::Float) { 32 } else { 64 }))
}

/// The constant of float type `ty` (a float or a double) for `x`, where `x` is one exactly and neither subnormal nor
/// NaN.
fn float_const(m: &mut Module, ty: TypeId, x: f64) -> Option<Value> {
    let bits = match m.types[ty.0 as usize] {
        Type::Float => {
            let f = x as f32;
            if f.is_subnormal() || f.is_nan() || f64::from(f) != x && !x.is_nan() {
                return None;
            }
            u64::from(f.to_bits())
        }
        Type::Double if !x.is_subnormal() && !x.is_nan() => x.to_bits(),
        _ => return None,
    };
    Some(Value::Const(m.constant(Const::Float(ty, bits))))
}

fn width(m: &Module, ty: TypeId) -> Option<u32> {
    match m.types[ty.0 as usize] {
        Type::Int(bits) => Some(bits),
        Type::Half => Some(16),
        Type::Float => Some(32),
        Type::Double => Some(64),
        _ => None,
    }
}

fn mask(bits: u32) -> u64 {
    if bits >= 64 { u64::MAX } else { (1 << bits) - 1 }
}

fn signed(v: u64, bits: u32) -> i64 {
    let shift = 64 - bits.min(64);
    ((v << shift) as i64) >> shift
}

/// What `op` (of type `ty`, its operands through `r`) is where that is known without running it: an integer
/// operation, comparison or cast of constants, a select on a constant or between one value, and the identities of 0,
/// 1 and all ones. Nothing that could be poison is folded: flagged arithmetic, divisions and shifts past the width.
fn fold(m: &mut Module, op: &Op, ty: TypeId, r: impl Fn(Value) -> Value) -> Option<Value> {
    let constant = |m: &mut Module, v: u64, bits: u32| m.int_const(bits, signed(v & mask(bits), bits));
    match op {
        Op::Select { cond, then, other } => {
            let (then, other) = (r(*then), r(*other));
            if then == other {
                return Some(then);
            }
            let (c, _) = int(m, r(*cond))?;
            Some(if c != 0 { then } else { other })
        }
        Op::Bin(op, a, b, flags) => {
            let (a, b) = (r(*a), r(*b));
            let (ka, kb) = (int(m, a), int(m, b));
            if let (Some((x, bits)), Some((y, _))) = (ka, kb) {
                let v = match op {
                    _ if *flags != 0 => return None,
                    BinOp::Add => x.wrapping_add(y),
                    BinOp::Sub => x.wrapping_sub(y),
                    BinOp::Mul => x.wrapping_mul(y),
                    BinOp::And => x & y,
                    BinOp::Or => x | y,
                    BinOp::Xor => x ^ y,
                    BinOp::Shl if y < u64::from(bits) => x << y,
                    BinOp::LShr if y < u64::from(bits) => x >> y,
                    BinOp::AShr if y < u64::from(bits) => (signed(x, bits) >> y) as u64,
                    _ => return None,
                };
                return Some(constant(m, v, bits));
            }
            if let (Some((x, _)), Some((y, _)), 0) = (float(m, a), float(m, b), flags) {
                let exact = match (op, m.types[ty.0 as usize].clone()) {
                    (BinOp::Add, Type::Float) => f64::from(x as f32 + y as f32),
                    (BinOp::Sub, Type::Float) => f64::from(x as f32 - y as f32),
                    (BinOp::Mul, Type::Float) => f64::from(x as f32 * y as f32),
                    (BinOp::Add, Type::Double) => x + y,
                    (BinOp::Sub, Type::Double) => x - y,
                    (BinOp::Mul, Type::Double) => x * y,
                    _ => return None,
                };
                return float_const(m, ty, exact);
            }
            let all = |k: Option<(u64, u32)>| k.is_some_and(|(v, bits)| v == mask(bits));
            let zero = |k: Option<(u64, u32)>| k.is_some_and(|(v, _)| v == 0);
            let one = |k: Option<(u64, u32)>| k.is_some_and(|(v, _)| v == 1);
            match op {
                BinOp::Add | BinOp::Or | BinOp::Xor if zero(kb) => Some(a),
                BinOp::Add | BinOp::Or | BinOp::Xor if zero(ka) => Some(b),
                BinOp::Sub | BinOp::Shl | BinOp::LShr | BinOp::AShr if zero(kb) => Some(a),
                BinOp::And if all(kb) => Some(a),
                BinOp::And if all(ka) => Some(b),
                BinOp::And if zero(ka) || zero(kb) => Some(if zero(ka) { a } else { b }),
                BinOp::Or if all(ka) || all(kb) => Some(if all(ka) { a } else { b }),
                BinOp::Mul if one(kb) => Some(a),
                BinOp::Mul if one(ka) => Some(b),
                BinOp::And | BinOp::Or if a == b => Some(a),
                _ => None,
            }
        }
        Op::Cmp(p, a, b) => {
            let (a, b) = (r(*a), r(*b));
            let truth = match (int(m, a), int(m, b)) {
                (Some((x, bits)), Some((y, _))) => {
                    let (sx, sy) = (signed(x, bits), signed(y, bits));
                    match p {
                        Pred::IEq => x == y,
                        Pred::INe => x != y,
                        Pred::IUgt => x > y,
                        Pred::IUge => x >= y,
                        Pred::IUlt => x < y,
                        Pred::IUle => x <= y,
                        Pred::ISgt => sx > sy,
                        Pred::ISge => sx >= sy,
                        Pred::ISlt => sx < sy,
                        Pred::ISle => sx <= sy,
                        _ => return None,
                    }
                }
                _ if let (Some((x, _)), Some((y, _))) = (float(m, a), float(m, b)) => {
                    let unordered = x.is_nan() || y.is_nan();
                    let ordered = |t: bool| !unordered && t;
                    let either = |t: bool| unordered || t;
                    match p {
                        Pred::FFalse => false,
                        Pred::FOeq => ordered(x == y),
                        Pred::FOgt => ordered(x > y),
                        Pred::FOge => ordered(x >= y),
                        Pred::FOlt => ordered(x < y),
                        Pred::FOle => ordered(x <= y),
                        Pred::FOne => ordered(x != y),
                        Pred::FOrd => !unordered,
                        Pred::FUno => unordered,
                        Pred::FUeq => either(x == y),
                        Pred::FUgt => either(x > y),
                        Pred::FUge => either(x >= y),
                        Pred::FUlt => either(x < y),
                        Pred::FUle => either(x <= y),
                        Pred::FUne => either(x != y),
                        Pred::FTrue => true,
                        _ => return None,
                    }
                }
                _ if a == b && !matches!(a, Value::Const(_)) => match p {
                    Pred::IEq | Pred::IUge | Pred::IUle | Pred::ISge | Pred::ISle => true,
                    Pred::INe | Pred::IUgt | Pred::IUlt | Pred::ISgt | Pred::ISlt => false,
                    _ => return None,
                },
                _ => return None,
            };
            Some(m.i1(truth))
        }
        Op::Cast(CastOp::BitCast, a) => {
            let Value::Const(c) = r(*a) else { return None };
            let bits = match &m.consts[c.0 as usize] {
                Const::Int(_, v) => *v as u64,
                Const::Float(_, bits) => *bits,
                _ => return None,
            };
            let from = width(m, m.const_type(c))?;
            let to = width(m, ty)?;
            if from != to {
                return None;
            }
            let bits = bits & mask(to);
            Some(match m.types[ty.0 as usize] {
                Type::Int(_) => constant(m, bits, to),
                _ => Value::Const(m.constant(Const::Float(ty, bits))),
            })
        }
        Op::Cast(op @ (CastOp::UIToFP | CastOp::SIToFP), a) => {
            let (x, from) = int(m, r(*a))?;
            let exact = match (op, m.types[ty.0 as usize].clone()) {
                (CastOp::UIToFP, Type::Float) => f64::from(x as f32),
                (CastOp::SIToFP, Type::Float) => f64::from(signed(x, from) as f32),
                (CastOp::UIToFP, Type::Double) => x as f64,
                (CastOp::SIToFP, Type::Double) => signed(x, from) as f64,
                _ => return None,
            };
            float_const(m, ty, exact)
        }
        Op::Cast(op, a) => {
            let (x, from) = int(m, r(*a))?;
            let Type::Int(to) = m.types[ty.0 as usize] else { return None };
            let v = match op {
                CastOp::Trunc | CastOp::ZExt => x,
                CastOp::SExt => signed(x, from) as u64,
                _ => return None,
            };
            Some(constant(m, v, to))
        }
        _ => None,
    }
}

/// Cleans up `body` (see the module's note).
pub fn simplify(m: &mut Module, body: &mut Body) {
    let (idom, rpo) = dominators(body);
    let mut map = FxMap::default();
    let mut rounds = 0;
    loop {
        let phis = trivial_phis(body, &mut map);
        let repeated = repeats(m, body, &idom, &rpo, &mut map);
        rounds += 1;
        if !(phis || repeated) || rounds == 4 {
            break;
        }
    }
    let reachable: Vec<bool> = (0..body.blocks.len()).map(|b| b == 0 || idom[b].is_some()).collect();
    for b in 0..body.blocks.len() {
        for i in 0..body.blocks[b].len() {
            let id = body.blocks[b][i];
            operands_mut(&mut body.insts[id.0 as usize].op, |v| *v = resolve(&map, *v));
        }
    }
    let mut live = vec![false; body.insts.len()];
    let mut work = Vec::new();
    for (b, block) in body.blocks.iter().enumerate() {
        for &id in block {
            if map.contains_key(&id) {
                continue;
            }
            let root = match &body.insts[id.0 as usize].op {
                Op::Call(f, _) => purity(m, *f) == Purity::Effect,
                Op::Store { .. } | Op::AtomicRmw { .. } | Op::CmpXchg { .. } | Op::Alloca { .. } => true,
                op => op.is_terminator() || !reachable[b],
            };
            if root {
                live[id.0 as usize] = true;
                work.push(id);
            }
        }
    }
    while let Some(id) = work.pop() {
        let mut op = body.insts[id.0 as usize].op.clone();
        operands_mut(&mut op, |v| {
            if let Value::Inst(u) = *v
                && !live[u.0 as usize]
            {
                live[u.0 as usize] = true;
                work.push(u);
            }
        });
    }
    for block in &mut body.blocks {
        block.retain(|id| live[id.0 as usize]);
    }
}

/// Drops the functions declared without a body and the global variables that nothing calls or names any more,
/// numbering the rest again.
pub fn drop_unused_declarations(m: &mut Module) {
    let mut used_f = vec![false; m.functions.len()];
    let mut used_g = vec![false; m.globals.len()];
    let mut mark = |v: Value| match v {
        Value::Func(f) => used_f[f.0 as usize] = true,
        Value::Global(g) => used_g[g.0 as usize] = true,
        _ => {}
    };
    for md in &m.metadata {
        if let Md::Value(v) = md {
            mark(*v);
        }
    }
    for f in &m.functions {
        let Some(body) = &f.body else { continue };
        for &id in body.blocks.iter().flatten() {
            let mut op = body.insts[id.0 as usize].op.clone();
            if let Op::Call(callee, _) = op {
                mark(Value::Func(callee));
            }
            operands_mut(&mut op, |v| mark(*v));
        }
    }
    for (i, f) in m.functions.iter().enumerate() {
        used_f[i] |= f.body.is_some();
    }
    if used_f.iter().chain(&used_g).all(|&u| u) {
        return;
    }
    let numbered = |used: &[bool]| {
        let mut kept = 0;
        used.iter()
            .map(|&u| {
                kept += u32::from(u);
                kept.wrapping_sub(1)
            })
            .collect::<Vec<u32>>()
    };
    let (to_f, to_g) = (numbered(&used_f), numbered(&used_g));
    let remap = |v: &mut Value| match v {
        Value::Func(f) if used_f[f.0 as usize] => f.0 = to_f[f.0 as usize],
        Value::Global(g) if used_g[g.0 as usize] => g.0 = to_g[g.0 as usize],
        _ => {}
    };
    let mut i = 0;
    m.functions.retain(|_| {
        i += 1;
        used_f[i - 1]
    });
    let mut i = 0;
    m.globals.retain(|_| {
        i += 1;
        used_g[i - 1]
    });
    for f in &mut m.functions {
        let Some(body) = &mut f.body else { continue };
        for inst in &mut body.insts {
            if let Op::Call(callee, _) = &mut inst.op
                && used_f[callee.0 as usize]
            {
                callee.0 = to_f[callee.0 as usize];
            }
            operands_mut(&mut inst.op, remap);
        }
    }
    for md in &mut m.metadata {
        if let Md::Value(v) = md {
            remap(v);
        }
    }
    m.md_ids = m.metadata.iter().enumerate().map(|(i, md)| (md.clone(), super::module::MdId(i as u32))).collect();
    m.function_ids = m.functions.iter().enumerate().map(|(i, f)| (f.name.clone(), FuncId(i as u32))).collect();
}

impl Module {
    /// Whether an instruction written in a body has a value or an operand of type `ty`.
    pub fn uses_type(&self, ty: &Type) -> bool {
        let Some(&ty) = self.type_ids.get(ty) else { return false };
        self.functions.iter().enumerate().any(|(f, func)| {
            let Some(body) = &func.body else { return false };
            body.blocks.iter().flatten().any(|&id| {
                let inst = &body.insts[id.0 as usize];
                let mut found = inst.ty == ty;
                let mut op = inst.op.clone();
                operands_mut(&mut op, |v| {
                    found |= !matches!(v, Value::Func(_)) && self.value_type(Some((FuncId(f as u32), body)), *v) == ty
                });
                found
            })
        })
    }

    /// Whether a body uses the double-precision operations past the basic ones: conversions between doubles and
    /// integers, and fused multiply-adds.
    pub fn uses_double_extensions(&self) -> bool {
        let Some(&double) = self.type_ids.get(&Type::Double) else { return false };
        self.functions.iter().enumerate().any(|(f, func)| {
            let Some(body) = &func.body else { return false };
            body.blocks.iter().flatten().any(|&id| {
                let inst = &body.insts[id.0 as usize];
                match &inst.op {
                    Op::Cast(CastOp::SIToFP | CastOp::UIToFP, _) => inst.ty == double,
                    Op::Cast(CastOp::FPToSI | CastOp::FPToUI, a) => self.value_type(Some((FuncId(f as u32), body)), *a) == double,
                    Op::Call(callee, _) => self.functions[callee.0 as usize].name == "dx.op.tertiary.f64",
                    _ => false,
                }
            })
        })
    }

    /// Whether a body clamps a sample's level from derivatives (`Sample`, `SampleBias`, `SampleGrad` or `SampleCmp` with a
    /// clamp operand that isn't undefined), which the validator counts as a tiled-resources feature.
    pub fn clamps_sample_levels(&self) -> bool {
        self.functions.iter().any(|func| {
            let Some(body) = &func.body else { return false };
            body.blocks.iter().flatten().any(|&id| {
                let Op::Call(f, args) = &body.insts[id.0 as usize].op else { return false };
                let name = self.functions[f.0 as usize].name.as_str();
                let clamps = matches!(name, "dx.op.sample.f32" | "dx.op.sampleBias.f32" | "dx.op.sampleGrad.f32" | "dx.op.sampleCmp.f32");
                clamps && !matches!(args.last(), Some(Value::Const(c)) if matches!(self.consts[c.0 as usize], Const::Undef(_)))
            })
        })
    }

    /// Whether a body loads through a typed write view of more than one component, the use that needs the host's
    /// typed loads of additional formats: a `textureLoad` or `bufferLoad` of a handle annotated as such a view.
    pub fn loads_multicomponent_write_views(&self) -> bool {
        self.functions.iter().any(|func| {
            let Some(body) = &func.body else { return false };
            let call = |v: Value| match v {
                Value::Inst(id) => match &body.insts[id.0 as usize].op {
                    Op::Call(f, args) => Some((self.functions[f.0 as usize].name.as_str(), args)),
                    _ => None,
                },
                _ => None,
            };
            body.blocks.iter().flatten().any(|&id| {
                let Some((name, args)) = call(Value::Inst(id)) else { return false };
                if !(name.starts_with("dx.op.textureLoad") || name.starts_with("dx.op.bufferLoad")) {
                    return false;
                }
                let Some(("dx.op.annotateHandle", annotate)) = args.get(1).and_then(|&h| call(h)) else { return false };
                let Some(Value::Const(props)) = annotate.get(2) else { return false };
                let Const::Aggregate(_, words) = &self.consts[props.0 as usize] else { return false };
                let word = |i: usize| match words.get(i).map(|w| &self.consts[w.0 as usize]) {
                    Some(Const::Int(_, v)) => *v,
                    _ => 0,
                };
                word(0) & 1 << 12 != 0 && (word(1) >> 8) & 0xFF > 1
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::module::{Attr, BinOp, Builder, FuncId, Module, Op, Pred, Type, Value};

    struct Fixture {
        m: Module,
        thread_id: FuncId,
        store: FuncId,
    }

    /// A module with `threadId` (reads nothing) for an opaque value and a store (an effect) to keep values used.
    fn fixture() -> Fixture {
        let mut m = Module::new();
        let (void, i32_ty) = (m.void(), m.int(32));
        let thread_id = m.declare("dx.op.threadId.i32", i32_ty, &[i32_ty, i32_ty], &[Attr::NoUnwind, Attr::ReadNone]);
        let store = m.declare("test.store", void, &[i32_ty, i32_ty, i32_ty, i32_ty], &[Attr::NoUnwind]);
        Fixture { m, thread_id, store }
    }

    fn opaque(b: &mut Builder<'_>, f: FuncId) -> Value {
        let args = vec![b.module.i32(93), b.module.i32(0)];
        b.call(f, args)
    }

    /// The body's instructions, in block order.
    fn ops(m: &Module, f: FuncId) -> Vec<Op> {
        let body = m.functions[f.0 as usize].body.as_ref().expect("a body");
        body.blocks.iter().flatten().map(|i| body.insts[i.0 as usize].op.clone()).collect()
    }

    /// The arguments of the store, found by name: dropping declarations numbers functions again.
    fn stored(m: &Module, ops: &[Op]) -> Vec<Value> {
        let store = m.function_ids["test.store"];
        ops.iter().find_map(|op| matches!(op, Op::Call(f, _) if *f == store).then(|| op.clone())).map_or_else(Vec::new, |op| match op {
            Op::Call(_, args) => args,
            _ => unreachable!(),
        })
    }

    #[test]
    fn trivial_phis_go_and_repeats_merge_only_where_one_dominates_the_other() {
        let Fixture { mut m, thread_id, store } = fixture();
        let i32_ty = m.int(32);
        let void = m.void();
        let mut b = m.define("main", void, &[], &[]);
        let (a, other, join) = (b.new_block(), b.new_block(), b.new_block());
        let x = opaque(&mut b, thread_id);
        let zero = b.module.i32(0);
        let c = b.cmp(Pred::IEq, x, zero);
        b.cond_br(c, a, other);
        let one = b.module.i32(1);
        b.at(a);
        let ya = b.bin(BinOp::Add, x, one);
        b.br(join);
        b.at(other);
        let yb = b.bin(BinOp::Add, x, one);
        b.br(join);
        b.at(join);
        let p = b.phi(i32_ty, vec![(x, a), (x, other)]);
        let q = b.phi(i32_ty, vec![(ya, a), (yb, other)]);
        let z = b.bin(BinOp::Add, x, one);
        let w = b.bin(BinOp::Add, x, one);
        b.call(store, vec![p, q, z, w]);
        b.ret(None);
        let main = b.finish();
        let ops = ops(&m, main);
        assert_eq!(ops.iter().filter(|op| matches!(op, Op::Phi(_))).count(), 1, "the phi of two values stays");
        assert_eq!(ops.iter().filter(|op| matches!(op, Op::Bin(BinOp::Add, ..))).count(), 3, "sibling adds stay apart");
        let args = stored(&m, &ops);
        assert_eq!(args[0], x, "the phi of one value is that value");
        assert_eq!(args[3], args[2], "the add the join repeats is the join's first");
        assert_ne!(args[2], ya);
    }

    #[test]
    fn a_loop_phi_of_one_value_and_itself_is_that_value() {
        let Fixture { mut m, thread_id, store } = fixture();
        let i32_ty = m.int(32);
        let void = m.void();
        let mut b = m.define("main", void, &[], &[]);
        let entry = b.current();
        let (head, exit) = (b.new_block(), b.new_block());
        let x = opaque(&mut b, thread_id);
        b.br(head);
        b.at(head);
        let p = b.phi(i32_ty, vec![(x, entry)]);
        b.add_incoming(p, p, head);
        let n = b.bin(BinOp::Add, p, x);
        let zero = b.module.i32(0);
        let c = b.cmp(Pred::IEq, n, zero);
        b.cond_br(c, head, exit);
        b.at(exit);
        b.call(store, vec![p, n, x, x]);
        b.ret(None);
        let main = b.finish();
        let ops = ops(&m, main);
        assert!(!ops.iter().any(|op| matches!(op, Op::Phi(_))));
        assert_eq!(stored(&m, &ops)[0], x);
    }

    #[test]
    fn calls_merge_only_where_they_read_nothing_and_are_not_wave_operations() {
        let Fixture { mut m, thread_id, store } = fixture();
        let i32_ty = m.int(32);
        let load = m.declare("test.load", i32_ty, &[i32_ty], &[Attr::NoUnwind, Attr::ReadOnly]);
        let wave = m.declare("dx.op.waveReadLaneFirst.i32", i32_ty, &[i32_ty, i32_ty], &[Attr::NoUnwind, Attr::ReadNone]);
        let unused = m.declare("test.unused", i32_ty, &[i32_ty], &[Attr::NoUnwind, Attr::ReadNone]);
        let void = m.void();
        let mut b = m.define("main", void, &[], &[]);
        let (x, x2) = (opaque(&mut b, thread_id), opaque(&mut b, thread_id));
        let (l1, l2) = (b.call(load, vec![x]), b.call(load, vec![x]));
        b.call(load, vec![x2]);
        b.call(unused, vec![x]);
        let op = b.module.i32(118);
        let (w1, w2) = (b.call(wave, vec![op, x]), b.call(wave, vec![op, x]));
        let s1 = b.bin(BinOp::Add, l1, l2);
        let s2 = b.bin(BinOp::Add, w1, w2);
        b.call(store, vec![x, x2, s1, s2]);
        b.ret(None);
        let main = b.finish();
        let ops = ops(&m, main);
        let calls = |name: &str| ops.iter().filter(|op| matches!(op, Op::Call(f, _) if m.functions[f.0 as usize].name == name)).count();
        assert_eq!(calls("dx.op.threadId.i32"), 1, "a call that reads nothing merges");
        assert_eq!(calls("test.load"), 2, "reads stay apart, and the unused one goes");
        assert_eq!(calls("dx.op.waveReadLaneFirst.i32"), 2, "wave operations stay apart");
        assert!(m.functions.iter().all(|f| f.name != "test.unused"), "a declaration nothing calls goes");
        assert_eq!(m.functions[main.0 as usize].name, "main", "the function's id follows the numbering");
        assert!(ops.iter().all(|op| !matches!(op, Op::Call(f, _) if f.0 as usize >= m.functions.len())));
    }

    #[test]
    fn the_types_used_are_the_live_instructions_types() {
        for live in [false, true] {
            let Fixture { mut m, thread_id, store } = fixture();
            let i64_ty = m.int(64);
            let i32_ty = m.int(32);
            let void = m.void();
            let mut b = m.define("main", void, &[], &[]);
            let x = opaque(&mut b, thread_id);
            let wide = b.cast(super::super::module::CastOp::ZExt, x, i64_ty);
            let back = b.cast(super::super::module::CastOp::Trunc, wide, i32_ty);
            let kept = if live { back } else { x };
            b.call(store, vec![kept, x, x, x]);
            b.ret(None);
            b.finish();
            assert_eq!(m.uses_type(&Type::Int(64)), live);
        }
    }

    #[test]
    fn integer_operations_of_constants_fold_and_poison_does_not() {
        let Fixture { mut m, thread_id, store } = fixture();
        let void = m.void();
        let mut b = m.define("main", void, &[], &[]);
        let x = opaque(&mut b, thread_id);
        let (k12, k4, k40, k0, all) = (b.module.i32(12), b.module.i32(4), b.module.i32(40), b.module.i32(0), b.module.i32(-1));
        let shifted = b.bin(BinOp::LShr, k12, k4);
        let index = b.bin(BinOp::Add, shifted, k0);
        let is = b.cmp(Pred::INe, index, k0);
        let picked = b.select(is, k40, x);
        let kept = b.bin(BinOp::And, picked, all);
        let past = b.bin(BinOp::Shl, k4, k40);
        let flagged = b.push(Op::Bin(BinOp::Add, k12, k4, 1), b.type_of(k12));
        b.call(store, vec![kept, past, flagged, index]);
        b.ret(None);
        let main = b.finish();
        let ops = ops(&m, main);
        let args = stored(&m, &ops);
        assert_eq!(args[0], x, "12 >> 4 is 0, so the select picks x, and x & -1 is x");
        assert_eq!(args[3], m.i32(0));
        assert!(matches!(args[1], Value::Inst(_)), "a shift past the width stays");
        assert!(matches!(args[2], Value::Inst(_)), "flagged arithmetic stays");
        assert!(!ops.iter().any(|op| matches!(op, Op::Cmp(..) | Op::Select { .. })));
    }

    #[test]
    fn float_casts_and_arithmetic_of_constants_fold_where_exact_and_not_subnormal() {
        use super::super::module::CastOp;
        let Fixture { mut m, thread_id, store } = fixture();
        let (void, f32_ty, i32_ty) = (m.void(), m.float(), m.int(32));
        let mut b = m.define("main", void, &[], &[]);
        let x = opaque(&mut b, thread_id);
        let (k0, k3) = (b.module.i32(0), b.module.i32(3));
        let zero = b.cast(CastOp::UIToFP, k0, f32_ty);
        let scale = b.module.f32(1.0 / 16_777_216.0);
        let scaled = b.bin(BinOp::Mul, zero, scale);
        let bits = b.cast(CastOp::BitCast, scaled, i32_ty);
        let three = b.cast(CastOp::SIToFP, k3, f32_ty);
        let tiny = b.module.f32(f32::MIN_POSITIVE);
        let half = b.module.f32(0.5);
        let subnormal = b.bin(BinOp::Mul, tiny, half);
        let sub_bits = b.cast(CastOp::BitCast, subnormal, i32_ty);
        let three_bits = b.cast(CastOp::BitCast, three, i32_ty);
        b.call(store, vec![bits, three_bits, sub_bits, x]);
        b.ret(None);
        let main = b.finish();
        let ops = ops(&m, main);
        let args = stored(&m, &ops);
        assert_eq!(args[0], m.i32(0), "0 as a float, scaled, is 0");
        assert_eq!(args[1], m.i32(3.0f32.to_bits().into()));
        assert!(matches!(args[2], Value::Inst(_)), "a subnormal result stays, for the shader's denormal mode");
    }
}
