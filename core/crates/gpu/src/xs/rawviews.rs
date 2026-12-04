//! The resources the Core makes behind placed raw views (`CreatePlacedRawShaderResourceViewX` and its UAV
//! form), which name title memory with no resource object and so have no lifetime of their own. One is made
//! per address and description, the first time a view names them. A texture view finds the newest texture
//! starting at its address (`AddressIndex::find`), so a texture made there before a newer one is out of the reach
//! of every view mirrored from then on: it is retired. A title streaming textures through a pool places one
//! texture after another at each slot's address; without this, each stayed for the device's life. Buffers are
//! found by any address they hold, so an older buffer stays reachable past a newer one's end and is kept.
//!
//! A retired texture goes in three steps. The descriptor sync after its retirement mirrors again every heap slot
//! that named it ([`RawViews::begin_sync`] then [`RawViews::stamp`]), and the stamp is what every queue had been
//! given by then. It is released once each queue has finished that work ([`RawViews::release`]). A loose
//! descriptor table holds the host resources it views itself, for the life of the lists that bound it.

use std::collections::HashMap;

/// A resource description's fields, packed.
pub type Desc = [u64; 6];

enum Stage<S> {
    /// Retired since the last descriptor sync began.
    Retired,
    /// Retired before the running sync began: its heap slots are being mirrored again.
    Syncing,
    /// Every heap slot is past it; released once the queues finish the work in the stamp.
    Waiting(S),
}

/// The resources behind placed raw views, and retired ones waiting for the GPU; `S` is a stamp of the
/// queues' submitted work.
pub struct RawViews<T, S> {
    /// The texture made for each address, with its description.
    textures: HashMap<u64, (Desc, T)>,
    buffers: HashMap<(u64, Desc), T>,
    retired: Vec<(Stage<S>, T)>,
}

impl<T, S> Default for RawViews<T, S> {
    fn default() -> Self {
        RawViews { textures: HashMap::new(), buffers: HashMap::new(), retired: Vec::new() }
    }
}

impl<T, S: Clone> RawViews<T, S> {
    /// Whether a resource for a view at `address` as `desc` describes is already made.
    pub fn holds(&self, address: u64, desc: &Desc, buffer: bool) -> bool {
        if buffer { self.buffers.contains_key(&(address, *desc)) } else { self.textures.get(&address).is_some_and(|(d, _)| d == desc) }
    }

    /// Keeps `value`, made for a view at `address` as `desc` describes. A texture retires the one made at
    /// `address` before it; true when one was.
    pub fn keep(&mut self, address: u64, desc: Desc, buffer: bool, value: T) -> bool {
        if buffer {
            self.buffers.insert((address, desc), value);
            return false;
        }
        let Some((_, old)) = self.textures.insert(address, (desc, value)) else { return false };
        self.retired.push((Stage::Retired, old));
        true
    }

    /// A descriptor sync begins: the textures retired so far have their heap slots mirrored again by it.
    pub fn begin_sync(&mut self) {
        for (stage, _) in &mut self.retired {
            if matches!(stage, Stage::Retired) {
                *stage = Stage::Syncing;
            }
        }
    }

    /// The sync is done: the textures it mirrored away from wait for the queues' work as of `now`.
    pub fn stamp(&mut self, now: S) {
        for (stage, _) in &mut self.retired {
            if matches!(stage, Stage::Syncing) {
                *stage = Stage::Waiting(now.clone());
            }
        }
    }

    /// The retired textures whose stamped work is `done`, taken out so they drop outside the caller's lock.
    pub fn release(&mut self, done: impl Fn(&S) -> bool) -> Vec<T> {
        let mut gone = Vec::new();
        let mut i = 0;
        while i < self.retired.len() {
            if matches!(&self.retired[i].0, Stage::Waiting(s) if done(s)) {
                gone.push(self.retired.swap_remove(i).1);
            } else {
                i += 1;
            }
        }
        gone
    }

    /// Resources made and still reachable, and retired ones not yet released.
    pub fn counts(&self) -> (usize, usize) {
        (self.textures.len() + self.buffers.len(), self.retired.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: Desc = [1, 0, 0, 0, 0, 0];
    const B: Desc = [2, 0, 0, 0, 0, 0];

    #[test]
    fn a_texture_at_an_address_another_took_is_released_once_a_sync_is_past_it_and_its_work_done() {
        let mut v = RawViews::<_, u64>::default();
        assert!(!v.keep(0x1000, A, false, "first"));
        assert!(v.holds(0x1000, &A, false));
        assert!(v.keep(0x1000, B, false, "second"));
        assert!(v.holds(0x1000, &B, false) && !v.holds(0x1000, &A, false));
        assert_eq!(v.counts(), (1, 1));
        assert!(v.release(|_| true).is_empty(), "no sync has mirrored its slots again yet");
        v.stamp(7);
        assert!(v.release(|_| true).is_empty(), "a stamp without a sync begun before it");
        v.begin_sync();
        v.stamp(7);
        assert!(v.release(|&s| s < 7).is_empty(), "the queues haven't finished the stamped work");
        assert_eq!(v.release(|&s| s <= 7), vec!["first"]);
        assert_eq!(v.counts(), (1, 0));
    }

    #[test]
    fn a_texture_retired_while_a_sync_runs_waits_for_the_next() {
        let mut v = RawViews::<_, u64>::default();
        v.keep(0x1000, A, false, 1);
        v.keep(0x1000, B, false, 2);
        v.begin_sync();
        v.keep(0x1000, A, false, 3);
        v.stamp(1);
        assert_eq!(v.release(|_| true), vec![1]);
        v.begin_sync();
        v.stamp(2);
        assert_eq!(v.release(|_| true), vec![2]);
        assert_eq!(v.counts(), (1, 0));
    }

    #[test]
    fn textures_at_other_addresses_stay() {
        let mut v = RawViews::<_, u64>::default();
        v.keep(0x1000, A, false, 1);
        v.keep(0x2000, A, false, 2);
        v.keep(0x3000, B, false, 3);
        v.begin_sync();
        v.stamp(0);
        assert!(v.release(|_| true).is_empty());
        assert_eq!(v.counts(), (3, 0));
    }

    #[test]
    fn buffers_at_one_address_are_all_kept() {
        let mut v = RawViews::<_, u64>::default();
        assert!(!v.keep(0x1000, A, true, 1));
        assert!(!v.keep(0x1000, B, true, 2));
        assert!(v.holds(0x1000, &A, true) && v.holds(0x1000, &B, true));
        assert!(!v.holds(0x1000, &A, false));
        assert_eq!(v.counts(), (2, 0));
    }
}
