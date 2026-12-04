//! The cleanup a function body gets before it is written: phis whose incoming values are all one value (or the phi
//! itself) are that value, an instruction that repeats one which dominates it is that one, and an instruction whose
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
fn repeats(m: &Module, body: &Body, idom: &[Option<usize>], rpo: &[usize], map: &mut FxMap<InstId, Value>) -> bool {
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

/// Cleans up `body` (see the module's note).
pub fn simplify(m: &Module, body: &mut Body) {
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
