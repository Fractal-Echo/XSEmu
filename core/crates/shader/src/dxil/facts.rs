//! Branch facts: in the blocks a conditional branch's one side alone reaches, its condition is known, and so are both
//! terms of an `and` known true, both terms of an `or` known false, and every integer comparison of the same two
//! values, the inverse and the swapped included. Uses there of what is known become constants, and the folding and
//! dead-code removal that follow drop what they guarded: a branch on a constant goes to its one side, and the blocks
//! nothing reaches any more are dropped.

use super::module::{BlockId, Body, InstId, Module, Op, Pred, Value};
use super::simplify::{children, operands_mut, resolve, successors};
use crate::hash::FxMap;

/// Inverse of an integer predicate, and the predicate with its operands swapped.
fn inverse_and_swapped(p: Pred) -> Option<(Pred, Pred)> {
    use Pred::*;
    Some(match p {
        IEq => (INe, IEq),
        INe => (IEq, INe),
        IUgt => (IUle, IUlt),
        IUge => (IUlt, IUle),
        IUlt => (IUge, IUgt),
        IUle => (IUgt, IUge),
        ISgt => (ISle, ISlt),
        ISge => (ISlt, ISle),
        ISlt => (ISge, ISgt),
        ISle => (ISgt, ISge),
        _ => return None,
    })
}

#[derive(Default)]
struct Known {
    values: FxMap<Value, bool>,
    compares: FxMap<(Pred, Value, Value), bool>,
    undo: Vec<Result<Value, (Pred, Value, Value)>>,
}

