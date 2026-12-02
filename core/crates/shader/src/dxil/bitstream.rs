//! LLVM's bitstream, the writing half (llvm.org/docs/BitCodeFormat.html). Every record is written unabbreviated: the
//! reader accepts any mix, and the emitter's modules are small enough that abbreviations wouldn't pay for their code.

/// A bitstream under construction, starting with the bitcode magic `BC 0xC0DE`.
pub(super) struct Bits {
    words: Vec<u32>,
    cur: u64,
    used: u32,
    width: u32,
    /// For each open block: the abbreviation width outside it and the index of its length word.
    open: Vec<(u32, usize)>,
}

const END_BLOCK: u64 = 0;
const ENTER_SUBBLOCK: u64 = 1;
const UNABBREV_RECORD: u64 = 3;

impl Bits {
    pub fn new() -> Self {
        let mut bits = Bits { words: Vec::new(), cur: 0, used: 0, width: 2, open: Vec::new() };
        for byte in [b'B', b'C', 0xC0, 0xDE] {
            bits.fixed(u64::from(byte), 8);
        }
        bits
    }

    /// The low `n` bits of `v`, `n` at most 32.
    fn fixed(&mut self, v: u64, n: u32) {
        debug_assert!(n <= 32 && v >> n == 0);
        self.cur |= v << self.used;
        self.used += n;
        if self.used >= 32 {
            self.words.push(self.cur as u32);
            self.cur >>= 32;
            self.used -= 32;
        }
    }

    fn vbr(&mut self, mut v: u64, n: u32) {
        let hi = 1u64 << (n - 1);
        while v >= hi {
            self.fixed((v & (hi - 1)) | hi, n);
            v >>= n - 1;
        }
        self.fixed(v, n);
    }

    fn align(&mut self) {
        if self.used > 0 {
            self.fixed(0, 32 - self.used);
        }
    }

    /// Opens block `id` whose abbreviation IDs are `width` bits wide.
    pub fn enter(&mut self, id: u32, width: u32) {
        self.fixed(ENTER_SUBBLOCK, self.width);
        self.vbr(id.into(), 8);
        self.vbr(width.into(), 4);
        self.align();
        self.open.push((self.width, self.words.len()));
        self.fixed(0, 32);
        self.width = width;
    }

    /// Closes the innermost block and writes its length.
    pub fn exit(&mut self) {
        self.fixed(END_BLOCK, self.width);
        self.align();
        if let Some((width, at)) = self.open.pop() {
            self.words[at] = (self.words.len() - at - 1) as u32;
            self.width = width;
        }
    }

    pub fn record(&mut self, code: u32, ops: &[u64]) {
        self.fixed(UNABBREV_RECORD, self.width);
        self.vbr(code.into(), 6);
        self.vbr(ops.len() as u64, 6);
        for &op in ops {
            self.vbr(op, 6);
        }
    }

    /// A record whose operands are the bytes of `text`, as names and strings are.
    pub fn text(&mut self, code: u32, prefix: &[u64], text: &str) {
        let ops: Vec<u64> = prefix.iter().copied().chain(text.bytes().map(u64::from)).collect();
        self.record(code, &ops);
    }

    pub fn finish(mut self) -> Vec<u8> {
        debug_assert!(self.open.is_empty(), "a block left open");
        self.align();
        self.words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }
}

/// Signed VBR as LLVM writes it: the magnitude shifted left, the sign in bit 0.
pub(super) fn signed(v: i64) -> u64 {
    if v >= 0 { (v as u64) << 1 } else { (v.unsigned_abs() << 1) | 1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magic_blocks_and_records() {
        let mut b = Bits::new();
        b.enter(8, 3);
        b.record(1, &[1]);
        b.exit();
        let out = b.finish();
        assert_eq!(&out[..4], b"BC\xC0\xDE");
        assert_eq!(out.len() % 4, 0);
        // ENTER_SUBBLOCK (2 bits) id 8 (vbr8) width 3 (vbr4), aligned: 1 | 8 << 2 | 3 << 10.
        assert_eq!(u32::from_le_bytes(out[4..8].try_into().unwrap()), 1 | 8 << 2 | 3 << 10);
        let len = u32::from_le_bytes(out[8..12].try_into().unwrap()) as usize;
        assert_eq!(out.len(), 12 + 4 * len);
    }

    #[test]
    fn vbr_chunks() {
        let mut b = Bits::new();
        b.vbr(0x1234, 6);
        let out = b.finish();
        let w = u32::from_le_bytes(out[4..8].try_into().unwrap());
        let mut v = 0u64;
        for i in 0..4 {
            let chunk = (w >> (6 * i)) & 0x3f;
            v |= u64::from(chunk & 0x1f) << (5 * i);
            if chunk & 0x20 == 0 {
                break;
            }
        }
        assert_eq!(v, 0x1234);
        assert_eq!(signed(-3), 7);
        assert_eq!(signed(3), 6);
    }
}
