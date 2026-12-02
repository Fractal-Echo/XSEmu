//! Fences. A console fence is a host fence: the title's signals reach it in queue order through
//! the queue's submit thread (`queue.rs`), so a value the title reads has passed on the host GPU.
//! Nothing moves a fence ahead of the host (CAPA-121).

use std::ffi::c_void;

use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Direct3D12::{D3D12_FENCE_FLAG_NONE, ID3D12Fence};

use super::abi::Iface;
use super::com::{Class, Com, ComPtr, Hresult, S_OK, Unknown};
use super::device::Device;

#[repr(C)]
pub struct Fence {
    pub host: ID3D12Fence,
    flags: u32,
    device: ComPtr<Device>,
}

impl Fence {
    pub fn new(device: ComPtr<Device>, initial: u64, flags: u32) -> windows::core::Result<Fence> {
        // SAFETY: a valid host device.
        let host = unsafe { device.inner.gpu.device.CreateFence(initial, D3D12_FENCE_FLAG_NONE)? };
        Ok(Fence { host, flags, device })
    }
}

type This = *mut Com<Fence>;

fn this<'a>(p: This) -> &'a Fence {
    // SAFETY: the table only reaches these functions through our fences.
    unsafe { &(*p).inner }
}

impl Class for Fence {
    const IFACE: Iface = Iface::Fence;

    fn methods() -> Vec<(&'static str, usize)> {
        vec![
            ("GetCompletedValue", completed as *const () as usize),
            ("SetEventOnCompletion", set_event as *const () as usize),
            ("Signal", signal as *const () as usize),
            ("GetCreationFlags", creation_flags as *const () as usize),
        ]
    }

    fn parent(&self) -> Option<Unknown> {
        Some(self.device.clone().into())
    }

    fn named(&self, name: &[u16]) {
        super::device::name_host(&self.host, name);
    }
}

/// Signals a title's fence from the CPU, as its `Signal` method does: for the Core's other modules
/// that complete work for the title (DirectStorage). False when `raw` isn't one of the Core's fences.
///
/// # Safety
/// `raw` is null or points to a live COM object, which stays alive during the call.
pub unsafe fn signal_from_cpu(raw: *mut c_void, value: u64) -> bool {
    // SAFETY: as the caller promises; `downcast` checks the object is a fence of ours.
    unsafe { super::com::downcast::<Fence>(raw) }.is_some_and(|f| {
        // SAFETY: a valid host fence.
        unsafe { f.inner.host.Signal(value) }.is_ok()
    })
}

unsafe extern "system" fn completed(p: This) -> u64 {
    // SAFETY: a valid host fence.
    unsafe { this(p).host.GetCompletedValue() }
}

/// With a null event the call blocks until the value is reached, as on the PC.
unsafe extern "system" fn set_event(p: This, value: u64, event: *mut c_void) -> Hresult {
    #[allow(clippy::redundant_closure_call)]
    let hr: Hresult = (move || -> Hresult {
        // SAFETY: the title's event handle (a host handle) or null.
        match unsafe { this(p).host.SetEventOnCompletion(value, HANDLE(event)) } {
            Ok(()) => S_OK,
            Err(e) => e.code().0,
        }
    })();
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "ID3D12Fence::SetEventOnCompletion", || format!("p = {:?}, value = {:?}, event = {:?}", p, value, event))
}

/// A CPU signal goes straight to the host fence.
unsafe extern "system" fn signal(p: This, value: u64) -> Hresult {
    #[allow(clippy::redundant_closure_call)]
    let hr: Hresult = (move || -> Hresult {
        // SAFETY: a valid host fence.
        match unsafe { this(p).host.Signal(value) } {
            Ok(()) => S_OK,
            Err(e) => e.code().0,
        }
    })();
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "ID3D12Fence::Signal", || format!("p = {:?}, value = {:?}", p, value))
}

unsafe extern "system" fn creation_flags(p: This) -> u32 {
    this(p).flags
}
