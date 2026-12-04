//! Audio (Phase 7): the console's audio processors in software.
//!
//! `acphal`, the console's audio hardware: the APU heap with its 32-bit APU addresses (`heap`),
//! SHAPE's context arrays (`shape`), and the audio coprocessor that takes the title's commands
//! and gives back messages on the console's audio clock (`acp`). Their ABI is in `abi`. XMA2, the
//! codec SHAPE decodes, is in `xma`. The title's sound leaves through the Core's MMDevice API
//! (`endpoint`) into the Core's mixer and output (`output`).
//!
//! What the Core doesn't do yet stops the title with its name, or, with a trap hook set
//! (`kernel.traps = log`), is logged and fails with `E_NOTIMPL`.

pub mod abi;
pub mod acp;
pub mod chad;
#[cfg(windows)]
pub mod endpoint;
pub mod heap;
pub mod output;
pub mod shape;
pub mod spatial;
pub mod voices;
pub mod xapu;
pub mod xma;

use std::sync::atomic::{AtomicUsize, Ordering};

/// What the executable does with a call the Core doesn't implement: its name in, its result out.
pub type TrapHook = fn(name: &str) -> i32;

static TRAP_HOOK: AtomicUsize = AtomicUsize::new(0);

pub fn set_trap_hook(hook: Option<TrapHook>) {
    TRAP_HOOK.store(hook.map_or(0, |h| h as usize), Ordering::SeqCst);
}

/// A call the Core doesn't implement: the hook's result, or a stop with its name.
fn unimplemented(name: &str) -> i32 {
    match TRAP_HOOK.load(Ordering::SeqCst) {
        0 => panic!("title called {name}, which the Core doesn't implement"),
        h => {
            // SAFETY: only `set_trap_hook` stores here, always a `TrapHook`.
            let hook = unsafe { std::mem::transmute::<usize, TrapHook>(h) };
            hook(name)
        }
    }
}

pub struct Export {
    pub module: &'static str,
    pub name: &'static str,
    pub address: u64,
}

/// Everything the Core answers for `acphal`, `xapu` and `chad`.
pub fn exports() -> Vec<Export> {
    let export = |name, address: *const ()| Export { module: "acphal", name, address: address as u64 };
    let decoder = |name, address: *const ()| Export { module: "xapu", name, address: address as u64 };
    let dsp = |name, address: *const ()| Export { module: "chad", name, address: address as u64 };
    #[allow(unused_mut)]
    let mut all = vec![
        export("ApuCreateHeap", heap::create_heap as *const ()),
        export("ApuAlloc", heap::alloc as *const ()),
        export("ApuFree", heap::free as *const ()),
        export("ApuMapVirtualAddress", heap::map_virtual as *const ()),
        export("ApuMapApuAddress", heap::map_apu as *const ()),
        export("ApuIsVirtualAddressValid", heap::is_valid as *const ()),
        export("ApuHeapGetState", heap::get_state as *const ()),
        export("AcpHalAllocateShapeContexts", shape::allocate as *const ()),
        export("AcpHalReleaseShapeContexts", shape::release as *const ()),
        export("AcpHalCreate", acp::create as *const ()),
        decoder("XApuConnect", xapu::connect as *const ()),
        decoder("XApuDisconnect", xapu::disconnect as *const ()),
        decoder("XApuEnqueueCommand", xapu::enqueue as *const ()),
        decoder("XApuDequeueResult", xapu::dequeue as *const ()),
        decoder("XApuGetResultCount", xapu::result_count as *const ()),
        dsp("XDspConnectWithMaximumStreamLimit", chad::connect as *const ()),
        dsp("XDspDisconnect", chad::disconnect as *const ()),
        dsp("XDspActivate", chad::activate as *const ()),
        dsp("XDspDeactivate", chad::deactivate as *const ()),
        dsp("XDspSubmitCommand", chad::submit as *const ()),
    ];
    #[cfg(windows)]
    all.push(Export { module: "api-ms-win-core-com", name: "CoCreateInstance", address: endpoint::co_create_instance as *const () as u64 });
    all
}

/// What audio has done, for the overlay and the log; nothing until the title touches it.
pub fn status() -> Vec<String> {
    let decoder: Vec<String> = xapu::status().into_iter().chain(chad::status()).chain(output::status()).chain(spatial::status()).collect();
    let Some(heap) = heap::existing() else {
        return decoder;
    };
    let mb = |b: u32| f64::from(b) / f64::from(1u32 << 20);
    let [(cached, cached_used), (non_cached, non_cached_used)] = heap.usage();
    let s = &acp::STATS;
    let mut lines = vec![
        format!(
            "Audio: APU heap {:.1} of {:.1} MB cached, {:.2} of {:.2} MB non-cached in use",
            mb(cached_used),
            mb(cached),
            mb(non_cached_used),
            mb(non_cached)
        ),
        format!(
            "Audio coprocessor: {} connected, {} commands, {} messages ({} dropped), {} errors",
            acp::connected(),
            s.commands.load(Ordering::Relaxed),
            s.messages.load(Ordering::Relaxed),
            s.dropped.load(Ordering::Relaxed),
            s.errors.load(Ordering::Relaxed)
        ),
    ];
    lines.extend(decoder);
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_acphal_import_is_exported_once() {
        let names: Vec<&str> = exports().iter().map(|e| e.name).collect();
        for import in [
            "AcpHalAllocateShapeContexts",
            "AcpHalCreate",
            "AcpHalReleaseShapeContexts",
            "ApuAlloc",
            "ApuCreateHeap",
            "ApuFree",
            "ApuIsVirtualAddressValid",
            "ApuMapApuAddress",
            "ApuMapVirtualAddress",
        ] {
            assert_eq!(names.iter().filter(|n| **n == import).count(), 1, "{import}");
        }
        let module = |name: &str| match &name[..4] {
            "XApu" => "xapu",
            "XDsp" => "chad",
            "CoCr" => "api-ms-win-core-com",
            _ => "acphal",
        };
        assert!(exports().iter().all(|e| e.module == module(e.name) && e.address != 0));
    }

    #[test]
    fn every_xapu_import_is_exported_once() {
        let names: Vec<&str> = exports().iter().filter(|e| e.module == "xapu").map(|e| e.name).collect();
        for import in ["XApuConnect", "XApuDequeueResult", "XApuDisconnect", "XApuEnqueueCommand", "XApuGetResultCount"] {
            assert_eq!(names.iter().filter(|n| **n == import).count(), 1, "{import}");
        }
    }

    #[test]
    fn every_chad_import_is_exported_once() {
        let names: Vec<&str> = exports().iter().filter(|e| e.module == "chad").map(|e| e.name).collect();
        for import in ["XDspActivate", "XDspConnectWithMaximumStreamLimit", "XDspDeactivate", "XDspDisconnect", "XDspSubmitCommand"] {
            assert_eq!(names.iter().filter(|n| **n == import).count(), 1, "{import}");
        }
    }
}
