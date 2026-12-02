//! Small buffers of ours in the card's memory packed into shared ones
//! (`VICTORY_SMALL_PACK`, on unless `0`; `0` makes each a buffer of its
//! own, as before).
//!
//! Two kinds of buffer we make on the card hold a few hundred bytes each,
//! yet a committed buffer takes 64 KiB of the card's memory whatever its
//! width: the hashes of a title buffer's card copy (16 bytes for each 64 KiB
//! piece, [`crate::shadow::card_hash_bytes`], made when a shader is first
//! declared to write the copy) and a host list's indirect-work budget in
//! the card's memory (`HostList::card_budget`: 20 bytes used of a 256-byte
//! budget). Run 81's census counted 3,202 of the first (200 MB) and 980 of
//! the second (61 MB) in gameplay. With the switch each is a slot of a
//! 2 MiB buffer of its kind ([`SLAB`]), the slot the smallest power of two
//! from 256 bytes up that holds it ([`class_of`]): the same 3,202 hashes
//! (921 MB of copies, so a few hundred kilobytes of hashes) and 980 budgets
//! fit in a few such buffers. Hashes over 16 KiB (those of a copy of
//! 64 MiB or more, which use a quarter of their 64 KiB or more) are a
//! buffer of their own, as before, and so is anything when a shared buffer
//! cannot be made.
//!
//! Shaders reach both through their address in a root view, which for a
//! slot is the shared buffer's plus the slot's offset ([`Small::gpu`],
//! worked out once), and the two copies that name the budget's buffer take
//! its offset too ([`Small::offset`]). The UAV barriers around both are
//! global ones. The hashes are never moved between states by a barrier of
//! ours: a compare's root view promotes their buffer from common and it
//! decays back when the submission ends, so they share as they are. A
//! budget is moved by its own list, from common to the copy destination
//! (its zeroing), to unordered access (the clamps), to the copy source (its
//! notes) and back to common. Every list begins and ends with it in common
//! (with `VICTORY_CLOSE_LEAN` a packed one still goes back to common), host
//! lists run one after the other on the one direct queue, and every buffer
//! decays to common when a submission ends, so a list that moves the shared
//! buffer finds it where every other list left it, and its own slot is all
//! it writes. The two kinds never share a buffer, so no budget's barrier
//! names a buffer a compare has promoted.
//!
//! A slot goes back when its owner goes, behind the submissions running
//! then ([`retire`]), and is taken again before a new buffer is made, the
//! first shared buffer's slots before the next one's so that the later ones
//! empty. A shared buffer whose slots are all back is let go once its kind
//! and size keep [`SPARE`] empty ones already. A slot taken again holds
//! what its last owner left: the hashes are written whole when a copy's are
//! made, before anything compares them, and a list zeroes its budget before
//! each recording's first clamp.
//!
//! Why no list names a slot after it is given back, with the relay too
//! (ZOR-753's device losses, checked 2026-12-02): a slot's owner is what
//! the lists name it through. A copy's hashes are named only by our own
//! lists of the submission that sends and compares it, recorded after the
//! submission took its number (`STARTED`) and holding the copy until it
//! has landed; a budget only by its own host list, which a submission takes
//! from the title's list and keeps until it has landed, and which is let go
//! only once what was recorded in it has run or was never sent. [`retire`] then keys the
//! slot to the submissions begun and queued and waits [`bury_lag`] more,
//! later than the pool of scratch buffers the budgets came from before. A
//! buffer is let go only with every slot back. Nothing writes past a slot:
//! the compare writes 16 bytes at each piece's number, and the pieces of a
//! copy never pass [`crate::shadow::card_hash_bytes`] of its card side
//! (`shadow`'s `small_pack_hash_slot_holds_every_piece_of_its_copy`).
//!
//! The work on the hot paths is what it was: a budget's address is read
//! for every clamp, now a stored number; slots are taken and given back
//! under a lock only when a copy first has shader writes declared and when
//! a host list is made or let go.

use std::sync::Mutex;

use super::*;

/// The smallest slot, and the alignment of every slot: a root view of a raw
/// buffer needs 4 bytes, and 256 keeps a slot from sharing a line of the
/// card's cache with another's.
pub(crate) const LEAST: u64 = 256;

