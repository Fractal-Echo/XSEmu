//! The closed list of memory owners. Adding one is a code change reviewed with the module that
//! needs it, so the census never grows an "other" bucket by accident.

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum Owner {
    TitleHeap,
    TitleGraphics,
    TitleImage,
    GpuTextures,
    GpuTargets,
    GpuBuffers,
    GpuStaging,
    GpuDescriptors,
    GpuRaytracing,
    /// The Core's own state behind the title's D3D12 objects: pipelines and their programs, lists,
    /// views, fences and the rest of the GPU module's heap work.
    GpuObjects,
    ShaderCache,
    Audio,
    Storage,
    Overlay,
    Telemetry,
    CoreHeap,
    Harness,
    /// Measured, never charged: plain private memory outside the Core's ranges, less the Rust heap:
    /// the process heaps (the GPU driver's and the D3D12 runtime's small allocations among them),
    /// thread stacks and the host DLLs' writable data.
    HostHeaps,
    /// Measured, never charged: write-combined and uncached private memory outside the Core's
    /// ranges, what the GPU driver allocates for the GPU to read.
    HostDriver,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Domain {
    Ram,
    Vram,
}

impl Domain {
    pub const ALL: [Domain; 2] = [Domain::Ram, Domain::Vram];

    pub fn label(self) -> &'static str {
        match self {
            Domain::Ram => "RAM",
            Domain::Vram => "VRAM",
        }
    }
}

impl Owner {
    pub const COUNT: usize = 19;

    pub const ALL: [Owner; Owner::COUNT] = [
        Owner::TitleHeap,
        Owner::TitleGraphics,
        Owner::TitleImage,
        Owner::GpuTextures,
        Owner::GpuTargets,
        Owner::GpuBuffers,
        Owner::GpuStaging,
        Owner::GpuDescriptors,
        Owner::GpuRaytracing,
        Owner::GpuObjects,
        Owner::ShaderCache,
        Owner::Audio,
        Owner::Storage,
        Owner::Overlay,
        Owner::Telemetry,
        Owner::CoreHeap,
        Owner::Harness,
        Owner::HostHeaps,
        Owner::HostDriver,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Owner::TitleHeap => "title.heap",
            Owner::TitleGraphics => "title.graphics",
            Owner::TitleImage => "title.image",
            Owner::GpuTextures => "gpu.textures",
            Owner::GpuTargets => "gpu.targets",
            Owner::GpuBuffers => "gpu.buffers",
            Owner::GpuStaging => "gpu.staging",
            Owner::GpuDescriptors => "gpu.descriptors",
            Owner::GpuRaytracing => "gpu.raytracing",
            Owner::GpuObjects => "gpu.objects",
            Owner::ShaderCache => "shader.cache",
            Owner::Audio => "audio",
            Owner::Storage => "storage",
            Owner::Overlay => "overlay",
            Owner::Telemetry => "telemetry",
            Owner::CoreHeap => "core.heap",
            Owner::Harness => "harness",
            Owner::HostHeaps => "host.heaps",
            Owner::HostDriver => "host.driver",
        }
    }

    pub(crate) fn from_index(i: u8) -> Owner {
        Owner::ALL.get(usize::from(i)).copied().unwrap_or(Owner::CoreHeap)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_lists_every_owner_in_discriminant_order() {
        for (i, o) in Owner::ALL.iter().enumerate() {
            assert_eq!(*o as usize, i);
            assert_eq!(Owner::from_index(i as u8), *o);
        }
    }

    #[test]
    fn labels_are_unique() {
        let mut labels: Vec<_> = Owner::ALL.iter().map(|o| o.label()).collect();
        labels.sort_unstable();
        labels.dedup();
        assert_eq!(labels.len(), Owner::COUNT);
    }
}
