//! The rANS lanes and the schedule that feeds them. How a lane ends (it stops taking bytes once
//! it has given every symbol and read its last fragment; a fragment that clears its state may
//! leave out two zero bytes) follows the behaviour of Darner's decoder at `a7d321b`
//! (GPL-3.0-or-later, after Mandy #2567 and Microsoft's MIT silicon-rans), written for XSEmu on
//! 2026-12-03.
//!
//! A lane reads fragments: a header byte, a length (one byte, or two for long fragments),
//! then that many payload bytes of rANS-coded symbols. The header picks the model: its low
//! nibble is the model shape, bits 6–7 shrink the lane's alphabet, bit 4 clears the coder
//! state when the fragment ends, and bit 5 marks a long length. The coder keeps a 32-bit
//! state: it takes a byte while the state is below 2^24 and decodes a symbol while it is
//! above.
//!
//! Each round of the schedule steps every lane in order and lets the lanes that ask for
//! input take one byte each, at most 8 per round. A lane whose symbol for the current block
//! was already delivered holds the next one until every lane has caught up. A lane that has
//! given all its symbols for the stream and read its last fragment takes no more bytes, so its
//! neighbours drain theirs.

use super::tables::{Model, SCALE, Tables};
use super::{Error, Format};

const STATE_FLOOR: u32 = 1 << 24;
const BYTES_PER_ROUND: usize = 8;
/// Rounds in a row with no byte taken and no symbol delivered before the stream counts as stuck.
const STUCK_ROUNDS: u32 = 4;

