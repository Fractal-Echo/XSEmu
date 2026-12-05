//! Program code where translated programs can read it. A console program can read its own code and the constants
//! placed after it (`s_getpc_b64`, then loads relative to it), so pipeline creation copies each stage's code, as stored,
//! into upload memory mapped read-only in the address directory, as the console's own pipeline creation copies it into
//! driver memory. The copy lives as long as the pipeline; `b0` gives the program its address
//! (`binding::CODE_ADDRESS_DWORD`).

use std::sync::{Arc, Mutex};

use windows::Win32::Graphics::Direct3D12::ID3D12Device;
use xsemu_memory::Region;
use xsemu_telemetry::alloc::owner_scope;
use xsemu_telemetry::{Charge, Domain, Owner, charge};

use super::bindless::Ranges;
use super::heaps::{Bindless, Bound, Upload};

/// Bytes a chunk of the arena holds, unless one program needs more.
const CHUNK: u64 = 4 << 20;
/// Where each copy starts: the console's alignment for program code.
const ALIGN: u64 = 256;
const PAGE: u64 = 1 << 16;

/// Upload memory for program code, in chunks each mapped in the directory at an address range of its own.
#[derive(Default)]
pub struct CodeArena {
    chunks: Mutex<Vec<Arc<Chunk>>>,
}

struct Chunk {
    upload: Upload,
    range: Region,
    bound: Mutex<Option<Bound>>,
    bindless: Arc<Bindless>,
    free: Mutex<Ranges>,
    _charge: Charge,
}

// SAFETY: the mapping is written only by the one copy that owns each span; D3D12 objects are free-threaded.
unsafe impl Send for Chunk {}
// SAFETY: as above.
unsafe impl Sync for Chunk {}

impl Drop for Chunk {
    fn drop(&mut self) {
        let _scope = owner_scope(Owner::GpuObjects);
        if let Some(bound) = self.bound.lock().unwrap_or_else(|e| e.into_inner()).take() {
            self.bindless.unmap(bound);
        }
    }
}

/// One program's code in the arena, given back when dropped.
pub struct Code {
    chunk: Arc<Chunk>,
    first: u32,
    units: u32,
    /// The program the code is, named for `gpu.time_calls` (hashed only while it's on).
    pub program: super::call_times::Program,
}

impl Code {
    /// The address of the program's first code dword, as translated programs reach it.
    pub fn address(&self) -> u64 {
        self.chunk.range.base() + u64::from(self.first) * ALIGN
    }
}

impl Drop for Code {
    fn drop(&mut self) {
        let _scope = owner_scope(Owner::GpuObjects);
        self.chunk.free.lock().unwrap_or_else(|e| e.into_inner()).free(self.first, self.units);
    }
}

impl CodeArena {
    /// A copy of `code` the GPU can read at [`Code::address`].
    pub fn place(&self, device: &ID3D12Device, bindless: &Arc<Bindless>, code: &[u32]) -> windows::core::Result<Code> {
        let _scope = owner_scope(Owner::GpuObjects);
        let bytes = (code.len() as u64 * 4).max(4);
        let units = bytes.div_ceil(ALIGN) as u32;
        let mut chunks = self.chunks.lock().unwrap_or_else(|e| e.into_inner());
        let found =
            chunks.iter().find_map(|c| c.free.lock().unwrap_or_else(|e| e.into_inner()).alloc(units).map(|first| (c.clone(), first)));
        let (chunk, first) = match found {
            Some(f) => f,
            None => {
                let chunk = Arc::new(Chunk::new(device, bindless, (units as u64 * ALIGN).max(CHUNK))?);
                let first = chunk.free.lock().unwrap_or_else(|e| e.into_inner()).alloc(units).expect("a new chunk holds the program");
                chunks.push(chunk.clone());
                (chunk, first)
            }
        };
        drop(chunks);
        // SAFETY: the span is this copy's alone, inside the chunk's mapping.
        unsafe {
            std::ptr::copy_nonoverlapping(code.as_ptr().cast::<u8>(), chunk.upload.at.add(first as usize * ALIGN as usize), code.len() * 4)
        };
        let program = if super::call_times::on() {
            super::call_times::Program::of(code)
        } else {
            super::call_times::Program { id: 0, dwords: code.len() as u32 }
        };
        Ok(Code { chunk, first, units, program })
    }
}

impl Chunk {
    fn new(device: &ID3D12Device, bindless: &Arc<Bindless>, bytes: u64) -> windows::core::Result<Chunk> {
        let bytes = bytes.next_multiple_of(PAGE);
        let upload = Upload::new(device, bytes)?;
        let range = Region::reserve(None, bytes as usize, Owner::GpuObjects).map_err(|e| {
            eprintln!("xsemu-core: d3d12_xs: no address range for {bytes:#x} bytes of program code: {e}");
            windows::core::Error::from(windows::Win32::Foundation::E_OUTOFMEMORY)
        })?;
        let bound = bindless
            .map_buffer(&upload.buffer, range.base(), bytes, false)
            .ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_OUTOFMEMORY))?;
        Ok(Chunk {
            upload,
            range,
            bound: Mutex::new(Some(bound)),
            bindless: bindless.clone(),
            free: Mutex::new(Ranges::new((bytes / ALIGN) as u32)),
            _charge: charge(Owner::GpuObjects, Domain::Ram, bytes),
        })
    }
}
