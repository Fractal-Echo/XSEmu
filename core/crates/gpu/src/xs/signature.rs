//! Root signatures. Every translated pipeline shares one host root signature (the binding
//! contract), so a console root signature is its serialized description, kept as the title gave
//! it, and an identity: setting a different one on a list drops its root arguments.

use std::ffi::c_void;

use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

use super::abi::Iface;
use super::com::{Class, ComPtr, Unknown};
use super::device::Device;

pub struct RootSignature {
    /// The serialized root signature, a container with its `RTS0` part or the part alone.
    #[allow(dead_code, reason = "pipeline creation reads it")]
    pub blob: Vec<u8>,
    device: ComPtr<Device>,
}

impl RootSignature {
    /// # Safety
    /// `blob` points to `size` readable bytes.
    pub unsafe fn new(device: ComPtr<Device>, blob: *const c_void, size: usize) -> Option<RootSignature> {
        if blob.is_null() || size == 0 {
            return None;
        }
        let _scope = owner_scope(Owner::TitleGraphics);
        // SAFETY: the caller's contract.
        let blob = unsafe { std::slice::from_raw_parts(blob.cast::<u8>(), size) }.to_vec();
        Some(RootSignature { blob, device })
    }
}

impl Class for RootSignature {
    const IFACE: Iface = Iface::RootSignature;

    fn methods() -> Vec<(&'static str, usize)> {
        Vec::new()
    }

    fn parent(&self) -> Option<Unknown> {
        Some(self.device.clone().into())
    }
}
