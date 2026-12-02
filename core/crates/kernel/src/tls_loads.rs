//! Title images' TLS array loads, pointed at the title's own array.
//!
//! A title image reads its thread-local data through `mov r64, gs:[0x58]`, the host's TLS array.
//! The kernel keeps the title's blocks in an array of its own per thread, held in one of the Core's
//! dynamic TLS slots, so each such load is rewritten in place to read that slot: the same
//! instruction with another address, `mov r64, gs:[0x1480 + slot * 8]`. Nothing else in the code
//! changes, flags and registers included.

use xsemu_loader::ArrayLoad;

/// Where the TEB holds its inline dynamic TLS slots (`TlsSlots`), on x64.
pub const TEB_TLS_SLOTS: u32 = 0x1480;
/// Dynamic TLS slots the TEB holds inline; later ones are reached through another pointer.
pub const INLINE_SLOTS: u32 = 64;

/// The load of TLS slot `slot` into register `reg` (0 rax to 15 r15), the same length and form as
/// the array load it replaces: `65 REX.W[+R] 8B ModRM(00 reg 100) SIB(25) disp32`.
pub fn slot_load(reg: u8, slot: u32) -> [u8; ArrayLoad::LEN] {
    let mut out = [0x65, 0x48 | (reg >> 3) << 2, 0x8b, 0x04 | (reg & 7) << 3, 0x25, 0, 0, 0, 0];
    out[5..].copy_from_slice(&(TEB_TLS_SLOTS + slot * 8).to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slot_load_is_the_array_load_with_the_slots_address() {
        assert_eq!(slot_load(0, 0), [0x65, 0x48, 0x8b, 0x04, 0x25, 0x80, 0x14, 0, 0]);
        assert_eq!(slot_load(12, 3), [0x65, 0x4c, 0x8b, 0x24, 0x25, 0x98, 0x14, 0, 0]);
        assert_eq!(slot_load(4, 63), [0x65, 0x48, 0x8b, 0x24, 0x25, 0x78, 0x16, 0, 0]);
        for reg in 0..16 {
            let mut array_load = slot_load(reg, 0);
            array_load[5..].copy_from_slice(&0x58u32.to_le_bytes());
            assert_eq!(xsemu_loader::array_loads(&array_load, 0), [ArrayLoad { rva: 0, reg }], "the same form, register {reg}");
            assert!(xsemu_loader::array_loads(&slot_load(reg, 5), 0).is_empty(), "a slot load isn't an array load");
        }
    }
}
