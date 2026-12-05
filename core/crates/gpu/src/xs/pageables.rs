//! The device's plain objects: heaps (title memory resources are placed in), query heaps and
//! command signatures.

use std::ffi::c_void;
use std::sync::OnceLock;

use windows::Win32::Graphics::Direct3D12::*;
use xsemu_memory::title_alloc::{self, ALLOCATOR_D3D, MemoryType, Pages};
use xsemu_memory::{Protect, Region};
use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

use super::abi::Iface;
use super::com::{Class, Com, ComPtr, E_FAIL, E_NOTIMPL, Hresult, Unknown};
use super::device::Device;

/// A heap: title memory of its size, zeroed unless the title asks otherwise, that placed resources
/// take ranges of. On the console every heap is the one pool, so a heap's type only decides what
/// the resources placed in it are.
#[repr(C)]
pub struct Heap {
    pub desc: D3D12_HEAP_DESC,
    memory: Memory,
    device: ComPtr<Device>,
}

/// A heap's memory: from the title's allocator, as the console's d3d12 takes it, or a region of
/// the Core's own when the allocator gives none.
enum Memory {
    Title(title_alloc::Block),
    Own(Region),
}

impl Heap {
    pub fn new(device: ComPtr<Device>, desc: D3D12_HEAP_DESC) -> std::io::Result<Heap> {
        let _scope = owner_scope(Owner::GpuObjects);
        let len = usize::try_from(desc.SizeInBytes).map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        if len == 0 {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
        }
        let len = len.next_multiple_of(0x1_0000);
        let alignment = desc.Alignment.max(0x1_0000).trailing_zeros() as u8;
        let attributes =
            title_alloc::attributes(0, Pages::for_graphics(len as u64), ALLOCATOR_D3D, alignment, MemoryType::GraphicsWriteCombine, false);
        let memory = match title_alloc::alloc(len, attributes) {
            Some(block) => {
                if desc.Flags.0 & D3D12_HEAP_FLAG_CREATE_NOT_ZEROED.0 == 0 {
                    let _held = xsemu_memory::watch::writing(block.base(), len as u64);
                    // SAFETY: the title's allocator gave these bytes for this heap.
                    unsafe { std::ptr::write_bytes(block.base() as *mut u8, 0, len) };
                }
                Memory::Title(block)
            }
            None => {
                let mut region = Region::reserve(None, len, Owner::TitleGraphics)?;
                region.commit(0, len, Protect::ReadWrite)?;
                Memory::Own(region)
            }
        };
        Ok(Heap { desc, memory, device })
    }

    /// The title address of byte `offset`, if the heap holds `bytes` from there.
    pub fn address(&self, offset: u64, bytes: u64) -> Option<u64> {
        let base = match &self.memory {
            Memory::Title(block) => block.base(),
            Memory::Own(region) => region.base(),
        };
        (offset.checked_add(bytes.max(1))? <= self.desc.SizeInBytes).then(|| base + offset)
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
        let host = &device.inner.gpu.device;
        let Some(kind) = host_heap_type(desc.Type.0) else { return Err(windows::core::HRESULT(E_NOTIMPL).into()) };
        if kind == D3D12_QUERY_HEAP_TYPE_COPY_QUEUE_TIMESTAMP && !super::timing::copy_queue_timestamps(host) {
            return Err(windows::core::Error::new(windows::core::HRESULT(E_NOTIMPL), "this host can't time copy queues"));
        }
        let host_desc = D3D12_QUERY_HEAP_DESC { Type: kind, NodeMask: 0, ..desc };
        let mut made: Option<ID3D12QueryHeap> = None;
        // SAFETY: a valid device and description.
        unsafe { host.CreateQueryHeap(&host_desc, &mut made)? };
        let host = made.ok_or_else(|| windows::core::Error::from(windows::core::HRESULT(super::com::E_FAIL)))?;
        Ok(QueryHeap { host, device })
    }
}