impl Known {
    fn assert(&mut self, body: &Body, map: &FxMap<InstId, Value>, cond: Value, truth: bool) {
        let mut work = vec![(resolve(map, cond), truth)];
        while let Some((v, truth)) = work.pop() {
            if matches!(v, Value::Const(_)) || self.values.contains_key(&v) {
                continue;
            }
            self.values.insert(v, truth);
            self.undo.push(Ok(v));
            let Value::Inst(id) = v else { continue };
            match body.insts[id.0 as usize].op {
                Op::Bin(super::module::BinOp::And, a, b, _) if truth => work.extend([(resolve(map, a), true), (resolve(map, b), true)]),
                Op::Bin(super::module::BinOp::Or, a, b, _) if !truth => work.extend([(resolve(map, a), false), (resolve(map, b), false)]),
                Op::Cmp(p, a, b) => {
                    let (a, b) = (resolve(map, a), resolve(map, b));
                    let mut all = vec![((p, a, b), truth)];
                    if let Some((inverse, swapped)) = inverse_and_swapped(p) {
                        let (inverse_swapped, _) = inverse_and_swapped(swapped).expect("an integer predicate");
                        all.extend([((inverse, a, b), !truth), ((swapped, b, a), truth), ((inverse_swapped, b, a), !truth)]);
                    }
                    for (key, truth) in all {
                        if let std::collections::hash_map::Entry::Vacant(e) = self.compares.entry(key) {
                            e.insert(truth);
                            self.undo.push(Err(key));
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn truth(&self, map: &FxMap<InstId, Value>, v: Value) -> Option<bool> {
        self.values.get(&resolve(map, v)).copied()
    }

    fn forget(&mut self, mark: usize) {
        for k in self.undo.drain(mark..) {
            match k {
                Ok(v) => self.values.remove(&v),
                Err(key) => self.compares.remove(&key),
            };
        }
    }
}

/// Puts the facts each block's branches give into its dominator subtree: uses of a known value become its constant,
/// and a known comparison is mapped to its constant in `map`. Whether anything changed.
pub(super) fn facts(m: &mut Module, body: &mut Body, idom: &[Option<usize>], rpo: &[usize], map: &mut FxMap<InstId, Value>) -> bool {
    let n = body.blocks.len();
    let mut preds = vec![Vec::new(); n];
    for &b in rpo {
        let last = *body.blocks[b].last().expect("a terminator");
        successors(&body.insts[last.0 as usize].op).iter().for_each(|s| preds[s.0 as usize].push(b));
    }
    let children = children(idom, rpo, n);
    let mut constants = None;
    let mut known = Known::default();
    let mut changed = false;
    let mut marks = Vec::new();
    let mut stack = vec![Some(0usize)];
    while let Some(step) = stack.pop() {
        let Some(b) = step else {
            known.forget(marks.pop().expect("entered"));
            continue;
        };
        marks.push(known.undo.len());
        if let [p] = preds[b][..] {
            let last = *body.blocks[p].last().expect("a terminator");
            if let Op::CondBr { cond, then, other } = body.insts[last.0 as usize].op
                && then != other
            {
                known.assert(body, map, cond, then.0 as usize == b);
            }
        }
        stack.push(None);
        stack.extend(children[b].iter().rev().map(|&c| Some(c)));
        if known.undo.is_empty() {
            continue;
        }
        let mut constant = |k: bool| {
            let (t, f) = *constants.get_or_insert_with(|| (m.i1(true), m.i1(false)));
            if k { t } else { f }
        };
        for i in 0..body.blocks[b].len() {
            let id = body.blocks[b][i];
            if map.contains_key(&id) {
                continue;
            }
            let op = &mut body.insts[id.0 as usize].op;
            if let Op::Cmp(p, a, c) = *op
                && let Some(&k) = known.compares.get(&(p, resolve(map, a), resolve(map, c)))
            {
                map.insert(id, constant(k));
                changed = true;
                continue;
            }
            if !matches!(op, Op::Phi(_)) {
                operands_mut(op, |v| {
                    if let Some(k) = known.truth(map, *v) {
                        *v = constant(k);
                        changed = true;
                    }
                });
            }
        }
        let last = *body.blocks[b].last().expect("a terminator");
        for s in successors(&body.insts[last.0 as usize].op) {
            for &id in &body.blocks[s.0 as usize] {
                let Op::Phi(incoming) = &mut body.insts[id.0 as usize].op else { break };
                for (v, _) in incoming.iter_mut().filter(|(_, from)| from.0 as usize == b) {
                    if let Some(k) = known.truth(map, *v) {
                        *v = constant(k);
                        changed = true;
                    }
                }
            }
        }
    }
    changed
}

/// Sends each conditional branch on a constant to its one side, then drops the blocks nothing reaches and their
/// phis' entries, numbering the rest again; whether any branch went.
pub(super) fn fold_branches(m: &Module, body: &mut Body, map: &FxMap<InstId, Value>) -> bool {
    let mut folded = false;
    for b in 0..body.blocks.len() {
        let last = *body.blocks[b].last().expect("a terminator");
        let Op::CondBr { cond, then, other } = body.insts[last.0 as usize].op else { continue };
        let Value::Const(c) = resolve(map, cond) else { continue };
        let super::module::Const::Int(_, k) = m.consts[c.0 as usize] else { continue };
        if then == other {
            continue;
        }
        let (to, gone) = if k != 0 { (then, other) } else { (other, then) };
        body.insts[last.0 as usize].op = Op::Br(to);
        drop_entries(body, gone.0 as usize, |from| from == b);
        folded = true;
    }
    if !folded {
        return false;
    }
    let n = body.blocks.len();
    let mut reached = vec![false; n];
    let mut stack = vec![0];
    while let Some(b) = stack.pop() {
        if !std::mem::replace(&mut reached[b], true) {
            let last = *body.blocks[b].last().expect("a terminator");
            stack.extend(successors(&body.insts[last.0 as usize].op).iter().map(|s| s.0 as usize));
        }
    }
    let mut number = vec![u32::MAX; n];
    for (kept, b) in (0..n).filter(|&b| reached[b]).enumerate() {
        number[b] = kept as u32;
        drop_entries(body, b, |from| !reached[from]);
    }
    let mut b = 0;
    body.blocks.retain(|_| {
        b += 1;
        reached[b - 1]
    });
    for &id in body.blocks.iter().flatten() {
        let renumber = |to: &mut BlockId| to.0 = number[to.0 as usize];
        match &mut body.insts[id.0 as usize].op {
            Op::Br(to) => renumber(to),
            Op::CondBr { then, other, .. } => {
                renumber(then);
                renumber(other);
            }
            Op::Switch { default, cases, .. } => {
                renumber(default);
                cases.iter_mut().for_each(|(_, to)| renumber(to));
            }
            Op::Phi(incoming) => incoming.iter_mut().for_each(|(_, from)| renumber(from)),
            _ => {}
        }
    }
    true
}

/// Drops the entries of block `b`'s phis whose block `gone` picks.
fn drop_entries(body: &mut Body, b: usize, gone: impl Fn(usize) -> bool) {
    for &id in &body.blocks[b] {
        let Op::Phi(incoming) = &mut body.insts[id.0 as usize].op else { break };
        incoming.retain(|(_, from)| !gone(from.0 as usize));
    }
}
