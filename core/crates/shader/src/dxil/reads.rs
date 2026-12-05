//! Which calls read a resource, and whether the program can write what they read. A read through a constant buffer,
//! a read-only view or a sampler (the user data, the bindings and the host's directory and remap tables among them)
//! reads what the dispatch never changes, as does a read through a write view in a program that writes no resource:
//! such a read is a function of its operands alone, so a repeat anywhere it dominates is the same value, and one made
//! exactly once on every path may be made earlier, where its operands are, since DXIL's resource reads are bounded and
//! never fault. Any other resource read is the same value only until something with an effect runs. A handle that
//! isn't made in the body by a known call is taken as a write view's.

use super::module::{Body, Const, FuncId, InstId, Module, Op, Type, TypeId, Value};
use super::simplify::{Purity, purity, resolve, successors};
use crate::hash::FxMap;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Read {
    /// Of what the dispatch never writes.
    Fixed,
    /// Of what the program may write.
    Written,
}

pub(super) struct Reads {
    handle: Option<TypeId>,
    writes: bool,
}

impl Reads {
    pub(super) fn new(m: &Module, body: &Body) -> Reads {
        let handle = m.types.iter().position(|t| matches!(t, Type::Struct(Some(n), _) if n == "dx.types.Handle")).map(|i| TypeId(i as u32));
        let mut reads = Reads { handle, writes: false };
        reads.writes = body.blocks.iter().flatten().any(|&id| match &body.insts[id.0 as usize].op {
            Op::Call(f, args) => purity(m, *f) == Purity::Effect && args.iter().any(|&v| reads.is_handle(body, v)),
            _ => false,
        });
        reads
    }

    fn is_handle(&self, body: &Body, v: Value) -> bool {
        matches!(v, Value::Inst(id) if Some(body.insts[id.0 as usize].ty) == self.handle)
    }

    /// What `op` reads, if it reads a resource.
    pub(super) fn of(&self, m: &Module, body: &Body, op: &Op) -> Option<Read> {
        let Op::Call(f, args) = op else { return None };
        if purity(m, *f) != Purity::ReadOnly {
            return None;
        }
        let mut handles = args.iter().filter(|&&v| self.is_handle(body, v)).peekable();
        handles.peek()?;
        let derivatives = matches!(op_name(m, *f), "sample" | "sampleBias" | "sampleCmp" | "sampleCmpBias" | "calculateLOD");
        let written = handles.any(|&h| writable(m, body, h)) && self.writes;
        Some(if written || derivatives { Read::Written } else { Read::Fixed })
    }

    /// Moves each fixed buffer or texel load that runs exactly once on every path to the earliest block that does
    /// where its operands are, before that block's terminator; whether any moved.
    pub(super) fn hoist(&self, m: &Module, body: &mut Body, idom: &[Option<usize>], map: &FxMap<InstId, Value>) -> bool {
        let once = once(body, idom);
        let mut block_of = vec![usize::MAX; body.insts.len()];
        for (b, block) in body.blocks.iter().enumerate() {
            block.iter().for_each(|id| block_of[id.0 as usize] = b);
        }
        let mut moved = false;
        for b in (0..body.blocks.len()).filter(|&b| once[b]) {
            let mut i = 0;
            while i < body.blocks[b].len() {
                let id = body.blocks[b][i];
                i += 1;
                let op = &body.insts[id.0 as usize].op;
                let Op::Call(f, args) = op else { continue };
                let load = matches!(op_name(m, *f), "cbufferLoadLegacy" | "cbufferLoad" | "rawBufferLoad" | "bufferLoad" | "textureLoad");
                if !load || map.contains_key(&id) || self.of(m, body, op) != Some(Read::Fixed) {
                    continue;
                }
                let defs: Vec<usize> = args
                    .iter()
                    .filter_map(|&v| if let Value::Inst(d) = resolve(map, v) { Some(block_of[d.0 as usize]) } else { None })
                    .collect();
                if defs.contains(&usize::MAX) {
                    continue;
                }
                let (mut at, mut to) = (b, b);
                while !defs.contains(&at) && at != 0 {
                    at = idom[at].expect("reachable");
                    if once[at] {
                        to = at;
                    }
                }
                if to != b {
                    i -= 1;
                    body.blocks[b].remove(i);
                    let end = body.blocks[to].len() - 1;
                    body.blocks[to].insert(end, id);
                    block_of[id.0 as usize] = to;
                    moved = true;
                }
            }
        }
        moved
    }
}

/// The middle of a `dx.op` function's name: `rawBufferLoad` of `dx.op.rawBufferLoad.i32`.
fn op_name(m: &Module, f: FuncId) -> &str {
    m.functions[f.0 as usize].name.strip_prefix("dx.op.").map_or("", |n| n.split('.').next().unwrap_or(""))
}

/// Whether handle `h` may be a write view's.
fn writable(m: &Module, body: &Body, h: Value) -> bool {
    let Value::Inst(id) = h else { return true };
    let Op::Call(f, args) = &body.insts[id.0 as usize].op else { return true };
    let word = |v: Option<&Value>, at: Option<usize>| {
        let Some(Value::Const(c)) = v else { return None };
        let c = match (&m.consts[c.0 as usize], at) {
            (Const::Aggregate(_, words), Some(i)) => *words.get(i)?,
            (_, None) => *c,
            _ => return None,
        };
        if let Const::Int(_, v) = m.consts[c.0 as usize] { Some(v) } else { None }
    };
    match op_name(m, *f) {
        "annotateHandle" => word(args.get(2), Some(0)).is_none_or(|w| w & 1 << 12 != 0),
        "createHandle" => !matches!(word(args.get(1), None), Some(0 | 2 | 3)),
        _ => true,
    }
}

/// The blocks that run exactly once on every path from the entry to a return: each dominates every block that
/// leaves the function and lies on no cycle.
fn once(body: &Body, idom: &[Option<usize>]) -> Vec<bool> {
    let n = body.blocks.len();
    let succ: Vec<Vec<usize>> = (0..n)
        .map(|b| {
            body.blocks[b].last().map_or(Vec::new(), |t| successors(&body.insts[t.0 as usize].op).iter().map(|s| s.0 as usize).collect())
        })
        .collect();
    let dominates = |a: usize, mut b: usize| loop {
        if a == b {
            return true;
        }
        match idom[b] {
            Some(d) if d != b => b = d,
            _ => return false,
        }
    };
    let mut once = vec![false; n];
    let mut at = None;
    for b in (0..n).filter(|&b| idom[b].is_some() && succ[b].is_empty()) {
        let mut a = at.unwrap_or(b);
        while !dominates(a, b) {
            a = idom[a].expect("reachable");
        }
        at = Some(a);
    }
    while let Some(b) = at {
        once[b] = true;
        at = idom[b].filter(|&d| d != b);
    }
    let mut preds = vec![Vec::new(); n];
    for (b, s) in succ.iter().enumerate().filter(|(b, _)| idom[*b].is_some()) {
        s.iter().for_each(|&s| preds[s].push(b));
    }
    let (mut seen, mut edge) = (vec![0; n], 0);
    for (u, s) in succ.iter().enumerate().filter(|(u, _)| idom[*u].is_some()) {
        for &h in s.iter().filter(|&&h| dominates(h, u)) {
            once[h] = false;
            edge += 1;
            let mut stack = vec![u];
            while let Some(x) = stack.pop() {
                if x == h || seen[x] == edge {
                    continue;
                }
                seen[x] = edge;
                once[x] = false;
                stack.extend(&preds[x]);
            }
        }
    }
    once
}
