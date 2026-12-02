//! The device's plain objects: heaps (title memory resources are placed in), query heaps and
//! command signatures.

use std::ffi::c_void;

use windows::Win32::Graphics::Direct3D12::*;
use xsemu_memory::{Protect, Region};
use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

use super::abi::Iface;
use super::com::{Class, Com, ComPtr, Unknown};
use super::device::Device;

/// A heap: title memory of its size, zeroed, that placed resources take ranges of. On the console
/// every heap is the one pool, so a heap's type only decides what the resources placed in it are.
#[repr(C)]
pub struct Heap {
    pub desc: D3D12_HEAP_DESC,
    memory: Region,
    device: ComPtr<Device>,
}

impl Heap {
    pub fn new(device: ComPtr<Device>, desc: D3D12_HEAP_DESC) -> std::io::Result<Heap> {
        let _scope = owner_scope(Owner::TitleGraphics);
        let len = usize::try_from(desc.SizeInBytes).map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        if len == 0 {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
        }
        let len = len.next_multiple_of(0x1_0000);
        let mut memory = Region::reserve(None, len, Owner::TitleGraphics)?;
        memory.commit(0, len, Protect::ReadWrite)?;
        Ok(Heap { desc, memory, device })
    }

    /// The title address of byte `offset`, if the heap holds `bytes` from there.
    pub fn address(&self, offset: u64, bytes: u64) -> Option<u64> {
        (offset.checked_add(bytes.max(1))? <= self.desc.SizeInBytes).then(|| self.memory.base() + offset)
    }
}

impl Class for Heap {
    const IFACE: Iface = Iface::Heap;

    fn methods() -> Vec<(&'static str, usize)> {
        vec![("GetDesc", heap_desc as *const () as usize)]
    }

    fn parent(&self) -> Option<Unknown> {
        Some(self.device.clone().into())
    }
}

/// `GetDesc(out)`: the console's slot takes the out pointer after the heap.
unsafe extern "system" fn heap_desc(p: *mut Com<Heap>, out: *mut D3D12_HEAP_DESC) {
    if !out.is_null() {
        // SAFETY: the table only reaches this through our heaps; the title's out pointer.
        unsafe { *out = (*p).inner.desc };
    }
}

/// A query heap: the host's, of the same type and count.
pub struct QueryHeap {
    pub host: ID3D12QueryHeap,
    device: ComPtr<Device>,
}

impl QueryHeap {
    pub fn new(device: ComPtr<Device>, desc: D3D12_QUERY_HEAP_DESC) -> windows::core::Result<QueryHeap> {
        let host_desc = D3D12_QUERY_HEAP_DESC { NodeMask: 0, ..desc };
        let mut host: Option<ID3D12QueryHeap> = None;
        // SAFETY: a valid device and description.
        unsafe { device.inner.gpu.device.CreateQueryHeap(&host_desc, &mut host)? };
        let host = host.ok_or_else(|| windows::core::Error::from(windows::core::HRESULT(super::com::E_FAIL)))?;
        Ok(QueryHeap { host, device })
    }
}

impl Class for QueryHeap {
    const IFACE: Iface = Iface::QueryHeap;

    fn methods() -> Vec<(&'static str, usize)> {
        Vec::new()
    }

    fn parent(&self) -> Option<Unknown> {
        Some(self.device.clone().into())
    }
}

/// A command signature: what `ExecuteIndirect` reads per command, kept as the title described it
/// (each argument's 16 bytes) with its root signature, for when indirect execution is translated.
#[allow(dead_code)]
pub struct CommandSignature {
    pub stride: u32,
    pub arguments: Vec<[u32; 4]>,
    pub root_signature: Option<Unknown>,
    device: ComPtr<Device>,
}

/// The console's `D3D12_COMMAND_SIGNATURE_DESC`, the PC's layout.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct CommandSignatureDesc {
    pub stride: u32,
    pub count: u32,
    pub arguments: *const [u32; 4],
    pub node_mask: u32,
}

impl CommandSignature {
    /// # Safety
    /// `desc.arguments` points to `desc.count` argument descriptions; `root_signature` is null or
    /// a live object.
    pub unsafe fn new(device: ComPtr<Device>, desc: &CommandSignatureDesc, root_signature: *mut c_void) -> Option<CommandSignature> {
        if desc.count > 0 && desc.arguments.is_null() {
            return None;
        }
        let _scope = owner_scope(Owner::TitleGraphics);
        let arguments = if desc.count == 0 {
            Vec::new()
        } else {
            // SAFETY: the caller's contract.
            unsafe { std::slice::from_raw_parts(desc.arguments, desc.count as usize) }.to_vec()
        };
        // SAFETY: the caller's contract.
        let root_signature = unsafe { Unknown::add_ref(root_signature) };
        Some(CommandSignature { stride: desc.stride, arguments, root_signature, device })
    }
}

impl Class for CommandSignature {
    const IFACE: Iface = Iface::CommandSignature;

    fn methods() -> Vec<(&'static str, usize)> {
        Vec::new()
    }

    fn parent(&self) -> Option<Unknown> {
        Some(self.device.clone().into())
    }
}