impl Model {
    /// Decodes one symbol from `state`, returning it and the next state.
    pub(crate) fn decode(&self, state: u32) -> (u8, u32) {
        let slot = state & (SCALE - 1);
        // The starts rise and the missing buckets start at SCALE, past every slot.
        let b: usize = self.start[1..].iter().map(|&s| usize::from(s <= slot)).sum();
        // Bucket 0's reciprocal is 0, so its offset is 0 whatever the slot.
        let offset = ((u64::from(slot.wrapping_sub(self.start[b])) * self.reciprocal[b]) >> 32) as u32;
        let freq = self.symbol_freq[b];
        let cumulative = self.symbol_start[b].wrapping_add(offset.wrapping_mul(freq));
        let next = (state >> 16).wrapping_mul(freq).wrapping_sub(cumulative).wrapping_add(slot);
        (((1u32 << b >> 1) + offset) as u8, next)
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Phase {
    #[default]
    Header,
    Length,
    LengthHigh,
    Payload,
}

#[derive(Clone, Copy, Default)]
struct Lane {
    /// Symbol bits minus one at the lane's full alphabet.
    width: u8,
    phase: Phase,
    model: usize,
    long: bool,
    clear_state: bool,
    /// Payload bytes of the fragment still to read.
    remaining: u32,
    state: u32,
    wants_byte: bool,
    byte: Option<u8>,
    symbol: Option<u8>,
    /// Symbols it has still to give for the whole stream.
    budget: usize,
    /// Zero bytes put back at the end of a fragment that clears its state (at most 2).
    zeros: u8,
    /// It has given every symbol and read all of its last fragment: it takes no more bytes.
    finished: bool,
}

impl Lane {
    fn new(width: u8, budget: usize) -> Lane {
        Lane { width, wants_byte: true, budget, ..Lane::default() }
    }

    /// Consumes the byte handed to it and decodes at most one symbol.
    fn step(&mut self, models: &[Model]) {
        if self.finished {
            return;
        }
        if self.phase != Phase::Payload {
            let Some(b) = self.byte.take() else { return };
            self.wants_byte = true;
            self.read_framing(b);
            return;
        }
        // Taking the byte is as likely as not, so it is selected rather than branched on.
        let take = (self.state < STATE_FLOOR) & self.byte.is_some();
        let mut state = if take { self.state << 8 | u32::from(self.byte.unwrap_or(0)) } else { self.state };
        self.remaining = self.remaining.wrapping_sub(u32::from(take));
        self.byte = self.byte.filter(|_| !take);
        // A fragment that clears its state may leave out up to two zero bytes at its end; they
        // are put back here, not taken from the input, which is the next lane's.
        if self.remaining == 0 && self.clear_state {
            while state != 0 && state < STATE_FLOOR && self.zeros < 2 {
                state <<= 8;
                self.zeros += 1;
            }
        }
        self.wants_byte = self.remaining != 0 && self.byte.is_none();
        if self.budget == 0 && self.remaining == 0 {
            self.state = state;
            self.finished = true;
            self.wants_byte = false;
        } else if state > STATE_FLOOR && self.budget > 0 {
            let (symbol, next) = models[self.model].decode(state);
            self.state = next;
            self.symbol = Some(symbol);
            self.budget -= 1;
        } else if self.remaining != 0 {
            // At exactly 2^24 the lane neither reads nor decodes again; only a lane that
            // has delivered all its symbols may end up there.
            self.state = state;
        } else {
            // The fragment ends. A byte read in this step does not reach the kept state.
            self.phase = Phase::Header;
            self.wants_byte = self.byte.is_none();
            if self.clear_state {
                self.state = 0;
            }
        }
    }

    fn read_framing(&mut self, b: u8) {
        match self.phase {
            Phase::Header => {
                self.model = usize::from(self.width - (b >> 6)) * 16 + usize::from(b & 15);
                self.clear_state = b & 0x10 != 0;
                self.zeros = 0;
                self.long = b & 0x20 != 0;
                self.remaining = 0;
                self.phase = Phase::Length;
            }
            Phase::Length if self.long => {
                self.remaining = u32::from(b);
                self.phase = Phase::LengthHigh;
            }
            Phase::Length => {
                self.remaining = u32::from(b) + 1;
                self.phase = Phase::Payload;
            }
            Phase::LengthHigh | Phase::Payload => {
                self.remaining = (u32::from(b) << 8 | self.remaining) + 257;
                self.phase = Phase::Payload;
            }
        }
    }
}

/// Runs the lanes of `format` until `blocks` records are complete, writing them to
/// `records` (`format.record_len()` symbols each). `next_byte(lane)` supplies the input
/// byte the schedule hands to `lane`, or `None` past the end of the stream.
pub(crate) fn decode(
    tables: &Tables,
    format: Format,
    blocks: usize,
    mut next_byte: impl FnMut(usize) -> Option<u8>,
    records: &mut [u8],
) -> Result<(), Error> {
    let widths = format.lane_widths();
    let per = format.symbols_per_lane();
    let record = format.record_len();
    let mut lanes = [Lane::default(); 16];
    let lanes = &mut lanes[..widths.len()];
    for (lane, &w) in lanes.iter_mut().zip(widths) {
        *lane = Lane::new(w, blocks * per);
    }
    let all = (1u32 << widths.len()) - 1;
    // The lanes as bits: held this round, asking for a byte, holding a decoded symbol, and
    // delivered for the current block.
    let mut held = 0u32;
    let mut wants = all;
    let mut decoded = 0u32;
    let mut delivered = 0u32;
    let mut stuck = 0;
    for symbol_index in 0..blocks * per {
        let at = symbol_index / per * record + symbol_index % per;
        while delivered != all {
            let mut stepping = all & !held;
            while stepping != 0 {
                let j = stepping.trailing_zeros() as usize;
                stepping &= stepping - 1;
                let lane = &mut lanes[j];
                lane.step(&tables.models[..]);
                let bit = 1 << j;
                wants = if lane.wants_byte { wants | bit } else { wants & !bit };
                decoded = if lane.symbol.is_some() { decoded | bit } else { decoded & !bit };
            }
            // In lane order, the lanes that ask and aren't ahead take a byte each, at most
            // BYTES_PER_ROUND; every lane after the one that took the last is refused.
            let ahead = decoded & delivered;
            let mut asking = wants & !ahead;
            let mut taken = 0;
            let mut refused = 0u32;
            while asking != 0 {
                let j = asking.trailing_zeros() as usize;
                asking &= asking - 1;
                if let Some(b) = next_byte(j) {
                    lanes[j].byte = Some(b);
                    taken += 1;
                    if taken == BYTES_PER_ROUND {
                        refused = all & !((2u32 << j) - 1);
                        break;
                    }
                }
            }
            held = (wants & refused) | ahead;
            let mut giving = decoded & !held;
            let progressed = giving != 0;
            while giving != 0 {
                let j = giving.trailing_zeros() as usize;
                giving &= giving - 1;
                if let Some(s) = lanes[j].symbol.take() {
                    records[at + j * per] = s;
                }
            }
            delivered |= decoded & !held;
            decoded &= held;
            if delivered == all {
                break;
            }
            stuck = if taken > 0 || progressed { 0 } else { stuck + 1 };
            if stuck >= STUCK_ROUNDS {
                return Err(Error::Truncated);
            }
        }
        delivered = 0;
        stuck = 0;
    }
    Ok(())
}
