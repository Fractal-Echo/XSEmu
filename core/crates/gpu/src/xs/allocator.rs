//! Command allocators, and the host command lists the title's lists record into.
//!
//! A console list records straight into a host list on the title's thread. The host list it
//! records into is a [`Segment`]: one stretch of the console list, closed at the list's `Close`
//! or at a kickoff. Segments come from a per-type pool on the device and go back when nothing
//! holds them, which is after the submit thread has handed them to the host queue (a host list
//! may be reset once executed). The pool keeps the host list objects alive across frames.

use std::sync::Mutex;

use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMMAND_LIST_TYPE, D3D12_COMMAND_LIST_TYPE_COMPUTE, D3D12_COMMAND_LIST_TYPE_COPY, D3D12_COMMAND_LIST_TYPE_DIRECT,
    ID3D12CommandAllocator, ID3D12GraphicsCommandList,
};

use super::abi::Iface;
use super::com::{Class, Com, ComPtr, Hresult, S_OK, Unknown};
use super::device::Device;

/// The console's list and queue types the Core runs, and the host type each becomes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Direct,
    Compute,
    /// The console's DMA engine (type 16), on a host copy queue.
    Dma,
}

impl Kind {
    /// The console's type value: 0, 2 or 16. The console has no copy lists (3); bundles (1) come
    /// with Phase 6.
    pub fn from_console(t: u32) -> Option<Kind> {
        match t {
            0 => Some(Kind::Direct),
            2 => Some(Kind::Compute),
            16 => Some(Kind::Dma),
            _ => None,
        }
    }

    pub fn console(self) -> u32 {
        match self {
            Kind::Direct => 0,
            Kind::Compute => 2,
            Kind::Dma => 16,
        }
    }

    pub fn host(self) -> D3D12_COMMAND_LIST_TYPE {
        match self {
            Kind::Direct => D3D12_COMMAND_LIST_TYPE_DIRECT,
            Kind::Compute => D3D12_COMMAND_LIST_TYPE_COMPUTE,
            Kind::Dma => D3D12_COMMAND_LIST_TYPE_COPY,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Kind::Direct => "direct",
            Kind::Compute => "compute",
            Kind::Dma => "dma",
        }
    }
}

/// Idle host lists, closed, one pool per [`Kind`].
#[derive(Default)]
pub struct Pools {
    free: [Mutex<Vec<ID3D12GraphicsCommandList>>; 3],
}

// SAFETY: host command lists are used by one thread at a time, which the pool's mutex and the
// segment's ownership guarantee; moving them between threads is allowed.
unsafe impl Send for Pools {}
// SAFETY: as above.
unsafe impl Sync for Pools {}

/// One stretch of a console list: a host list, recording or closed. It goes back to its pool on
/// drop, closed; a list that won't close is let go instead.
pub struct Segment {
    list: Option<ID3D12GraphicsCommandList>,
    recording: bool,
    kind: Kind,
    device: ComPtr<Device>,
}

// SAFETY: as for `Pools`: one user at a time, by ownership.
unsafe impl Send for Segment {}
// SAFETY: a closed segment is only read (handed to ExecuteCommandLists).
unsafe impl Sync for Segment {}

impl Segment {
    /// A host list from the pool, reset onto `allocator` and recording.
    pub fn open(device: &ComPtr<Device>, kind: Kind, allocator: &ID3D12CommandAllocator) -> windows::core::Result<Segment> {
        let pooled = device.inner.lists.free[kind as usize].lock().unwrap_or_else(|e| e.into_inner()).pop();
        let list = match pooled {
            Some(l) => {
                // SAFETY: a closed host list and an allocator of its type.
                unsafe { l.Reset(allocator, None)? };
                l
            }
            // SAFETY: a valid device and an allocator of this type; the list starts recording.
            None => unsafe { device.inner.gpu.device.CreateCommandList(0, kind.host(), allocator, None)? },
        };
        Ok(Segment { list: Some(list), recording: true, kind, device: device.clone() })
    }

    /// Ends recording.
    pub fn close(&mut self) -> windows::core::Result<()> {
        self.recording = false;
        // SAFETY: the segment's host list, recording until now.
        let r = unsafe { self.list().Close() };
        if r.is_err() {
            self.list = None;
        }
        r
    }

    pub fn list(&self) -> &ID3D12GraphicsCommandList {
        self.list.as_ref().expect("a segment holds its list until dropped or failed to close")
    }
}

impl Drop for Segment {
    fn drop(&mut self) {
        if self.recording && self.list.is_some() && self.close().is_err() {
            return;
        }
        if let Some(l) = self.list.take() {
            self.device.inner.lists.free[self.kind as usize].lock().unwrap_or_else(|e| e.into_inner()).push(l);
        }
    }
}

#[repr(C)]
pub struct Allocator {
    pub host: ID3D12CommandAllocator,
    pub kind: Kind,
    device: ComPtr<Device>,
}

impl Allocator {
    pub fn new(device: ComPtr<Device>, kind: Kind) -> windows::core::Result<Allocator> {
        // SAFETY: a valid device and type.
        let host = unsafe { device.inner.gpu.device.CreateCommandAllocator(kind.host())? };
        Ok(Allocator { host, kind, device })
    }
}

type This = *mut Com<Allocator>;

impl Class for Allocator {
    const IFACE: Iface = Iface::CommandAllocator;

    fn methods() -> Vec<(&'static str, usize)> {
        vec![("Reset", reset as *const () as usize)]
    }

    fn parent(&self) -> Option<Unknown> {
        Some(self.device.clone().into())
    }

    fn named(&self, name: &[u16]) {
        super::device::name_host(&self.host, name);
    }
}

/// The title resets an allocator once its fence says the GPU is done with it. Title fences only
/// move after the host's, so the host allocator is free too.
unsafe extern "system" fn reset(p: This) -> Hresult {
    #[allow(clippy::redundant_closure_call)]
    let hr: Hresult = (move || -> Hresult {
        // SAFETY: the table only reaches this through our allocators.
        match unsafe { (*p).inner.host.Reset() } {
            Ok(()) => S_OK,
            Err(e) => e.code().0,
        }
    })();
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "ID3D12CommandAllocator::Reset", || format!("p = {:?}", p))
}
