//! An executable's thread-local data at the index the kernel gives it.
//!
//! Windows and the console give an executable TLS index 0, so its compiler may reach the
//! executable's own block as the first entry of the thread's TLS array without reading the index
//! (`mov r64, gs:[0x58]` then `[r64]`). In the Core's process index 0 is `xsemu-core.exe`'s own,
//! and the title's executable gets an index of the kernel's. Each of those array loads is turned
//! into a call to a thunk that loads the array and moves the register on to the executable's
//! entry, and the executable's index variable is set to 0, so code that does read the index lands
//! on the same entry. A thunk changes no flags and no other register.

use xsemu_loader::ArrayLoad;

/// Bytes per thunk; thunks for all 16 registers sit in a row, in register order.
pub const THUNK_SIZE: usize = 32;

/// The thunk for register `reg` (0 rax to 15 r15): `mov reg, gs:[0x58]`, `lea reg, [reg + index * 8]`,
/// `ret`, padded with `int3`.
pub fn thunk(reg: u8, index: u32) -> [u8; THUNK_SIZE] {
    let (high, low) = (reg >> 3, reg & 7);
    let mut code = vec![0x65, 0x48 | high << 2, 0x8b, 0x04 | low << 3, 0x25, 0x58, 0, 0, 0];
    code.extend([0x48 | high << 2 | high, 0x8d, 0x80 | low << 3 | low]);
    if low == 4 {
        code.push(0x24);
    }
    code.extend((index * 8).to_le_bytes());
    code.push(0xc3);
    let mut out = [0xcc; THUNK_SIZE];
    out[..code.len()].copy_from_slice(&code);
    out
}

/// The thunks for every register, in register order.
pub fn thunks(index: u32) -> Vec<u8> {
    (0..16).flat_map(|reg| thunk(reg, index)).collect()
}

/// What replaces the array load at address `site`: a call to the thunk at `thunk`, then a 4-byte
/// `nop`. `None` when the thunk is out of a call's reach.
pub fn call(site: u64, thunk: u64) -> Option<[u8; ArrayLoad::LEN]> {
    let rel = i32::try_from(thunk as i64 - (site as i64 + 5)).ok()?;
    let mut out = [0xe8, 0, 0, 0, 0, 0x0f, 0x1f, 0x40, 0x00];
    out[1..5].copy_from_slice(&rel.to_le_bytes());
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thunks_load_the_array_and_step_to_the_index_with_lea() {
        let rax = thunk(0, 128);
        assert_eq!(rax[..17], [0x65, 0x48, 0x8b, 0x04, 0x25, 0x58, 0, 0, 0, 0x48, 0x8d, 0x80, 0x00, 0x04, 0, 0, 0xc3]);
        let r12 = thunk(12, 128);
        assert_eq!(r12[..18], [0x65, 0x4c, 0x8b, 0x24, 0x25, 0x58, 0, 0, 0, 0x4d, 0x8d, 0xa4, 0x24, 0x00, 0x04, 0, 0, 0xc3]);
        let r13 = thunk(13, 129);
        assert_eq!(r13[..17], [0x65, 0x4c, 0x8b, 0x2c, 0x25, 0x58, 0, 0, 0, 0x4d, 0x8d, 0xad, 0x08, 0x04, 0, 0, 0xc3]);
        let rsi = thunk(6, 128);
        assert_eq!(rsi[..17], [0x65, 0x48, 0x8b, 0x34, 0x25, 0x58, 0, 0, 0, 0x48, 0x8d, 0xb6, 0x00, 0x04, 0, 0, 0xc3]);
        assert_eq!(thunks(128).len(), 16 * THUNK_SIZE);
        for reg in 0..16 {
            let code = thunk(reg, 128);
            let loads: Vec<u8> = xsemu_loader::array_loads(&code, 0).iter().map(|l| l.reg).collect();
            assert_eq!(loads, [reg], "each thunk starts with its own register's array load");
        }
    }

    #[test]
    fn the_call_reaches_its_thunk_and_fills_the_load() {
        let site = 0x1_4000_1000u64;
        let c = call(site, 0x1_3fff_0000).unwrap();
        assert_eq!(c[0], 0xe8);
        assert_eq!(site as i64 + 5 + i64::from(i32::from_le_bytes(c[1..5].try_into().unwrap())), 0x1_3fff_0000);
        assert_eq!(c[5..], [0x0f, 0x1f, 0x40, 0x00]);
        assert_eq!(call(site, site + (1 << 31) + 5), None, "past a call's reach");
    }
}
