//! Registers in SSA form while the blocks are translated in reverse post-order (Braun et al. 2013). A block is sealed
//! once all its predecessors are translated; a read in an unsealed block makes a phi whose edges are filled at sealing.
//! The prologue is a block of its own (the last index), the only predecessor that isn't a console block.

use super::{Ctx, SCC, Slot, VGPR};
use crate::dxil::Value;

impl Ctx<'_, '_> {
    /// The register's value at the current point.
    pub fn get(&mut self, slot: Slot) -> Value {
        if let Some((known, word)) = self.known
            && known == slot
        {
            return self.i32(word.into());
        }
        self.read(slot, self.cur)
    }

    pub fn set(&mut self, slot: Slot, v: Value) {
        let v = if slot < VGPR
            && slot != SCC
            && !matches!(v, Value::Const(_))
            && std::env::var("ABL_UNIFORM").is_ok_and(|x| x == "2")
            && self.b.type_of(v) == self.t.i32
        {
            self.op_call("dx.op.waveReadLaneFirst.i32", 118, self.t.i32, &[self.t.i32], super::NU, &[v])
        } else {
            v
        };
        if slot < VGPR
            && let Some(held) = &mut self.deferred
        {
            held.push((slot, v));
            return;
        }
        self.defs.insert((slot, self.cur), v);
    }

    fn slot_type(&self, slot: Slot) -> crate::dxil::TypeId {
        if slot == SCC || slot == super::pixel::VALID { self.t.i1 } else { self.t.i32 }
    }

    fn read(&mut self, slot: Slot, block: usize) -> Value {
        let mut chain = Vec::new();
        let mut at = block;
        let v = loop {
            if let Some(&v) = self.defs.get(&(slot, at)) {
                break v;
            }
            if !self.sealed[at] {
                let ty = self.slot_type(slot);
                let phi = self.b.phi_at(self.first[at], ty);
                self.incomplete[at].push((slot, phi));
                break phi;
            }
            match self.preds[at].len() {
                // A register the hardware doesn't set reads as zero: the validator refuses reads of undefined values.
                0 => break if slot == SCC { self.b.module.i1(false) } else { self.b.module.i32(0) },
                1 => {
                    chain.push(at);
                    at = self.preds[at][0];
                }
                _ => {
                    let ty = self.slot_type(slot);
                    let phi = self.b.phi_at(self.first[at], ty);
                    self.defs.insert((slot, at), phi);
                    self.fill(slot, phi, at);
                    break phi;
                }
            }
        };
        self.defs.entry((slot, at)).or_insert(v);
        for c in chain {
            self.defs.insert((slot, c), v);
        }
        v
    }

    fn fill(&mut self, slot: Slot, phi: Value, block: usize) {
        for i in 0..self.preds[block].len() {
            let pred = self.preds[block][i];
            let v = self.read(slot, pred);
            let from = self.exit[pred];
            self.b.add_incoming(phi, v, from);
        }
    }

    /// Seals every block whose predecessors are all translated.
    pub(super) fn seal_ready(&mut self) {
        for block in 0..self.sealed.len() {
            if !self.sealed[block] && self.preds[block].iter().all(|&p| self.filled[p]) {
                self.sealed[block] = true;
                for (slot, phi) in std::mem::take(&mut self.incomplete[block]) {
                    self.fill(slot, phi, block);
                }
            }
        }
    }
}