/// The biggest slot: above it a buffer of its own wastes less than a
/// quarter of its 64 KiB.
pub(crate) const MOST: u64 = 16 << 10;

/// The bytes of one shared buffer.
pub(crate) const SLAB: u64 = 2 << 20;

/// The slot sizes, 256 bytes to 16 KiB.
const CLASSES: usize = (MOST.trailing_zeros() - LEAST.trailing_zeros() + 1) as usize;

/// The empty shared buffers each kind keeps for each slot size, so that a
/// copy or a list coming and going does not make and free one each time.
const SPARE: usize = 1;

/// Whether small buffers on the card are slots of shared ones (`VICTORY_SMALL_PACK=0`:
/// each a buffer of its own, as before).
pub(crate) fn on() -> bool {
    crate::toggled!("VICTORY_SMALL_PACK")
}

/// The slot size that holds `bytes`, as its place in [`Slabs`]'s classes:
/// the smallest power of two from [`LEAST`] up. None above [`MOST`].
fn class_of(bytes: u64) -> Option<usize> {
    (bytes <= MOST).then(|| (bytes.max(LEAST).next_power_of_two().trailing_zeros() - LEAST.trailing_zeros()) as usize)
}

/// The bytes of a slot of `class`.
fn slot_of(class: usize) -> u64 {
    LEAST << class
}

/// A shared buffer: its free slots (taken from the end, the first slot
/// first) and how many are taken.
struct Slab<B> {
    buffer: B,
    free: Vec<u32>,
    held: u32,
}

/// The shared buffers of one kind, for each slot size; a buffer let go
/// leaves its place empty for the next one made, so that slots name their
/// buffer by its place.
struct Slabs<B> {
    classes: [Vec<Option<Slab<B>>>; CLASSES],
}

impl<B: Clone> Slabs<B> {
    const fn new() -> Self {
        Slabs {
            classes: [const { Vec::new() }; CLASSES],
        }
    }

    /// A free slot of `class` (the buffer's place, the slot's offset, the
    /// buffer), from the first buffer that has one, or from a buffer made
    /// with `make` if none has.
    fn take(&mut self, class: usize, make: impl FnOnce() -> Option<B>) -> Option<(u32, u64, B)> {
        let slot = slot_of(class);
        let slabs = &mut self.classes[class];
        let at = match slabs.iter().position(|s| s.as_ref().is_some_and(|s| !s.free.is_empty())) {
            Some(at) => at,
            None => {
                let slab = Slab {
                    buffer: make()?,
                    free: (0..(SLAB / slot) as u32).rev().collect(),
                    held: 0,
                };
                match slabs.iter().position(Option::is_none) {
                    Some(at) => {
                        slabs[at] = Some(slab);
                        at
                    }
                    None => {
                        slabs.push(Some(slab));
                        slabs.len() - 1
                    }
                }
            }
        };
        let slab = slabs[at].as_mut()?;
        let k = slab.free.pop()?;
        slab.held += 1;
        Some((at as u32, u64::from(k) * slot, slab.buffer.clone()))
    }

    /// The slot at `offset` of buffer `at` is free again; the buffer, if
    /// it is empty now and its class keeps [`SPARE`] empty ones besides,
    /// to be let go.
    fn give(&mut self, class: usize, at: u32, offset: u64) -> Option<B> {
        let slabs = &mut self.classes[class];
        let slab = slabs.get_mut(at as usize)?.as_mut()?;
        slab.free.push((offset / slot_of(class)) as u32);
        slab.held -= 1;
        if slab.held > 0 || slabs.iter().filter(|s| s.as_ref().is_some_and(|s| s.held == 0)).count() <= SPARE {
            return None;
        }
        let gone = slabs[at as usize].take().map(|s| s.buffer);
        while slabs.last().is_some_and(Option::is_none) {
            slabs.pop();
        }
        gone
    }
}

/// The slot of a shared buffer that holds an address ([`Slabs::slot_at`]).
#[derive(Debug, PartialEq, Eq)]
struct SlotAt {
    /// The slot size, the buffer's place, the slot's number and its offset.
    bytes: u64,
    at: usize,
    slot: u32,
    offset: u64,
    /// Whether the slot is taken (a slot given back behind running
    /// submissions is taken until they finish), and how many of the buffer's
    /// are, of how many.
    taken: bool,
    held: u32,
    slots: u32,
}