/// The host's heap type for a console query heap type. The console's no-sync heaps skip a wait the
/// host never makes, and its DMA timestamps are the host's copy-queue timestamps, as its DMA lists
/// are the host's copy lists.
fn host_heap_type(console: i32) -> Option<D3D12_QUERY_HEAP_TYPE> {
    match console {
        0..=3 | 5 => Some(D3D12_QUERY_HEAP_TYPE(console)),
        7 | 11 => Some(D3D12_QUERY_HEAP_TYPE_COPY_QUEUE_TIMESTAMP),
        9 => Some(D3D12_QUERY_HEAP_TYPE_OCCLUSION),
        10 => Some(D3D12_QUERY_HEAP_TYPE_TIMESTAMP),
        _ => None,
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
/// (each argument's 16 bytes) with its root signature, and the host's own for the shapes the host
/// runs as they are, made on first use.
pub struct CommandSignature {
    pub stride: u32,
    pub arguments: Vec<[u32; 4]>,
    _root_signature: Option<Unknown>,
    host: OnceLock<Result<ID3D12CommandSignature, Hresult>>,
    device: ComPtr<Device>,
}

/// What one indirect command does, for the shapes the Core runs: a single draw, indexed draw,
/// dispatch or mesh dispatch, whose arguments the host reads as the console does (a mesh dispatch's
/// after they are flattened into one row, as `DispatchMesh` issues them).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Indirect {
    Draw,
    DrawIndexed,
    Dispatch,
    DispatchMesh,
}

impl Indirect {
    /// The bytes of one command's arguments: `D3D12_DRAW_ARGUMENTS`, `D3D12_DRAW_INDEXED_ARGUMENTS` or
    /// `D3D12_DISPATCH_ARGUMENTS` (a mesh dispatch's too).
    pub fn bytes(self) -> u64 {
        match self {
            Indirect::Draw => 16,
            Indirect::DrawIndexed => 20,
            Indirect::Dispatch | Indirect::DispatchMesh => 12,
        }
    }
}

/// The argument types of `D3D12_INDIRECT_ARGUMENT_TYPE`, by number.
const ARGUMENT_NAMES: [&str; 11] = [
    "draw",
    "indexed draw",
    "dispatch",
    "vertex buffer view",
    "index buffer view",
    "root constants",
    "root constant buffer view",
    "root shader resource view",
    "root unordered access view",
    "rays dispatch",
    "mesh dispatch",
];

/// The console's argument type past the PC's that dispatches: titles make it with the 12-byte stride of
/// `D3D12_DISPATCH_ARGUMENTS` and execute it with a compute pipeline and compute root arguments set, as they do a plain
/// dispatch signature, so it runs as one.
pub const CONSOLE_DISPATCH: u32 = 105;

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
        let _scope = owner_scope(Owner::GpuObjects);
        let arguments = if desc.count == 0 {
            Vec::new()
        } else {
            // SAFETY: the caller's contract.
            unsafe { std::slice::from_raw_parts(desc.arguments, desc.count as usize) }.to_vec()
        };
        // SAFETY: the caller's contract.
        let root_signature = unsafe { Unknown::add_ref(root_signature) };
        Some(CommandSignature { stride: desc.stride, arguments, _root_signature: root_signature, host: OnceLock::new(), device })
    }

    /// What each command does, or why the Core doesn't run it: a signature that also changes root
    /// arguments or buffer views would have to rewrite the binding contract's `b0` and `b1` on the GPU.
    pub fn indirect(&self) -> Result<Indirect, String> {
        match self.arguments.as_slice() {
            [[0, ..]] => Ok(Indirect::Draw),
            [[1, ..]] => Ok(Indirect::DrawIndexed),
            [[2 | CONSOLE_DISPATCH, ..]] => Ok(Indirect::Dispatch),
            [[10, ..]] => Ok(Indirect::DispatchMesh),
            args => {
                let names: Vec<String> = args
                    .iter()
                    .map(|a| {
                        ARGUMENT_NAMES
                            .get(a[0] as usize)
                            .map_or_else(|| format!("argument type {} ({:x?})", a[0], &a[1..]), |n| n.to_string())
                    })
                    .collect();
                Err(format!(
                    "a command signature of {}: only a single draw, indexed draw, dispatch or mesh dispatch runs",
                    names.join(", ")
                ))
            }
        }
    }

    /// The host's signature for a shape [`CommandSignature::indirect`] takes.
    pub fn host(&self) -> Result<ID3D12CommandSignature, Hresult> {
        self.host
            .get_or_init(|| {
                let _scope = owner_scope(Owner::GpuObjects);
                let kind = match self.indirect() {
                    Ok(Indirect::Draw) => D3D12_INDIRECT_ARGUMENT_TYPE_DRAW,
                    Ok(Indirect::DrawIndexed) => D3D12_INDIRECT_ARGUMENT_TYPE_DRAW_INDEXED,
                    Ok(Indirect::Dispatch) => D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH,
                    Ok(Indirect::DispatchMesh) => D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH_MESH,
                    Err(_) => return Err(E_NOTIMPL),
                };
                let argument = D3D12_INDIRECT_ARGUMENT_DESC { Type: kind, ..Default::default() };
                let desc =
                    D3D12_COMMAND_SIGNATURE_DESC { ByteStride: self.stride, NumArgumentDescs: 1, pArgumentDescs: &argument, NodeMask: 0 };
                let mut out: Option<ID3D12CommandSignature> = None;
                // SAFETY: a valid description with no root arguments, so no root signature.
                unsafe { self.device.inner.gpu.device.CreateCommandSignature(&desc, None, &mut out) }.map_err(|e| e.code().0)?;
                out.ok_or(E_FAIL)
            })
            .clone()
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
