//! The host device going away (a GPU hang, a fault, a driver reset): nothing the title waits on
//! moves after it, so the Core says so once, with the reason, and with `gpu.dred` on, what the
//! GPU was doing (DRED's breadcrumbs: each list's last command reached) and the faulting address.

use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

static REPORTED: AtomicBool = AtomicBool::new(false);

/// The commands DRED keeps per list: a ring of its last 64Ki, which the counts run past.
const HISTORY: u32 = 65536;

/// Turns DRED's breadcrumbs and page-fault reports on for devices made from now on.
pub fn enable_dred() -> Result<(), String> {
    let mut settings: Option<ID3D12DeviceRemovedExtendedDataSettings> = None;
    // SAFETY: a plain query.
    unsafe { D3D12GetDebugInterface(&mut settings) }.map_err(|e| format!("DRED isn't available: {e}"))?;
    let settings = settings.ok_or("no DRED settings")?;
    // SAFETY: a valid settings interface.
    unsafe {
        settings.SetAutoBreadcrumbsEnablement(D3D12_DRED_ENABLEMENT_FORCED_ON);
        settings.SetPageFaultEnablement(D3D12_DRED_ENABLEMENT_FORCED_ON);
    }
    Ok(())
}

/// Reports the device's removal, the first time a caller sees it; false while the device is fine.
pub fn check(device: &ID3D12Device) -> bool {
    // SAFETY: a plain query of a valid device.
    let Err(e) = (unsafe { device.GetDeviceRemovedReason() }) else { return false };
    if !REPORTED.swap(true, Ordering::Relaxed) {
        eprintln!(
            "xsemu-core: gpu: the host device was removed ({:#010x}: {}); nothing on the GPU moves from here",
            e.code().0 as u32,
            e.message()
        );
        if let Ok(dred) = device.cast::<ID3D12DeviceRemovedExtendedData>() {
            for line in report(&dred) {
                eprintln!("xsemu-core: gpu: {line}");
            }
        }
    }
    true
}

fn wide(p: windows::core::PCWSTR) -> String {
    // SAFETY: DRED's names are null or terminated strings it owns until the device goes.
    if p.is_null() { "(unnamed)".into() } else { unsafe { p.to_string() }.unwrap_or_default() }
}

/// DRED's account: every list the GPU hadn't finished, with how far it got and the command it
/// stopped at, then the faulting address and the allocations at it.
fn report(dred: &ID3D12DeviceRemovedExtendedData) -> Vec<String> {
    let mut out = Vec::new();
    // SAFETY: DRED's own structures, valid while the device lives.
    unsafe {
        if let Ok(crumbs) = dred.GetAutoBreadcrumbsOutput() {
            let mut node = crumbs.pHeadAutoBreadcrumbNode;
            while let Some(n) = node.as_ref() {
                let done = n.pLastBreadcrumbValue.as_ref().copied().unwrap_or(0);
                if done < n.BreadcrumbCount {
                    let ops = std::slice::from_raw_parts(n.pCommandHistory, n.BreadcrumbCount.min(HISTORY) as usize);
                    out.push(format!(
                        "dred: queue {}, list {}: {done} of {} commands done, stopped at {}",
                        wide(n.pCommandQueueDebugNameW),
                        wide(n.pCommandListDebugNameW),
                        n.BreadcrumbCount,
                        if u64::from(done) + u64::from(HISTORY) < u64::from(n.BreadcrumbCount) {
                            "a command older than the 64Ki DRED keeps".into()
                        } else {
                            op_name(ops[(done % HISTORY) as usize])
                        }
                    ));
                }
                node = n.pNext;
            }
            if out.is_empty() {
                out.push("dred: no unfinished list (breadcrumbs off, or the fault was outside a list)".into());
            }
        }
        if let Ok(fault) = dred.GetPageFaultAllocationOutput() {
            let count = |mut n: *const D3D12_DRED_ALLOCATION_NODE| {
                let mut names = Vec::new();
                while let Some(a) = n.as_ref() {
                    names.push(wide(a.ObjectNameW));
                    n = a.pNext;
                }
                names
            };
            out.push(format!(
                "dred: page fault at {:#x}; allocations there: {:?}; freed there lately: {:?}",
                fault.PageFaultVA,
                count(fault.pHeadExistingAllocationNode),
                count(fault.pHeadRecentFreedAllocationNode)
            ));
        }
    }
    out
}

fn op_name(op: D3D12_AUTO_BREADCRUMB_OP) -> String {
    let name = match op {
        D3D12_AUTO_BREADCRUMB_OP_DRAWINSTANCED => "DrawInstanced",
        D3D12_AUTO_BREADCRUMB_OP_DRAWINDEXEDINSTANCED => "DrawIndexedInstanced",
        D3D12_AUTO_BREADCRUMB_OP_EXECUTEINDIRECT => "ExecuteIndirect",
        D3D12_AUTO_BREADCRUMB_OP_DISPATCH => "Dispatch",
        D3D12_AUTO_BREADCRUMB_OP_COPYBUFFERREGION => "CopyBufferRegion",
        D3D12_AUTO_BREADCRUMB_OP_COPYTEXTUREREGION => "CopyTextureRegion",
        D3D12_AUTO_BREADCRUMB_OP_COPYRESOURCE => "CopyResource",
        D3D12_AUTO_BREADCRUMB_OP_RESOURCEBARRIER => "ResourceBarrier",
        D3D12_AUTO_BREADCRUMB_OP_CLEARRENDERTARGETVIEW => "ClearRenderTargetView",
        D3D12_AUTO_BREADCRUMB_OP_CLEARDEPTHSTENCILVIEW => "ClearDepthStencilView",
        D3D12_AUTO_BREADCRUMB_OP_WRITEBUFFERIMMEDIATE => "WriteBufferImmediate",
        D3D12_AUTO_BREADCRUMB_OP_RESOLVEQUERYDATA => "ResolveQueryData",
        D3D12_AUTO_BREADCRUMB_OP_SETPIPELINESTATE1 => "SetPipelineState1",
        D3D12_AUTO_BREADCRUMB_OP_BARRIER => "Barrier",
        _ => return format!("breadcrumb op {}", op.0),
    };
    name.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHILD: &str = "XSEMU_REMOVED_CHILD";

    /// A device removed on purpose is reported. D3D12 hands every caller the same device per
    /// adapter, so the removal runs in a process of its own, the test binary run again for the
    /// ignored test below.
    #[test]
    fn a_removed_device_is_reported() {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "removed::tests::removal_in_its_own_process", "--ignored", "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{text}");
        assert!(text.contains("SKIPPED") || text.contains("the host device was removed"), "{text}");
    }

    #[test]
    #[ignore = "run by a_removed_device_is_reported in a process of its own"]
    fn removal_in_its_own_process() {
        assert!(std::env::var_os(CHILD).is_some(), "only in its own process: it removes the adapter's one device");
        let Ok(gpu) = crate::device::Gpu::new(true) else {
            eprintln!("SKIPPED: no software adapter makes a device here");
            return;
        };
        assert!(!check(&gpu.device), "a fresh device is fine");
        let Ok(d5) = gpu.device.cast::<ID3D12Device5>() else {
            eprintln!("SKIPPED: this host can't remove a device on purpose");
            return;
        };
        // SAFETY: the device of this process alone.
        unsafe { d5.RemoveDevice() };
        assert!(check(&gpu.device));
        assert!(check(&gpu.device), "still removed, reported once");
    }
}