impl<B> Slabs<B> {
    /// The slot holding `va`, with `base` the first address of a buffer.
    fn slot_at(&self, va: u64, base: impl Fn(&B) -> u64) -> Option<SlotAt> {
        for (class, slabs) in self.classes.iter().enumerate() {
            let bytes = slot_of(class);
            for (at, slab) in slabs.iter().enumerate() {
                let Some(slab) = slab else { continue };
                let start = base(&slab.buffer);
                if va < start || va - start >= SLAB {
                    continue;
                }
                let slot = ((va - start) / bytes) as u32;
                return Some(SlotAt {
                    bytes,
                    at,
                    slot,
                    offset: u64::from(slot) * bytes,
                    taken: !slab.free.contains(&slot),
                    held: slab.held,
                    slots: (SLAB / bytes) as u32,
                });
            }
        }
        None
    }
}

/// For device-removed reports: the slot of a shared buffer that holds host
/// GPU address `va`, if one does, and whether it is taken; a fault in a slot
/// given back is a read or write of a buffer let go. Empty when no shared
/// buffer holds it. (A slot is found among the shared buffers alive now; one
/// let go is in the device-removed data's freed allocations by its name.)
pub(crate) fn near(va: u64) -> String {
    for kind in [Kind::Hashes, Kind::Budgets] {
        let Ok(slabs) = kind.slabs().try_lock() else {
            return format!("; the {} were busy and not looked through", kind.name());
        };
        // SAFETY: a live buffer.
        if let Some(s) = slabs.slot_at(va, |b| unsafe { b.GetGPUVirtualAddress() }) {
            return format!(
                "; in {} {}, slot {} of {} bytes at {:#x} ({}), {} of its {} slots taken",
                kind.name(),
                s.at,
                s.slot,
                s.bytes,
                s.offset,
                if s.taken { "taken" } else { "FREE: given back" },
                s.held,
                s.slots
            );
        }
    }
    String::new()
}

/// What a packed buffer is for. The kinds never share a buffer (see the
/// module's notes on states).
#[derive(Clone, Copy)]
pub(crate) enum Kind {
    /// [`crate::shadow`]'s hashes of a card copy's pieces.
    Hashes,
    /// A host list's indirect-work budget in the card's memory.
    Budgets,
}

static HASHES: Mutex<Slabs<ID3D12Resource>> = Mutex::new(Slabs::new());
static BUDGETS: Mutex<Slabs<ID3D12Resource>> = Mutex::new(Slabs::new());

impl Kind {
    fn slabs(self) -> &'static Mutex<Slabs<ID3D12Resource>> {
        match self {
            Kind::Hashes => &HASHES,
            Kind::Budgets => &BUDGETS,
        }
    }

    /// The shared buffers' name, as the memory census lists them.
    fn name(self) -> &'static str {
        match self {
            Kind::Hashes => "packed small card buffers (hashes of title buffers' pieces)",
            Kind::Budgets => "packed small card buffers (indirect budgets)",
        }
    }
}

/// A small buffer in the card's memory: one of its own, or a slot of a
/// shared one.
pub(crate) enum Small {
    Own(ID3D12Resource),
    Packed(Slot),
}

impl Small {
    /// The buffer that holds it (for a slot, the shared one).
    pub(crate) fn buffer(&self) -> &ID3D12Resource {
        match self {
            Small::Own(buffer) => buffer,
            Small::Packed(slot) => &slot.buffer,
        }
    }

    /// Where in [`Small::buffer`] it lies.
    pub(crate) fn offset(&self) -> u64 {
        match self {
            Small::Own(_) => 0,
            Small::Packed(slot) => slot.offset,
        }
    }

    /// Its GPU virtual address.
    pub(crate) fn gpu(&self) -> u64 {
        match self {
            // SAFETY: a live buffer.
            Small::Own(buffer) => unsafe { buffer.GetGPUVirtualAddress() },
            Small::Packed(slot) => slot.gpu,
        }
    }
}

