//! The graphics list's root arguments and descriptor heaps: recorded into the list's [`Roots`],
//! which the binder turns into `b0` and `b1` for each dispatch and draw.

use std::ffi::c_void;

use super::binder::{RootArgs, Roots};
use super::com::{Com, downcast};
use super::descriptors::DescriptorHeap;
use super::list::{GraphicsList, List};
use super::signature::RootSignature;

type This = *mut Com<GraphicsList>;

fn roots(p: This, f: impl FnOnce(&mut Roots)) {
    let _cpu = crate::cpu_times::time(crate::cpu_times::Call::RootArgs);
    // SAFETY: the table only reaches these functions through our graphics lists.
    unsafe { (*p).inner.rec() }.roots(f);
}

fn point(roots: &mut Roots, compute: bool) -> &mut RootArgs {
    if compute { &mut roots.compute } else { &mut roots.graphics }
}

/// `SetDescriptorHeaps`: the CBV/SRV/UAV heap and the sampler heap a shader reaches dynamically.
unsafe extern "system" fn set_descriptor_heaps(p: This, count: u32, heaps: *const *mut c_void) {
    let _cpu = crate::cpu_times::time(crate::cpu_times::Call::RootArgs);
    if heaps.is_null() {
        return;
    }
    // SAFETY: the title's array of `count` heap pointers.
    let heaps = unsafe { std::slice::from_raw_parts(heaps, count as usize) };
    roots(p, |r| {
        for &h in heaps {
            // SAFETY: the title's heap pointer.
            let Some(h) = (unsafe { downcast::<DescriptorHeap>(h) }) else { continue };
            if h.inner.is_sampler() {
                r.sampler_heap = h.inner.start();
            } else {
                r.resource_heap = h.inner.start();
            }
        }
    });
}

fn set_signature(p: This, compute: bool, signature: *mut c_void) {
    let _cpu = crate::cpu_times::time(crate::cpu_times::Call::RootArgs);
    // SAFETY: the title's root signature pointer, or null.
    let ours = unsafe { downcast::<RootSignature>(signature) }.is_some();
    if !signature.is_null() && !ours {
        eprintln!("xsemu-core: d3d12_xs: a root signature that isn't ours was set; ignored");
        return;
    }
    roots(p, |r| point(r, compute).set_signature(signature as usize));
}

unsafe extern "system" fn set_compute_signature(p: This, signature: *mut c_void) {
    set_signature(p, true, signature)
}

unsafe extern "system" fn set_graphics_signature(p: This, signature: *mut c_void) {
    set_signature(p, false, signature)
}

unsafe extern "system" fn set_compute_table(p: This, index: u32, handle: u64) {
    roots(p, |r| r.compute.set_table(index, handle));
}

unsafe extern "system" fn set_graphics_table(p: This, index: u32, handle: u64) {
    roots(p, |r| r.graphics.set_table(index, handle));
}

unsafe extern "system" fn set_compute_constant(p: This, index: u32, value: u32, offset: u32) {
    roots(p, |r| r.compute.set_constants(index, offset, &[value]));
}

unsafe extern "system" fn set_graphics_constant(p: This, index: u32, value: u32, offset: u32) {
    roots(p, |r| r.graphics.set_constants(index, offset, &[value]));
}

/// # Safety
/// `values` points to `count` dwords, or is null.
unsafe fn constants<'a>(count: u32, values: *const u32) -> &'a [u32] {
    if values.is_null() {
        return &[];
    }
    // SAFETY: the caller's contract.
    unsafe { std::slice::from_raw_parts(values, count as usize) }
}

unsafe extern "system" fn set_compute_constants(p: This, index: u32, count: u32, values: *const u32, offset: u32) {
    // SAFETY: the title's dwords.
    let values = unsafe { constants(count, values) };
    roots(p, |r| r.compute.set_constants(index, offset, values));
}

unsafe extern "system" fn set_graphics_constants(p: This, index: u32, count: u32, values: *const u32, offset: u32) {
    // SAFETY: the title's dwords.
    let values = unsafe { constants(count, values) };
    roots(p, |r| r.graphics.set_constants(index, offset, values));
}

/// `SetComputeRoot{ConstantBuffer,ShaderResource,UnorderedAccess}View`: a GPU address each.
unsafe extern "system" fn set_compute_address(p: This, index: u32, address: u64) {
    roots(p, |r| r.compute.set_address(index, address));
}

unsafe extern "system" fn set_graphics_address(p: This, index: u32, address: u64) {
    roots(p, |r| r.graphics.set_address(index, address));
}

pub fn graphics() -> Vec<(&'static str, usize)> {
    vec![
        ("SetDescriptorHeaps", set_descriptor_heaps as *const () as usize),
        ("SetComputeRootSignature", set_compute_signature as *const () as usize),
        ("SetGraphicsRootSignature", set_graphics_signature as *const () as usize),
        ("SetComputeRootDescriptorTable", set_compute_table as *const () as usize),
        ("SetGraphicsRootDescriptorTable", set_graphics_table as *const () as usize),
        ("SetComputeRoot32BitConstant", set_compute_constant as *const () as usize),
        ("SetGraphicsRoot32BitConstant", set_graphics_constant as *const () as usize),
        ("SetComputeRoot32BitConstants", set_compute_constants as *const () as usize),
        ("SetGraphicsRoot32BitConstants", set_graphics_constants as *const () as usize),
        ("SetComputeRootConstantBufferView", set_compute_address as *const () as usize),
        ("SetGraphicsRootConstantBufferView", set_graphics_address as *const () as usize),
        ("SetComputeRootShaderResourceView", set_compute_address as *const () as usize),
        ("SetGraphicsRootShaderResourceView", set_graphics_address as *const () as usize),
        ("SetComputeRootUnorderedAccessView", set_compute_address as *const () as usize),
        ("SetGraphicsRootUnorderedAccessView", set_graphics_address as *const () as usize),
    ]
}
