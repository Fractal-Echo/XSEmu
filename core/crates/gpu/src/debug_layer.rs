//! The D3D12 debug layer for tests (`XSEMU_D3D12_DEBUG`, set on Windows CI): the runtime checks every call made on a
//! device created after [`enable`], and an [`Info`] collects the errors and corruption it reports.

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

/// Whether the tests run their devices under the debug layer.
pub fn wanted() -> bool {
    std::env::var_os("XSEMU_D3D12_DEBUG").is_some()
}

/// Turns the layer on for devices made from now on; an error when it isn't installed (a Windows optional feature,
/// Graphics Tools).
pub fn enable() -> Result<(), String> {
    let mut debug: Option<ID3D12Debug> = None;
    // SAFETY: a plain query.
    unsafe { D3D12GetDebugInterface(&mut debug) }.map_err(|e| format!("the D3D12 debug layer isn't installed: {e}"))?;
    // SAFETY: a valid debug interface.
    unsafe { debug.ok_or("no debug interface")?.EnableDebugLayer() };
    Ok(())
}

/// A device's info queue, keeping only errors and corruption.
pub struct Info(Mutex<ID3D12InfoQueue>);

use std::sync::Mutex;

// SAFETY: the info queue is free-threaded; it's used under the mutex.
unsafe impl Send for Info {}
// SAFETY: as above.
unsafe impl Sync for Info {}

impl Info {
    /// The info queue of a device made under the layer.
    pub fn new(device: &ID3D12Device) -> Info {
        let queue: ID3D12InfoQueue = device.cast().expect("a device made under the debug layer has an info queue");
        let mut severities = [D3D12_MESSAGE_SEVERITY_CORRUPTION, D3D12_MESSAGE_SEVERITY_ERROR];
        let filter = D3D12_INFO_QUEUE_FILTER {
            AllowList: D3D12_INFO_QUEUE_FILTER_DESC {
                NumSeverities: severities.len() as u32,
                pSeverityList: severities.as_mut_ptr(),
                ..Default::default()
            },
            ..Default::default()
        };
        // SAFETY: a valid filter for the call.
        unsafe { queue.PushStorageFilter(&filter) }.expect("the storage filter is taken");
        Info(Mutex::new(queue))
    }

    /// The errors stored since the last call, cleared.
    pub fn take(&self) -> Vec<String> {
        let queue = self.0.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: reads of the queue's own messages into buffers of the sizes it gives.
        unsafe {
            let out = (0..queue.GetNumStoredMessages())
                .filter_map(|i| {
                    let mut len = 0;
                    queue.GetMessage(i, None, &mut len).ok()?;
                    let mut bytes = vec![0u64; len.div_ceil(8)];
                    let message = bytes.as_mut_ptr().cast::<D3D12_MESSAGE>();
                    queue.GetMessage(i, Some(message), &mut len).ok()?;
                    let m = &*message;
                    let text = std::slice::from_raw_parts(m.pDescription, m.DescriptionByteLength.saturating_sub(1));
                    Some(format!("{:?} {}: {}", m.Severity, m.ID.0, String::from_utf8_lossy(text)))
                })
                .collect();
            queue.ClearStoredMessages();
            out
        }
    }
}
