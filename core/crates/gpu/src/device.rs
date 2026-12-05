//! The host adapter and device. The adapter is the high-performance one DXGI ranks first (the
//! discrete card on a laptop), so NVIDIA or AMD before any integrated GPU, and WARP only when asked
//! or when there's nothing else.

use std::sync::Arc;

use windows::Win32::Foundation::LUID;
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_QUEUE_DESC, D3D12CreateDevice, ID3D12CommandQueue, ID3D12Device,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory2, DXGI_ADAPTER_DESC1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_CREATE_FACTORY_FLAGS, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE,
    DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, DXGI_QUERY_VIDEO_MEMORY_INFO, IDXGIAdapter1, IDXGIAdapter3,
    IDXGIDevice, IDXGIFactory6,
};
use windows::core::{Interface, Result};
use xsemu_telemetry::gpu::{AdapterInfo, GpuMemory, GpuProbe};

pub struct Gpu {
    pub factory: IDXGIFactory6,
    pub adapter: IDXGIAdapter3,
    pub device: ID3D12Device,
    pub queue: ID3D12CommandQueue,
    pub info: AdapterInfo,
    pub luid: LUID,
    /// Ticks per second of the direct queue's timestamps.
    pub timestamp_hz: u64,
}

// SAFETY: DXGI factories and adapters, D3D12 devices and queues are free-threaded.
unsafe impl Send for Gpu {}
// SAFETY: as above.
unsafe impl Sync for Gpu {}

impl Gpu {
    /// What a compiled pipeline is only good for: the adapter's vendor, device, subsystem and revision, and its
    /// driver's version (0 where the adapter doesn't say).
    pub fn driver_identity(&self) -> Vec<u8> {
        // SAFETY: plain queries on a live adapter.
        let (desc, version) =
            unsafe { (self.adapter.GetDesc1().unwrap_or_default(), self.adapter.CheckInterfaceSupport(&IDXGIDevice::IID)) };
        [desc.VendorId, desc.DeviceId, desc.SubSysId, desc.Revision]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .chain(version.unwrap_or(0).to_le_bytes())
            .collect()
    }

    /// The first high-performance hardware adapter that makes a device (feature level 11_0 is all Phase 1 needs; Phase 5 checks what titles need), then any
    /// software adapter DXGI lists, then WARP. With `warp`, software adapters only.
    pub fn new(warp: bool) -> Result<Arc<Gpu>> {
        // SAFETY: plain factory creation.
        let factory: IDXGIFactory6 = unsafe { CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))? };
        let mut adapters = Vec::new();
        for i in 0.. {
            // SAFETY: enumeration ends with an error past the last adapter.
            let Ok(a) = (unsafe { factory.EnumAdapterByGpuPreference::<IDXGIAdapter1>(i, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE) }) else {
                break;
            };
            // SAFETY: a valid adapter.
            let desc = unsafe { a.GetDesc1()? };
            adapters.push((a, desc));
        }
        let software = |d: &DXGI_ADAPTER_DESC1| d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0;
        adapters.sort_by_key(|(_, d)| software(d));
        let chosen = adapters
            .into_iter()
            .filter(|(_, d)| !warp || software(d))
            .find_map(|(a, desc)| create_device(&a).ok().map(|device| (a, device, desc)));
        let (adapter, device, desc) = match chosen {
            Some(c) => c,
            None => {
                // SAFETY: WARP is always present.
                let a: IDXGIAdapter1 = unsafe { factory.EnumWarpAdapter()? };
                // SAFETY: a valid adapter.
                let desc = unsafe { a.GetDesc1()? };
                let device = create_device(&a)?;
                (a, device, desc)
            }
        };
        let queue_desc = D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() };
        // SAFETY: a valid device and description.
        let queue: ID3D12CommandQueue = unsafe { device.CreateCommandQueue(&queue_desc)? };
        // SAFETY: a direct queue supports timestamps.
        let timestamp_hz = unsafe { queue.GetTimestampFrequency()? };
        Ok(Arc::new(Gpu { factory, adapter: adapter.cast()?, device, queue, info: info(&desc), luid: desc.AdapterLuid, timestamp_hz }))
    }

    pub fn memory(&self) -> GpuMemory {
        let read = |group| {
            let mut m = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
            // SAFETY: node 0 of a valid adapter.
            unsafe { self.adapter.QueryVideoMemoryInfo(0, group, &mut m) }.map(|_| m).unwrap_or_default()
        };
        let local = read(DXGI_MEMORY_SEGMENT_GROUP_LOCAL);
        let nonlocal = read(DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL);
        GpuMemory {
            local_usage: local.CurrentUsage,
            local_budget: local.Budget,
            nonlocal_usage: nonlocal.CurrentUsage,
            nonlocal_budget: nonlocal.Budget,
        }
    }
}

impl GpuProbe for Gpu {
    fn adapter(&self) -> AdapterInfo {
        self.info.clone()
    }

    fn memory(&self) -> GpuMemory {
        Gpu::memory(self)
    }
}

fn create_device(adapter: &IDXGIAdapter1) -> Result<ID3D12Device> {
    let mut device: Option<ID3D12Device> = None;
    // SAFETY: a valid adapter and out pointer.
    unsafe { D3D12CreateDevice(adapter, D3D_FEATURE_LEVEL_11_0, &mut device)? };
    device.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))
}

fn info(desc: &DXGI_ADAPTER_DESC1) -> AdapterInfo {
    let len = desc.Description.iter().position(|c| *c == 0).unwrap_or(desc.Description.len());
    AdapterInfo {
        name: String::from_utf16_lossy(&desc.Description[..len]),
        vendor_id: desc.VendorId,
        dedicated_vram: desc.DedicatedVideoMemory as u64,
    }
}