/// A slot of a shared buffer, given back when dropped, behind the
/// submissions running then.
pub(crate) struct Slot {
    buffer: ID3D12Resource,
    gpu: u64,
    offset: u64,
    kind: Kind,
    class: u8,
    at: u32,
}

impl Drop for Slot {
    fn drop(&mut self) {
        retire(Free {
            kind: self.kind,
            class: self.class,
            at: self.at,
            offset: self.offset,
        });
    }
}

/// Gives a slot back when dropped ([`retire`] drops it once the submissions
/// that may still use it have finished).
struct Free {
    kind: Kind,
    class: u8,
    at: u32,
    offset: u64,
}

impl Drop for Free {
    fn drop(&mut self) {
        let gone = self.kind.slabs().lock().unwrap_or_else(|e| e.into_inner()).give(usize::from(self.class), self.at, self.offset);
        drop(gone);
    }
}

/// A slot of `bytes` (at most [`MOST`]) of a shared buffer of `kind`, if
/// [`on`] and one can be had.
pub(crate) fn take(kind: Kind, bytes: u64) -> Option<Small> {
    if !on() {
        return None;
    }
    let class = class_of(bytes)?;
    let host = host()?;
    let (at, offset, buffer) = kind.slabs().lock().unwrap_or_else(|e| e.into_inner()).take(class, || {
        let made = host.uav_buffer_now(SLAB)?;
        name(&made, || kind.name().into());
        Some(made)
    })?;
    // SAFETY: a live buffer.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() } + offset;
    Some(Small::Packed(Slot {
        buffer,
        gpu,
        offset,
        kind,
        class: class as u8,
        at,
    }))
}

#[cfg(test)]
mod tests {
    use super::{CLASSES, LEAST, MOST, SLAB, SPARE, SlotAt, Slabs, class_of, slot_of};

    #[test]
    fn dred_release_a_fault_address_is_found_in_its_packed_slot() {
        let mut slabs = Slabs::<u64>::new();
        let mut next = 0x10_0000_0000u64;
        let mut make = || {
            next += 0x100_0000;
            Some(next)
        };
        let class = class_of(256).unwrap();
        let (at, first, base) = slabs.take(class, &mut make).unwrap();
        let (_, second, _) = slabs.take(class, &mut make).unwrap();
        assert_eq!((at, first, second), (0, 0, 256));
        let found = slabs.slot_at(base + 256 + 20, |b| *b).unwrap();
        assert_eq!(found, SlotAt { bytes: 256, at: 0, slot: 1, offset: 256, taken: true, held: 2, slots: (SLAB / 256) as u32 });
        assert!(!slabs.slot_at(base + 512, |b| *b).unwrap().taken, "a slot never taken is free");
        assert_eq!(slabs.give(class, 0, 256), None);
        let given = slabs.slot_at(base + 256, |b| *b).unwrap();
        assert!(!given.taken, "a slot given back is free");
        assert_eq!(given.held, 1);
        assert_eq!(slabs.slot_at(base + SLAB, |b| *b), None, "past the buffer");
        assert_eq!(slabs.slot_at(base - 1, |b| *b), None, "before it");
    }

    #[test]
    fn small_pack_classes_round_up_to_powers_of_two_from_256_bytes() {
        assert_eq!(CLASSES, 7);
        assert_eq!(class_of(0), Some(0));
        assert_eq!(class_of(48), Some(0));
        assert_eq!(class_of(LEAST), Some(0));
        assert_eq!(class_of(LEAST + 1), Some(1));
        assert_eq!(class_of(1024), Some(2));
        assert_eq!(class_of(MOST), Some(CLASSES - 1));
        assert_eq!(class_of(MOST + 1), None);
        // The hashes of a copy of 64 KiB (the smallest), 1 MiB and 64 MiB:
        // one slot of 256 bytes, of 512, and of 16 KiB.
        assert_eq!(class_of(crate::shadow::card_hash_bytes(64 << 10)), Some(0));
        assert_eq!(class_of(crate::shadow::card_hash_bytes(1 << 20)), Some(1));
        assert_eq!(class_of(crate::shadow::card_hash_bytes(64 << 20)), None);
        assert_eq!(class_of(crate::shadow::card_hash_bytes((64 << 20) - (64 << 10) * 2)), Some(CLASSES - 1));
        for class in 0..CLASSES {
            assert_eq!(class_of(slot_of(class)), Some(class));
            assert!(SLAB.is_multiple_of(slot_of(class)));
        }
    }

