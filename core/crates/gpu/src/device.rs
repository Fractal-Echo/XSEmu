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
        let adapter3: IDXGIAdapter3 = adapter.cast()?;
        #[cfg(windows)]
        if std::env::var_os("XSEMU_DIAG_DRIVER").is_some() {
            driver_probe(&device, &queue, &adapter3);
        }
        Ok(Arc::new(Gpu { factory, adapter: adapter3, device, queue, info: info(&desc), luid: desc.AdapterLuid, timestamp_hz }))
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

/// Diag: what the driver adds in WC/uncached private memory and in DXGI's local and non-local
/// usage for each kind of GPU-only object, made, used once on the GPU, then released.
#[cfg(windows)]
fn driver_probe(device: &ID3D12Device, queue: &ID3D12CommandQueue, adapter: &IDXGIAdapter3) {
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};
    let read = |group| {
        let mut m = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        // SAFETY: node 0 of a valid adapter.
        unsafe { adapter.QueryVideoMemoryInfo(0, group, &mut m) }.map(|_| m.CurrentUsage).unwrap_or_default() as i64
    };
    let process = || {
        use windows::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
        use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        use windows::Win32::System::Threading::GetCurrentProcess;
        let mut c = PROCESS_MEMORY_COUNTERS_EX::default();
        let mut g = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
        // SAFETY: this process's counters and the system's memory status into owned structs.
        unsafe {
            let _ = K32GetProcessMemoryInfo(
                GetCurrentProcess(),
                (&mut c as *mut PROCESS_MEMORY_COUNTERS_EX).cast(),
                size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
            );
            let _ = GlobalMemoryStatusEx(&mut g);
        }
        (c.PrivateUsage as i64, c.WorkingSetSize as i64, g.ullAvailPhys as i64, (g.ullTotalPageFile - g.ullAvailPageFile) as i64)
    };
    let now = || {
        let p = process();
        (
            xsemu_telemetry::driver_bytes() as i64,
            read(DXGI_MEMORY_SEGMENT_GROUP_LOCAL),
            read(DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL),
            p.0,
            p.1,
            p.2,
            p.3,
        )
    };
    let mut last = now();
    let mut step = |what: &str| {
        let n = now();
        eprintln!(
            "xsemu-core: driver probe: {what}: driver {:+} MB, local {:+} MB, nonlocal {:+} MB; private usage {:+} MB, working set {:+} MB, RAM available {:+} MB, system commit {:+} MB",
            (n.0 - last.0) >> 20,
            (n.1 - last.1) >> 20,
            (n.2 - last.2) >> 20,
            (n.3 - last.3) >> 20,
            (n.4 - last.4) >> 20,
            (n.5 - last.5) >> 20,
            (n.6 - last.6) >> 20
        );
        last = n;
    };
    step("start");
    let tex = |flags: D3D12_RESOURCE_FLAGS| D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: 2048,
        Height: 2048,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Flags: flags,
        ..Default::default()
    };
    let default = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
    let committed = |desc: &D3D12_RESOURCE_DESC, state: D3D12_RESOURCE_STATES| -> Option<ID3D12Resource> {
        let mut r: Option<ID3D12Resource> = None;
        // SAFETY: valid descriptions and out pointer.
        unsafe { device.CreateCommittedResource(&default, D3D12_HEAP_FLAG_NONE, desc, state, None, &mut r) }.ok()?;
        r
    };
    let plain: Vec<ID3D12Resource> =
        (0..16).filter_map(|_| committed(&tex(D3D12_RESOURCE_FLAG_NONE), D3D12_RESOURCE_STATE_COMMON)).collect();
    step(&format!("{} committed textures 2048x2048 RGBA8 (256 MB)", plain.len()));
    let targets: Vec<ID3D12Resource> =
        (0..16).filter_map(|_| committed(&tex(D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET), D3D12_RESOURCE_STATE_COPY_DEST)).collect();
    step(&format!("{} committed render targets 2048x2048 RGBA8 (256 MB)", targets.len()));
    let mut heap: Option<ID3D12Heap> = None;
    let hd =
        D3D12_HEAP_DESC { SizeInBytes: 256 << 20, Properties: default, Alignment: 0, Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES };
    // SAFETY: a valid description.
    let _ = unsafe { device.CreateHeap(&hd, &mut heap) };
    step("one 256 MB default heap");
    let placed: Vec<ID3D12Resource> = heap
        .as_ref()
        .map(|h| {
            (0..16u64)
                .filter_map(|i| {
                    let mut r: Option<ID3D12Resource> = None;
                    // SAFETY: valid heap, offset inside it and description.
                    unsafe {
                        device.CreatePlacedResource(h, i << 24, &tex(D3D12_RESOURCE_FLAG_NONE), D3D12_RESOURCE_STATE_COMMON, None, &mut r)
                    }
                    .ok()?;
                    r
                })
                .collect()
        })
        .unwrap_or_default();
    step(&format!("{} placed textures in it", placed.len()));
    let buffers: Vec<ID3D12Resource> =
        (0..16).filter_map(|_| crate::d3d::buffer(device, D3D12_HEAP_TYPE_DEFAULT, 16 << 20, D3D12_RESOURCE_STATE_COMMON).ok()).collect();
    step(&format!("{} committed default buffers (256 MB)", buffers.len()));
    // SAFETY: a valid device; the list copies between the textures made above, then the queue is waited on.
    unsafe {
        if let (Ok(allocator), Ok(fence)) = (
            device.CreateCommandAllocator::<ID3D12CommandAllocator>(D3D12_COMMAND_LIST_TYPE_DIRECT),
            device.CreateFence::<ID3D12Fence>(0, D3D12_FENCE_FLAG_NONE),
        ) && let Ok(list) =
            device.CreateCommandList::<_, _, ID3D12GraphicsCommandList>(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)
        {
            for (a, b) in plain.iter().zip(&targets) {
                list.CopyResource(b, a);
            }
            let _ = list.Close();
            if let Ok(l) = list.cast::<ID3D12CommandList>() {
                queue.ExecuteCommandLists(&[Some(l)]);
            }
            let _ = queue.Signal(&fence, 1);
            let _ = fence.SetEventOnCompletion(1, windows::Win32::Foundation::HANDLE::default());
        }
    }
    step("after copying each texture into a target on the GPU");
    drop((plain, targets, placed, heap, buffers));
    step("after releasing them all");
}
