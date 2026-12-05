//! Diagnostics only (never merge): what a placed buffer costs the host process on this PC's driver.
#[cfg(windows)]
fn main() -> windows::core::Result<()> {
    use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
    use windows::Win32::System::Memory::{GetProcessHeap, HEAP_SUMMARY, HeapSummary};
    use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX};
    use windows::Win32::System::Threading::GetCurrentProcess;
    let read = || {
        let mut c = PROCESS_MEMORY_COUNTERS_EX::default();
        unsafe {
            let _ = GetProcessMemoryInfo(
                GetCurrentProcess(),
                (&raw mut c).cast::<PROCESS_MEMORY_COUNTERS>(),
                size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
            );
        }
        let mut s = HEAP_SUMMARY { cb: size_of::<HEAP_SUMMARY>() as u32, ..Default::default() };
        let heap = unsafe { HeapSummary(GetProcessHeap().unwrap(), 0, &mut s) }.as_bool().then_some(s.cbCommitted).unwrap_or(0);
        (c.PrivateUsage as i64, c.WorkingSetSize as i64, heap as i64)
    };
    let mut device: Option<ID3D12Device> = None;
    unsafe { D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut device)? };
    let device = device.unwrap();
    let heap_desc = D3D12_HEAP_DESC {
        SizeInBytes: 64 << 20,
        Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
        Alignment: 0,
        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
    };
    let mut heap: Option<ID3D12Heap> = None;
    unsafe { device.CreateHeap(&heap_desc, &mut heap)? };
    let heap = heap.unwrap();
    let n: usize = std::env::var("N").ok().and_then(|v| v.parse().ok()).unwrap_or(200_000);
    for (label, flags, width) in [
        ("64 KiB, UAV", D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, 0x10000u64),
        ("4 KiB, no flags", D3D12_RESOURCE_FLAG_NONE, 0x1000),
        ("64 KiB, UAV, again", D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, 0x10000u64),
    ] {
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: width,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: flags,
            ..Default::default()
        };
        let before = read();
        let mut kept = Vec::with_capacity(n);
        for i in 0..n {
            let mut r: Option<ID3D12Resource> = None;
            unsafe { device.CreatePlacedResource(&heap, (i as u64 % 1000) * 0x10000, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut r)? };
            kept.push(r.unwrap());
        }
        let after = read();
        let per = |a: i64, b: i64| (b - a) as f64 / n as f64;
        println!(
            "{label}: {n} placed buffers: private {:.0} B each, working set {:.0} B each, process heap {:.0} B each",
            per(before.0, after.0),
            per(before.1, after.1),
            per(before.2, after.2)
        );
        drop(kept);
        let freed = read();
        println!("  after release: private {:+.0} MB vs before", (freed.0 - before.0) as f64 / 1048576.0);
    }
    Ok(())
}

#[cfg(not(windows))]
fn main() {}
