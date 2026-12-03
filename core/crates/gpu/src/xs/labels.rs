//! The console's GPU waits on words of memory (`Wait32BitValueX`, `Wait64BitValueX`): the host's
//! GPU can't wait on memory, so a list is cut at the wait and its queue's submit thread holds the
//! rest until the word passes the compare. The word is title memory, where the CPU, the Core's
//! host writes and other queues' work all land.

use std::time::{Duration, Instant};

/// How long a queue holds its work for a word before it gives up and lets it run.
pub const LIMIT: Duration = Duration::from_secs(10);

/// One wait: until the word at `address` (32 or 64 bits), masked, compares to `reference` by
/// `func` (a `D3D12_COMPARISON_FUNC`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Wait {
    pub address: u64,
    pub wide: bool,
    pub func: u32,
    pub reference: u64,
    pub mask: u64,
    /// A word the CPU can't read (a GPU-only resource's): the queue waits for its own work before
    /// the wait, which covers this queue's writes to it, and can't see other queues'.
    pub gpu_only: bool,
}

impl Wait {
    /// A zero mask would make every compare a constant; the console's titles pass it for "all bits".
    pub fn new(address: u64, wide: bool, func: u32, reference: u64, mask: u64) -> Wait {
        let all = if wide { u64::MAX } else { u64::from(u32::MAX) };
        let mask = if mask == 0 { all } else { mask & all };
        Wait { address, wide, func, reference: reference & all, mask, gpu_only: false }
    }

    /// Whether `value` lets the work after the wait run.
    pub fn holds(&self, value: u64) -> bool {
        let v = value & self.mask;
        match self.func {
            1 => false,
            2 => v < self.reference,
            3 => v == self.reference,
            4 => v <= self.reference,
            5 => v > self.reference,
            6 => v != self.reference,
            7 => v >= self.reference,
            _ => true,
        }
    }

    fn read(&self) -> u64 {
        // SAFETY: the title's word, in its own memory, read as the GPU would: whole and fresh.
        unsafe {
            if self.wide {
                std::ptr::read_volatile(self.address as *const u64)
            } else {
                u64::from(std::ptr::read_volatile(self.address as *const u32))
            }
        }
    }

    /// Waits until the word passes or `limit` runs out; false on the latter.
    pub fn until(&self, limit: Duration) -> bool {
        let start = Instant::now();
        let mut spins = 0u32;
        loop {
            if self.holds(self.read()) {
                return true;
            }
            if start.elapsed() >= limit {
                return false;
            }
            spins += 1;
            if spins < 64 {
                std::hint::spin_loop();
            } else if spins < 256 {
                std::thread::yield_now();
            } else {
                std::thread::sleep(Duration::from_micros(100));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    const LESS: u32 = 2;
    const EQUAL: u32 = 3;
    const GREATER_EQUAL: u32 = 7;

    #[test]
    fn the_compare_masks_the_word_and_not_the_reference() {
        let w = Wait::new(0, false, EQUAL, 0x12, 0xff);
        assert!(w.holds(0xab12) && !w.holds(0xab13));
        assert!(Wait::new(0, false, GREATER_EQUAL, 5, 0).holds(5), "a zero mask is every bit");
        assert!(!Wait::new(0, false, LESS, 5, 0).holds(5));
        assert!(!Wait::new(0, false, 1, 0, 0).holds(0), "never");
        assert!(Wait::new(0, false, 8, 9, 0).holds(0), "always");
        assert_eq!(Wait::new(0, false, EQUAL, 1 << 32 | 7, 0).reference, 7, "a 32-bit wait compares 32 bits");
    }

    #[test]
    fn a_wait_ends_when_another_thread_writes_the_word() {
        let word = Box::leak(Box::new(AtomicU64::new(0)));
        let w = Wait::new(word.as_ptr() as u64, true, GREATER_EQUAL, 3, 0);
        assert!(!w.until(Duration::from_millis(5)), "it gives up at its limit");
        let writer = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(20));
            word.store(3, Ordering::Release);
        });
        assert!(w.until(Duration::from_secs(5)));
        writer.join().unwrap();
    }
}
