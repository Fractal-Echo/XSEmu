//! Small D3D12 helpers shared by the Core's own passes.

use std::mem::ManuallyDrop;

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
use windows::core::Result;

pub fn heap(kind: D3D12_HEAP_TYPE) -> D3D12_HEAP_PROPERTIES {
    D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() }
}

pub fn buffer_desc(bytes: u64) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: bytes,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    }
}

pub fn buffer(device: &ID3D12Device, kind: D3D12_HEAP_TYPE, bytes: u64, state: D3D12_RESOURCE_STATES) -> Result<ID3D12Resource> {
    let mut r: Option<ID3D12Resource> = None;
    // SAFETY: valid descriptions and out pointer.
    unsafe { device.CreateCommittedResource(&heap(kind), D3D12_HEAP_FLAG_NONE, &buffer_desc(bytes), state, None, &mut r)? };
    r.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))
}

/// A transition barrier that borrows the resource without touching its reference count.
pub fn transition(resource: &ID3D12Resource, before: D3D12_RESOURCE_STATES, after: D3D12_RESOURCE_STATES) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                // SAFETY: a bitwise copy of the interface pointer without AddRef; the barrier is used
                // while `resource` is alive and never dropped as an owner.
                pResource: unsafe { std::mem::transmute_copy(resource) },
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    }
}

/// Root signature from a description, serialized at version 1.0.
pub fn root_signature(device: &ID3D12Device, desc: &D3D12_ROOT_SIGNATURE_DESC) -> Result<ID3D12RootSignature> {
    use windows::Win32::Graphics::Direct3D::ID3DBlob;
    let mut blob: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    // SAFETY: valid description and out pointers.
    unsafe { D3D12SerializeRootSignature(desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, Some(&mut errors))? };
    let blob = blob.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
    // SAFETY: the blob holds the serialized signature.
    unsafe {
        let bytes = std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
        device.CreateRootSignature(0, bytes)
    }
}

/// Waits on the CPU until `fence` reaches `value`.
pub fn wait(fence: &ID3D12Fence, value: u64, event: windows::Win32::Foundation::HANDLE) -> Result<()> {
    // SAFETY: valid fence and event.
    unsafe {
        if fence.GetCompletedValue() < value {
            fence.SetEventOnCompletion(value, event)?;
            windows::Win32::System::Threading::WaitForSingleObject(event, windows::Win32::System::Threading::INFINITE);
        }
    }
    Ok(())
}
