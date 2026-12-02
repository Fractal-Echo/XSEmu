//! The console's D3D12 (`d3d12_xs.dll`) on the host's D3D12: the objects a title gets, in the
//! console's layouts (docs/core/ARCHITECTURE.md, section 6). [`abi`] holds the interface tables,
//! [`com`] the object model they share; the classes and the entry points are Windows code.
//!
//! The kernel binds a title's `d3d12_xs` imports to [`exports`]: functions, and the interface IIDs,
//! which titles import as data.

pub mod abi;
#[cfg(windows)]
mod allocator;
pub mod com;
#[cfg(windows)]
mod commands;
#[cfg(windows)]
mod descriptors;
#[cfg(windows)]
mod device;
#[cfg(windows)]
mod entry;
#[cfg(windows)]
mod fence;
#[cfg(windows)]
mod list;
#[cfg(windows)]
mod queue;
#[cfg(windows)]
mod resource;
pub mod states;
#[cfg(all(test, windows))]
mod testing;

#[cfg(windows)]
pub use entry::install;

/// One function or data symbol the Core answers for a console module.
#[derive(Clone, Copy, Debug)]
pub struct Export {
    pub module: &'static str,
    pub name: &'static str,
    pub address: u64,
}

/// Everything the Core answers for `d3d12_xs`: the entry points (Windows) and the IIDs.
pub fn exports() -> Vec<Export> {
    let iids = abi::IID_EXPORTS.iter().map(|&(name, guid)| Export { module: "d3d12_xs", name, address: guid as *const abi::Guid as u64 });
    #[cfg(windows)]
    let functions = entry::functions();
    #[cfg(not(windows))]
    let functions = Vec::new();
    functions.into_iter().chain(iids).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iid_exports_point_at_their_guids() {
        let e = exports();
        let device = e.iter().find(|x| x.name == "IID_ID3D12Device").unwrap();
        // SAFETY: the address is a static GUID.
        assert_eq!(unsafe { *(device.address as *const abi::Guid) }, abi::IID_DEVICE);
        assert!(e.iter().all(|x| x.module == "d3d12_xs"));
    }
}
