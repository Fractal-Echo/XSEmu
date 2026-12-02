//! Named traps for imports nothing implements. Each trap is a 32-byte thunk in executable memory
//! that loads its id and jumps to one handler; the handler names the import and, by default, stops
//! the process through a panic, which the crash handler reports to the launcher
//! (`title called xmem.dll!XMemAlloc, which the Core doesn't implement`). Nothing returns a silent
//! zero.

use std::sync::RwLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use xsemu_memory::{Protect, Region};
use xsemu_telemetry::Owner;

const THUNK: usize = 32;
const PER_BLOCK: usize = 0x10000 / THUNK;

/// Every trap's name, by id, for the whole process.
static NAMES: RwLock<Vec<String>> = RwLock::new(Vec::new());
/// A replacement for the default handler (tests); 0 means the default.
static HOOK: AtomicUsize = AtomicUsize::new(0);

/// What a trap does when called, instead of stopping the process. Its return value goes back to the
/// title in RAX.
pub type Hook = fn(id: u32, name: &str) -> u64;

pub fn set_hook(hook: Option<Hook>) {
    HOOK.store(hook.map_or(0, |h| h as usize), Ordering::SeqCst);
}

pub fn name(id: u32) -> Option<String> {
    NAMES.read().unwrap_or_else(|e| e.into_inner()).get(id as usize).cloned()
}

extern "system" fn on_trap(id: u32) -> u64 {
    let name = name(id).unwrap_or_else(|| format!("trap #{id}"));
    match HOOK.load(Ordering::SeqCst) {
        0 => panic!("title called {name}, which the Core doesn't implement"),
        h => {
            // SAFETY: only `set_hook` stores here, always a `Hook`.
            let hook = unsafe { std::mem::transmute::<usize, Hook>(h) };
            hook(id, &name)
        }
    }
}

/// The machine code of one thunk: `mov ecx, id`, `mov rax, handler`, `jmp rax`, padded with int3.
fn thunk(id: u32, handler: u64) -> [u8; THUNK] {
    let mut t = [0xcc; THUNK];
    t[0] = 0xb9;
    t[1..5].copy_from_slice(&id.to_le_bytes());
    t[5..7].copy_from_slice(&[0x48, 0xb8]);
    t[7..15].copy_from_slice(&handler.to_le_bytes());
    t[15..17].copy_from_slice(&[0xff, 0xe0]);
    t
}

/// A set of traps, in 64 KiB blocks of executable memory charged to `title.image`.
#[derive(Default)]
pub struct Traps {
    blocks: Vec<Region>,
    used: usize,
}

impl Traps {
    /// A trap named `name` (`module!function`); returns its address.
    pub fn add(&mut self, name: String) -> std::io::Result<u64> {
        if self.used == self.blocks.len() * PER_BLOCK {
            let mut r = Region::reserve(None, 0x10000, Owner::TitleImage)?;
            r.commit(0, 0x10000, Protect::ReadWrite)?;
            self.blocks.push(r);
        }
        let id = {
            let mut names = NAMES.write().unwrap_or_else(|e| e.into_inner());
            names.push(name);
            (names.len() - 1) as u32
        };
        let slot = self.used % PER_BLOCK;
        let block = self.blocks.last_mut().expect("a block was just ensured");
        block.protect(0, 0x10000, Protect::ReadWrite)?;
        // SAFETY: the block is committed and now writable; only this value refers to it.
        let bytes = unsafe { block.bytes_mut() };
        bytes[slot * THUNK..(slot + 1) * THUNK].copy_from_slice(&thunk(id, on_trap as *const () as usize as u64));
        block.protect(0, 0x10000, Protect::ExecuteRead)?;
        self.used += 1;
        Ok(block.base() + (slot * THUNK) as u64)
    }

    pub fn len(&self) -> usize {
        self.used
    }

    pub fn is_empty(&self) -> bool {
        self.used == 0
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    static CALLS: Mutex<Vec<(u32, String)>> = Mutex::new(Vec::new());

    fn record(id: u32, name: &str) -> u64 {
        CALLS.lock().unwrap().push((id, name.to_owned()));
        0x5eed_0000 + u64::from(id)
    }

    #[test]
    fn a_called_trap_reaches_the_handler_with_its_name() {
        set_hook(Some(record));
        let mut traps = Traps::default();
        let mut addrs = Vec::new();
        for i in 0..PER_BLOCK + 3 {
            addrs.push(traps.add(format!("test.dll!Function{i}")).unwrap());
        }
        assert_eq!(traps.len(), PER_BLOCK + 3);
        assert_eq!(traps.blocks.len(), 2, "a second block opens when the first is full");
        for &i in &[0, 1, PER_BLOCK, PER_BLOCK + 2] {
            // SAFETY: the address is a thunk this test made; the hook returns normally.
            let f: extern "system" fn() -> u64 = unsafe { std::mem::transmute(addrs[i] as usize) };
            let got = f();
            let (id, name) = CALLS.lock().unwrap().last().cloned().unwrap();
            assert_eq!(name, format!("test.dll!Function{i}"));
            assert_eq!(got, 0x5eed_0000 + u64::from(id));
        }
        set_hook(None);
    }
}