    #[test]
    fn small_pack_slots_are_aligned_and_disjoint_and_the_first_slot_goes_first() {
        let mut slabs = Slabs::<u32>::new();
        let mut made = 0;
        let class = class_of(1000).unwrap();
        let mut taken = Vec::new();
        for _ in 0..(SLAB / slot_of(class)) {
            let (at, offset, buffer) = slabs.take(class, || { made += 1; Some(made) }).unwrap();
            assert_eq!((at, buffer), (0, 1));
            assert!(offset.is_multiple_of(LEAST) && offset + slot_of(class) <= SLAB);
            taken.push(offset);
        }
        assert_eq!(made, 1);
        assert_eq!(taken[0], 0);
        let mut sorted = taken.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), taken.len());
        // Full: the next slot is of a second buffer.
        assert_eq!(slabs.take(class, || { made += 1; Some(made) }), Some((1, 0, 2)));
    }

    #[test]
    fn small_pack_slots_given_back_are_taken_again_before_a_new_buffer() {
        let mut slabs = Slabs::<u32>::new();
        let slots = SLAB / LEAST;
        for _ in 0..slots {
            slabs.take(0, || Some(7)).unwrap();
        }
        assert_eq!(slabs.give(0, 0, 5 * LEAST), None);
        assert_eq!(slabs.take(0, || panic!("a free slot was there")), Some((0, 5 * LEAST, 7)));
        // Each size has buffers of its own.
        assert_eq!(slabs.take(1, || Some(8)), Some((0, 0, 8)));
        // No buffer and none to be made: no slot.
        assert_eq!(slabs.take(2, || None), None);
    }

    #[test]
    fn small_pack_prefers_the_first_buffer_so_the_later_ones_empty() {
        let mut slabs = Slabs::<u32>::new();
        let class = CLASSES - 1;
        let per = SLAB / slot_of(class);
        let mut n = 0;
        for _ in 0..per * 2 {
            slabs.take(class, || { n += 1; Some(n) }).unwrap();
        }
        slabs.give(class, 0, 0);
        slabs.give(class, 1, 0);
        // The first buffer's slot goes first.
        assert_eq!(slabs.take(class, || None), Some((0, 0, 1)));
        assert_eq!(slabs.take(class, || None), Some((1, 0, 2)));
    }

    #[test]
    fn small_pack_lets_empty_buffers_go_beyond_the_spare_one() {
        assert_eq!(SPARE, 1);
        let mut slabs = Slabs::<u32>::new();
        let class = CLASSES - 1;
        let per = SLAB / slot_of(class);
        let mut n = 0;
        let mut held = Vec::new();
        for _ in 0..per * 3 {
            held.push(slabs.take(class, || { n += 1; Some(n) }).unwrap());
        }
        assert_eq!(n, 3);
        // Buffer 1 empties: the spare one, kept.
        for &(at, offset, _) in held.iter().filter(|h| h.0 == 1) {
            assert_eq!(slabs.give(class, at, offset), None);
        }
        // Buffer 2 empties too: one empty beyond the spare, let go.
        let mut gone = Vec::new();
        for &(at, offset, _) in held.iter().filter(|h| h.0 == 2) {
            gone.extend(slabs.give(class, at, offset));
        }
        assert_eq!(gone, vec![3]);
        // Buffer 0 empties: buffer 1 is still the spare, so 0 goes.
        let mut gone = Vec::new();
        for &(at, offset, _) in held.iter().filter(|h| h.0 == 0) {
            gone.extend(slabs.give(class, at, offset));
        }
        assert_eq!(gone, vec![1]);
        // The spare is used before anything is made; past it, a new buffer
        // takes the first empty place.
        for _ in 0..per {
            assert_eq!(slabs.take(class, || panic!("the spare had room")).map(|t| (t.0, t.2)), Some((1, 2)));
        }
        assert_eq!(slabs.take(class, || Some(9)), Some((0, 0, 9)));
    }
}
