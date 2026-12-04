//! The resources the Core makes behind placed raw views (`CreatePlacedRawShaderResourceViewX` and its UAV
//! form), which name title memory with no resource object and so have no lifetime of their own. One is made
//! per address and description, the first time a view names them. A texture view finds the newest texture
//! starting at its address (`AddressIndex::find`), so a texture made there before a newer one is out of every
//! view's reach: it is retired, and released [`KEEP_PRESENTS`] presents later, once GPU work recorded through
//! descriptors that named it is done. A title streaming textures through a pool places one texture after
//! another at each slot's address; without this, each stayed for the device's life. Buffers are found by any
//! address they hold, so an older buffer stays reachable past a newer one's end and is kept.

use std::collections::{HashMap, VecDeque};

/// Presents a retired resource outlives its retirement by.
pub const KEEP_PRESENTS: u64 = 3;

/// A resource description's bytes.
pub type Desc = [u64; 7];

/// The resources behind placed raw views, and the retired ones waiting for the GPU.
pub struct RawViews<T> {
    /// The texture made for each address, with its description.
    textures: HashMap<u64, (Desc, T)>,
    buffers: HashMap<(u64, Desc), T>,
    /// Retired textures, with the present count at their retirement, oldest first.
    retired: VecDeque<(u64, T)>,
}

impl<T> Default for RawViews<T> {
    fn default() -> Self {
        RawViews { textures: HashMap::new(), buffers: HashMap::new(), retired: VecDeque::new() }
    }
}

impl<T> RawViews<T> {
    /// Whether a resource for a view at `address` as `desc` describes is already made.
    pub fn holds(&self, address: u64, desc: &Desc, buffer: bool) -> bool {
        if buffer { self.buffers.contains_key(&(address, *desc)) } else { self.textures.get(&address).is_some_and(|(d, _)| d == desc) }
    }

    /// Keeps `value`, made for a view at `address` as `desc` describes. A texture retires the one made at
    /// `address` before it, at present count `presents`.
    pub fn keep(&mut self, address: u64, desc: Desc, buffer: bool, value: T, presents: u64) {
        if buffer {
            self.buffers.insert((address, desc), value);
        } else if let Some((_, old)) = self.textures.insert(address, (desc, value)) {
            self.retired.push_back((presents, old));
        }
    }

    /// The retired resources whose retirement is [`KEEP_PRESENTS`] presents behind `presents`, taken out
    /// so they drop outside the caller's lock.
    pub fn release(&mut self, presents: u64) -> Vec<T> {
        let mut gone = Vec::new();
        while self.retired.front().is_some_and(|&(at, _)| presents >= at + KEEP_PRESENTS) {
            gone.extend(self.retired.pop_front().map(|(_, v)| v));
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

    const A: Desc = [1, 0, 0, 0, 0, 0, 0];
    const B: Desc = [2, 0, 0, 0, 0, 0, 0];

    #[test]
    fn a_texture_at_an_address_another_took_is_retired_then_released_after_the_presents() {
        let mut v = RawViews::default();
        v.keep(0x1000, A, false, "first", 10);
        assert!(v.holds(0x1000, &A, false));
        v.keep(0x1000, B, false, "second", 10);
        assert!(v.holds(0x1000, &B, false));
        assert!(!v.holds(0x1000, &A, false));
        assert_eq!(v.counts(), (1, 1));
        assert!(v.release(10 + KEEP_PRESENTS - 1).is_empty());
        assert_eq!(v.release(10 + KEEP_PRESENTS), vec!["first"]);
        assert_eq!(v.counts(), (1, 0));
    }

    #[test]
    fn textures_at_other_addresses_stay() {
        let mut v = RawViews::default();
        v.keep(0x1000, A, false, 1, 0);
        v.keep(0x2000, A, false, 2, 0);
        v.keep(0x3000, B, false, 3, 0);
        assert_eq!(v.counts(), (3, 0));
        assert!(v.release(100).is_empty());
    }

    #[test]
    fn buffers_at_one_address_are_all_kept() {
        let mut v = RawViews::default();
        v.keep(0x1000, A, true, 1, 0);
        v.keep(0x1000, B, true, 2, 0);
        assert!(v.holds(0x1000, &A, true) && v.holds(0x1000, &B, true));
        assert!(!v.holds(0x1000, &A, false));
        assert_eq!(v.counts(), (2, 0));
    }

    #[test]
    fn release_goes_oldest_first_and_stops_at_the_first_too_new() {
        let mut v = RawViews::default();
        v.keep(0x1000, A, false, 1, 0);
        v.keep(0x1000, B, false, 2, 0);
        v.keep(0x1000, A, false, 3, 5);
        assert_eq!(v.counts(), (1, 2));
        assert_eq!(v.release(KEEP_PRESENTS), vec![1]);
        assert_eq!(v.release(5 + KEEP_PRESENTS), vec![2]);
        assert_eq!(v.counts(), (1, 0));
    }
}
