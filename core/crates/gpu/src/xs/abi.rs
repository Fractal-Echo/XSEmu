//! The console's D3D12 interfaces as the title sees them: each interface's methods in the console's
//! slot order, and the IIDs it answers. Facts read from the GDK on the user's PC and written down in
//! our own words (captain Drive, handoffs/ZOR-780-d3d12xs-abi.md); no GDK text is copied here.
//! Slot numbers live only in these tables: everything else finds a method by its name.

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Guid {
    pub data1: u32,
    pub data2: u16,
    pub data3: u16,
    pub data4: [u8; 8],
}

impl Guid {
    pub const fn new(data1: u32, data2: u16, data3: u16, data4: [u8; 8]) -> Guid {
        Guid { data1, data2, data3, data4 }
    }
}

/// The registry form, and the name of the interface when it is one the Core knows.
impl std::fmt::Debug for Guid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let d = self.data4;
        write!(f, "{{{:08x}-{:04x}-{:04x}-{:02x}{:02x}-", self.data1, self.data2, self.data3, d[0], d[1])?;
        d[2..].iter().try_for_each(|b| write!(f, "{b:02x}"))?;
        f.write_str("}")?;
        match IID_EXPORTS.iter().find(|(_, g)| *g == self) {
            Some((name, _)) => write!(f, " {name}"),
            None => Ok(()),
        }
    }
}

pub const IID_DXGI_OBJECT: Guid = Guid::new(0xaec22fb8, 0x76f3, 0x4639, [0x9b, 0xe0, 0x28, 0xeb, 0x43, 0xa6, 0x7a, 0x2e]);
pub const IID_DXGI_DEVICE: Guid = Guid::new(0x54ec77fa, 0x1377, 0x44e6, [0x8c, 0x32, 0x88, 0xfd, 0x5f, 0x44, 0xc8, 0x4c]);
pub const IID_DXGI_DEVICE1: Guid = Guid::new(0x77db970f, 0x6276, 0x48ba, [0xba, 0x28, 0x07, 0x01, 0x43, 0xb4, 0x39, 0x2c]);
pub const IID_DXGI_DEVICE2: Guid = Guid::new(0x05008617, 0xfbfd, 0x4051, [0xa7, 0x90, 0x14, 0x48, 0x84, 0xb4, 0xf6, 0xa9]);
pub const IID_DXGI_ADAPTER: Guid = Guid::new(0x2411e7e1, 0x12ac, 0x4ccf, [0xbd, 0x14, 0x97, 0x98, 0xe8, 0x53, 0x4d, 0xc0]);
pub const IID_DXGI_ADAPTER1: Guid = Guid::new(0x29038f61, 0x3839, 0x4626, [0x91, 0xfd, 0x08, 0x68, 0x79, 0x01, 0x1a, 0x05]);
pub const IID_DXGI_ADAPTER2: Guid = Guid::new(0x0aa1ae0a, 0xfa0e, 0x4b84, [0x86, 0x44, 0xe0, 0x5f, 0xf8, 0xe5, 0xac, 0xb5]);
pub const IID_DXGI_FACTORY: Guid = Guid::new(0x7b7166ec, 0x21c7, 0x44ae, [0xb2, 0x1a, 0xc9, 0xae, 0x32, 0x1a, 0xe3, 0x69]);
pub const IID_DXGI_FACTORY1: Guid = Guid::new(0x770aae78, 0xf26f, 0x4dba, [0xa8, 0x29, 0x25, 0x3c, 0x83, 0xd1, 0xb3, 0x87]);
pub const IID_DXGI_FACTORY2: Guid = Guid::new(0x50c83a1c, 0xe072, 0x4c48, [0x87, 0xb0, 0x36, 0x30, 0xfa, 0x36, 0xa6, 0xd0]);
pub const IID_DXGI_OUTPUT: Guid = Guid::new(0xae02eedb, 0xc735, 0x4690, [0x8d, 0x52, 0x5a, 0x8d, 0xc2, 0x02, 0x13, 0xaa]);

pub const IID_IUNKNOWN: Guid = Guid::new(0x00000000, 0x0000, 0x0000, [0xc0, 0, 0, 0, 0, 0, 0, 0x46]);

/// One interface: its name, its methods by slot, and the IIDs `QueryInterface` answers with this
/// same object (its own and its ancestors', IUnknown aside).
pub struct Layout {
    pub name: &'static str,
    pub methods: &'static [&'static str],
    pub iids: &'static [Guid],
}

impl Layout {
    pub fn slot(&self, method: &str) -> Option<usize> {
        self.methods.iter().position(|m| *m == method)
    }

    /// The methods by slot in a title of `edition`.
    pub fn methods_in(&self, edition: Edition) -> Vec<&'static str> {
        self.methods.iter().copied().filter(|m| edition == Edition::Marked || !MARKERS.contains(m)).collect()
    }

    pub fn slot_in(&self, method: &str, edition: Edition) -> Option<usize> {
        self.methods_in(edition).iter().position(|m| *m == method)
    }
}

/// The generation of the console's tables a title was built against. The queue and the two
/// command lists of GDKs before the April 2025 one (GXDK edition 250400) have no
/// `InsertGpuMarker` or `InsertTimingMarker`, so every method after them sits two slots lower;
/// every other table is the same in both. `methods` lists the marked tables.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Edition {
    Unmarked,
    #[default]
    Marked,
}

pub const MARKERS: [&str; 2] = ["InsertGpuMarker", "InsertTimingMarker"];

/// The first GXDK edition whose tables have the markers.
pub const FIRST_MARKED_EDITION: u32 = 250400;

impl Edition {
    pub const ALL: [Edition; 2] = [Edition::Unmarked, Edition::Marked];

    /// The tables of a title built with GXDK `edition` (`250400` is April 2025).
    pub fn of_gdk(edition: u32) -> Edition {
        if edition >= FIRST_MARKED_EDITION { Edition::Marked } else { Edition::Unmarked }
    }

    /// The GXDK edition in an executable's `.xbld` section, where the build tools record it as
    /// `_xbld_edition_sdktype=GXDK,<edition>`.
    pub fn gdk_of_xbld(section: &[u8]) -> Option<u32> {
        const KEY: &[u8] = b"_xbld_edition_sdktype=GXDK,";
        let at = section.windows(KEY.len()).position(|w| w == KEY)? + KEY.len();
        let digits: Vec<u8> = section[at..].iter().copied().take_while(u8::is_ascii_digit).collect();
        std::str::from_utf8(&digits).ok()?.parse().ok()
    }
}

pub const IID_OBJECT: Guid = Guid::new(0xc4fec28f, 0x7966, 0x4e95, [0x9f, 0x94, 0xf4, 0x31, 0xcb, 0x56, 0xc3, 0xb8]);
pub const IID_DEVICE_CHILD: Guid = Guid::new(0x905db94b, 0xa00c, 0x4140, [0x9d, 0xf5, 0x2b, 0x64, 0xca, 0x9e, 0xa3, 0x57]);
pub const IID_SHADER_CACHE_SESSION: Guid = Guid::new(0x28e2495d, 0x0f64, 0x4ae4, [0xa6, 0xec, 0x12, 0x92, 0x55, 0xdc, 0x49, 0xa8]);
pub const IID_ROOT_SIGNATURE: Guid = Guid::new(0xc54a6b66, 0x72df, 0x4ee8, [0x8b, 0xe5, 0xa9, 0x46, 0xa1, 0x42, 0x92, 0x14]);
pub const IID_ROOT_SIGNATURE_DESERIALIZER: Guid = Guid::new(0x34ab647b, 0x3cc8, 0x46ac, [0x84, 0x1b, 0xc0, 0x96, 0x56, 0x45, 0xc0, 0x46]);
pub const IID_VERSIONED_ROOT_SIGNATURE_DESERIALIZER: Guid =
    Guid::new(0x7f91ce67, 0x090c, 0x4bb7, [0xb7, 0x8e, 0xed, 0x8f, 0xf2, 0xe3, 0x1d, 0xa0]);
pub const IID_PAGEABLE: Guid = Guid::new(0x63ee58fb, 0x1268, 0x4835, [0x86, 0xda, 0xf0, 0x08, 0xce, 0x62, 0xf0, 0xd6]);
pub const IID_HEAP: Guid = Guid::new(0x6b3b2502, 0x6e51, 0x45b3, [0x90, 0xee, 0x98, 0x84, 0x26, 0x5e, 0x8d, 0xf3]);
pub const IID_RESOURCE: Guid = Guid::new(0x696442be, 0xa72e, 0x4059, [0xbc, 0x79, 0x5b, 0x5c, 0x98, 0x04, 0x0f, 0xad]);
pub const IID_COMMAND_ALLOCATOR: Guid = Guid::new(0x6102dee4, 0xaf59, 0x4b09, [0xb9, 0x99, 0xb4, 0x4d, 0x73, 0xf0, 0x9b, 0x24]);
pub const IID_FENCE: Guid = Guid::new(0x0a753dcf, 0xc4d8, 0x4b91, [0xad, 0xf6, 0xbe, 0x5a, 0x60, 0xd9, 0x5a, 0x76]);
pub const IID_FENCE1: Guid = Guid::new(0x433685fe, 0xe22b, 0x4ca0, [0xa8, 0xdb, 0xb5, 0xb4, 0xf4, 0xdd, 0x0e, 0x4a]);
pub const IID_PIPELINE_STATE: Guid = Guid::new(0x765a30f3, 0xf624, 0x4c6f, [0xa8, 0x28, 0xac, 0xe9, 0x48, 0x62, 0x24, 0x45]);
pub const IID_DESCRIPTOR_HEAP: Guid = Guid::new(0x8efb471d, 0x616c, 0x4f49, [0x90, 0xf7, 0x12, 0x7b, 0xb7, 0x63, 0xfa, 0x51]);
pub const IID_QUERY_HEAP: Guid = Guid::new(0x0d9658ae, 0xed45, 0x469e, [0xa6, 0x1d, 0x97, 0x0e, 0xc5, 0x83, 0xca, 0xb4]);
pub const IID_COMMAND_SIGNATURE: Guid = Guid::new(0xc36a797c, 0xec80, 0x4f0a, [0x89, 0x85, 0xa7, 0xb2, 0x47, 0x50, 0x82, 0xd1]);
pub const IID_COMMAND_LIST: Guid = Guid::new(0x7116d91c, 0xe7e4, 0x47ce, [0xb8, 0xc6, 0xec, 0x81, 0x68, 0xf4, 0x37, 0xe5]);
pub const IID_GRAPHICS_COMMAND_LIST: Guid = Guid::new(0x5b160d0f, 0xac1b, 0x4185, [0x8b, 0xa8, 0xb3, 0xae, 0x42, 0xa5, 0xa4, 0x55]);
pub const IID_GRAPHICS_COMMAND_LIST1: Guid = Guid::new(0x553103fb, 0x1fe7, 0x4557, [0xbb, 0x38, 0x94, 0x6d, 0x7d, 0x0e, 0x7c, 0xa7]);
pub const IID_GRAPHICS_COMMAND_LIST2: Guid = Guid::new(0x38c3e585, 0xff17, 0x412c, [0x91, 0x50, 0x4f, 0xc6, 0xf9, 0xd7, 0x2a, 0x28]);
pub const IID_XBOX_DMA_COMMAND_LIST: Guid = Guid::new(0x30bc77b9, 0x8379, 0x4b25, [0x95, 0xde, 0xb8, 0x58, 0x8c, 0x42, 0x27, 0x5d]);
pub const IID_COMMAND_QUEUE: Guid = Guid::new(0x0ec870a6, 0x5d7e, 0x4c22, [0x8c, 0xfc, 0x5b, 0xaa, 0xe0, 0x76, 0x16, 0xed]);
pub const IID_DEVICE: Guid = Guid::new(0x189819f1, 0x1db6, 0x4b57, [0xbe, 0x54, 0x18, 0x21, 0x33, 0x9b, 0x85, 0xf7]);
pub const IID_DEVICE1: Guid = Guid::new(0x77acce80, 0x638e, 0x4e65, [0x88, 0x95, 0xc1, 0xf2, 0x33, 0x86, 0x86, 0x3e]);
pub const IID_DEVICE2: Guid = Guid::new(0x30baa41e, 0xb15b, 0x475c, [0xa0, 0xbb, 0x1a, 0xf5, 0xc5, 0xb6, 0x43, 0x28]);
pub const IID_DEVICE3: Guid = Guid::new(0x81dadc15, 0x2bad, 0x4392, [0x93, 0xc5, 0x10, 0x13, 0x45, 0xc4, 0xaa, 0x98]);
pub const IID_PROTECTED_SESSION: Guid = Guid::new(0xa1533d18, 0x0ac1, 0x4084, [0x85, 0xb9, 0x89, 0xa9, 0x61, 0x16, 0x80, 0x6b]);
pub const IID_PROTECTED_RESOURCE_SESSION: Guid = Guid::new(0x6cd696f4, 0xf289, 0x40cc, [0x80, 0x91, 0x5a, 0x6c, 0x0a, 0x09, 0x9c, 0x3d]);
pub const IID_PROTECTED_RESOURCE_SESSION1: Guid = Guid::new(0xd6f12dd6, 0x76fb, 0x406e, [0x89, 0x61, 0x42, 0x96, 0xee, 0xfc, 0x04, 0x09]);
pub const IID_DEVICE4: Guid = Guid::new(0xe865df17, 0xa9ee, 0x46f9, [0xa4, 0x63, 0x30, 0x98, 0x31, 0x5a, 0xa2, 0xe5]);
pub const IID_LIFETIME_OWNER: Guid = Guid::new(0xe667af9f, 0xcd56, 0x4f46, [0x83, 0xce, 0x03, 0x2e, 0x59, 0x5d, 0x70, 0xa8]);
pub const IID_SWAP_CHAIN_ASSISTANT: Guid = Guid::new(0xf1df64b6, 0x57fd, 0x49cd, [0x88, 0x07, 0xc0, 0xeb, 0x88, 0xb4, 0x5c, 0x8f]);
pub const IID_LIFETIME_TRACKER: Guid = Guid::new(0x3fd03d36, 0x4eb1, 0x424a, [0xa5, 0x82, 0x49, 0x4e, 0xcb, 0x8b, 0xa8, 0x13]);
pub const IID_STATE_OBJECT: Guid = Guid::new(0x47016943, 0xfca8, 0x4594, [0x93, 0xea, 0xaf, 0x25, 0x8b, 0x55, 0x34, 0x6d]);
pub const IID_STATE_OBJECT_PROPERTIES: Guid = Guid::new(0xde5fa827, 0x9bf9, 0x4f26, [0x89, 0xff, 0xd7, 0xf5, 0x6f, 0xde, 0x38, 0x60]);
pub const IID_DEVICE5: Guid = Guid::new(0x8b4f173b, 0x2fea, 0x4b80, [0x8f, 0x58, 0x43, 0x07, 0x19, 0x1a, 0xb9, 0x5d]);
pub const IID_DEVICE6: Guid = Guid::new(0xc70b221b, 0x40e4, 0x4a17, [0x89, 0xaf, 0x02, 0x5a, 0x07, 0x27, 0xa6, 0xdc]);
pub const IID_DEVICE7: Guid = Guid::new(0x5c014b53, 0x68a1, 0x4b9b, [0x8b, 0xd1, 0xdd, 0x60, 0x46, 0xb9, 0x35, 0x8b]);
pub const IID_DEVICE8: Guid = Guid::new(0x728f1fa2, 0xea11, 0x4a9f, [0x9b, 0x52, 0x9b, 0x42, 0xa4, 0x84, 0xd5, 0xc9]);
pub const IID_DEVICE9: Guid = Guid::new(0x4c80e962, 0xf032, 0x4f60, [0xbc, 0x9e, 0xeb, 0xc2, 0xcf, 0xa1, 0xd8, 0x3c]);
pub const IID_DEVICE10: Guid = Guid::new(0x517f8718, 0xaa66, 0x49f9, [0xb0, 0x2b, 0xa7, 0xab, 0x89, 0xc0, 0x60, 0x31]);
pub const IID_DEVICE11: Guid = Guid::new(0x5405c344, 0xd457, 0x444e, [0xb4, 0xdd, 0x23, 0x66, 0xe4, 0x5a, 0xee, 0x39]);
pub const IID_DEVICE_REMOVED_EXTENDED_DATA: Guid = Guid::new(0x98931d33, 0x5ae8, 0x4791, [0xaa, 0x3c, 0x1a, 0x73, 0xa2, 0x93, 0x4e, 0x71]);
pub const IID_DEVICE_REMOVED_EXTENDED_DATA1: Guid = Guid::new(0x9727a022, 0xcf1d, 0x4dda, [0x9e, 0xba, 0xef, 0xfa, 0x65, 0x3f, 0xc5, 0x06]);
pub const IID_DEVICE_REMOVED_EXTENDED_DATA2: Guid = Guid::new(0x67fc5816, 0xe4ca, 0x4915, [0xbf, 0x18, 0x42, 0x54, 0x12, 0x72, 0xda, 0x54]);
pub const IID_DEVICE_REMOVED_EXTENDED_DATA_SETTINGS: Guid =
    Guid::new(0x82bc481c, 0x6b9b, 0x4030, [0xae, 0xdb, 0x7e, 0xe3, 0xd1, 0xdf, 0x1e, 0x63]);
pub const IID_DEVICE_REMOVED_EXTENDED_DATA_SETTINGS1: Guid =
    Guid::new(0xdbd5ae51, 0x3317, 0x4f0a, [0xad, 0xf9, 0x1d, 0x7c, 0xed, 0xca, 0xae, 0x0b]);
pub const IID_RESOURCE1: Guid = Guid::new(0x9d5e227a, 0x4430, 0x4161, [0x88, 0xb3, 0x3e, 0xca, 0x6b, 0xb1, 0x6e, 0x19]);
pub const IID_RESOURCE2: Guid = Guid::new(0xbe36ec3b, 0xea85, 0x4aeb, [0xa4, 0x5a, 0xe9, 0xd7, 0x64, 0x04, 0xa4, 0x95]);
pub const IID_HEAP1: Guid = Guid::new(0x572f7389, 0x2168, 0x49e3, [0x96, 0x93, 0xd6, 0xdf, 0x58, 0x71, 0xbf, 0x6d]);
pub const IID_GRAPHICS_COMMAND_LIST3: Guid = Guid::new(0x6fda83a7, 0xb84c, 0x4e38, [0x9a, 0xc8, 0xc7, 0xbd, 0x22, 0x01, 0x6b, 0x3d]);
pub const IID_META_COMMAND: Guid = Guid::new(0xdbb84c27, 0x36ce, 0x4fc9, [0xb8, 0x01, 0xf0, 0x48, 0xc4, 0x6a, 0xc5, 0x70]);
pub const IID_GRAPHICS_COMMAND_LIST4: Guid = Guid::new(0x8754318e, 0xd3a9, 0x4541, [0x98, 0xcf, 0x64, 0x5b, 0x50, 0xdc, 0x48, 0x74]);
pub const IID_GRAPHICS_COMMAND_LIST5: Guid = Guid::new(0x55050859, 0x4024, 0x474c, [0x98, 0xcf, 0x64, 0x5b, 0x51, 0xdc, 0x48, 0x74]);
pub const IID_GRAPHICS_COMMAND_LIST6: Guid = Guid::new(0xc3827890, 0x4024, 0x474c, [0x98, 0xcf, 0x64, 0x5b, 0x51, 0xdc, 0x48, 0x74]);
pub const IID_GRAPHICS_COMMAND_LIST7: Guid = Guid::new(0xdd171223, 0x8b61, 0x4769, [0x90, 0xe3, 0x16, 0x0c, 0xcd, 0xe4, 0xe2, 0xc1]);
pub const IID_GRAPHICS_COMMAND_LIST8: Guid = Guid::new(0xee936ef9, 0x599d, 0x4d28, [0x93, 0x8e, 0x23, 0xc4, 0xad, 0x05, 0xce, 0x51]);
pub const IID_XBOX_COUNTER_SET: Guid = Guid::new(0x9598d782, 0x875d, 0x4fa0, [0xa0, 0x8e, 0xdc, 0x25, 0xec, 0x17, 0xd0, 0x2c]);
pub const IID_TOOLS: Guid = Guid::new(0x7071e1f0, 0xe84b, 0x4b33, [0x97, 0x4f, 0x12, 0xfa, 0x49, 0xde, 0x65, 0xc5]);
pub const IID_SHARING_CONTRACT: Guid = Guid::new(0x0adf7d52, 0x929c, 0x4e61, [0xad, 0xdb, 0xff, 0xed, 0x30, 0xde, 0x66, 0xef]);
pub const IID_VIRTUALIZATION_GUEST_DEVICE: Guid = Guid::new(0xbc66d368, 0x7373, 0x4943, [0x87, 0x57, 0xfc, 0x87, 0xdc, 0x79, 0xe4, 0x76]);
pub const IID_PIPELINE_LIBRARY: Guid = Guid::new(0xc64226a8, 0x9201, 0x46af, [0xb4, 0xcc, 0x53, 0xfb, 0x9f, 0xf7, 0x41, 0x4f]);
pub const IID_PIPELINE_LIBRARY1: Guid = Guid::new(0x80eabf42, 0x2568, 0x4e5e, [0xbd, 0x82, 0xc3, 0x7f, 0x86, 0x96, 0x1d, 0xc3]);
pub const IID_BLOB: Guid = Guid::new(0x8ba5fb08, 0x5195, 0x40e2, [0xac, 0x58, 0x0d, 0x98, 0x9c, 0x3a, 0x01, 0x02]);

/// The IIDs d3d12_xs exports as data, by export name.
pub static IID_EXPORTS: &[(&str, &Guid)] = &[
    ("IID_ID3D12Object", &IID_OBJECT),
    ("IID_ID3D12DeviceChild", &IID_DEVICE_CHILD),
    ("IID_ID3D12ShaderCacheSession", &IID_SHADER_CACHE_SESSION),
    ("IID_ID3D12RootSignature", &IID_ROOT_SIGNATURE),
    ("IID_ID3D12RootSignatureDeserializer", &IID_ROOT_SIGNATURE_DESERIALIZER),
    ("IID_ID3D12VersionedRootSignatureDeserializer", &IID_VERSIONED_ROOT_SIGNATURE_DESERIALIZER),
    ("IID_ID3D12Pageable", &IID_PAGEABLE),
    ("IID_ID3D12Heap", &IID_HEAP),
    ("IID_ID3D12Resource", &IID_RESOURCE),
    ("IID_ID3D12CommandAllocator", &IID_COMMAND_ALLOCATOR),
    ("IID_ID3D12Fence", &IID_FENCE),
    ("IID_ID3D12Fence1", &IID_FENCE1),
    ("IID_ID3D12PipelineState", &IID_PIPELINE_STATE),
    ("IID_ID3D12DescriptorHeap", &IID_DESCRIPTOR_HEAP),
    ("IID_ID3D12QueryHeap", &IID_QUERY_HEAP),
    ("IID_ID3D12CommandSignature", &IID_COMMAND_SIGNATURE),
    ("IID_ID3D12CommandList", &IID_COMMAND_LIST),
    ("IID_ID3D12GraphicsCommandList", &IID_GRAPHICS_COMMAND_LIST),
    ("IID_ID3D12GraphicsCommandList1", &IID_GRAPHICS_COMMAND_LIST1),
    ("IID_ID3D12GraphicsCommandList2", &IID_GRAPHICS_COMMAND_LIST2),
    ("IID_ID3D12XboxDmaCommandList", &IID_XBOX_DMA_COMMAND_LIST),
    ("IID_ID3D12CommandQueue", &IID_COMMAND_QUEUE),
    ("IID_ID3D12Device", &IID_DEVICE),
    ("IID_ID3D12Device1", &IID_DEVICE1),
    ("IID_ID3D12Device2", &IID_DEVICE2),
    ("IID_ID3D12Device3", &IID_DEVICE3),
    ("IID_ID3D12ProtectedSession", &IID_PROTECTED_SESSION),
    ("IID_ID3D12ProtectedResourceSession", &IID_PROTECTED_RESOURCE_SESSION),
    ("IID_ID3D12ProtectedResourceSession1", &IID_PROTECTED_RESOURCE_SESSION1),
    ("IID_ID3D12Device4", &IID_DEVICE4),
    ("IID_ID3D12LifetimeOwner", &IID_LIFETIME_OWNER),
    ("IID_ID3D12SwapChainAssistant", &IID_SWAP_CHAIN_ASSISTANT),
    ("IID_ID3D12LifetimeTracker", &IID_LIFETIME_TRACKER),
    ("IID_ID3D12StateObject", &IID_STATE_OBJECT),
    ("IID_ID3D12StateObjectProperties", &IID_STATE_OBJECT_PROPERTIES),
    ("IID_ID3D12Device5", &IID_DEVICE5),
    ("IID_ID3D12Device6", &IID_DEVICE6),
    ("IID_ID3D12Device7", &IID_DEVICE7),
    ("IID_ID3D12Device8", &IID_DEVICE8),
    ("IID_ID3D12Device9", &IID_DEVICE9),
    ("IID_ID3D12Device10", &IID_DEVICE10),
    ("IID_ID3D12Device11", &IID_DEVICE11),
    ("IID_ID3D12DeviceRemovedExtendedData", &IID_DEVICE_REMOVED_EXTENDED_DATA),
    ("IID_ID3D12DeviceRemovedExtendedData1", &IID_DEVICE_REMOVED_EXTENDED_DATA1),
    ("IID_ID3D12DeviceRemovedExtendedData2", &IID_DEVICE_REMOVED_EXTENDED_DATA2),
    ("IID_ID3D12DeviceRemovedExtendedDataSettings", &IID_DEVICE_REMOVED_EXTENDED_DATA_SETTINGS),
    ("IID_ID3D12DeviceRemovedExtendedDataSettings1", &IID_DEVICE_REMOVED_EXTENDED_DATA_SETTINGS1),
    ("IID_ID3D12Resource1", &IID_RESOURCE1),
    ("IID_ID3D12Resource2", &IID_RESOURCE2),
    ("IID_ID3D12Heap1", &IID_HEAP1),
    ("IID_ID3D12GraphicsCommandList3", &IID_GRAPHICS_COMMAND_LIST3),
    ("IID_ID3D12MetaCommand", &IID_META_COMMAND),
    ("IID_ID3D12GraphicsCommandList4", &IID_GRAPHICS_COMMAND_LIST4),
    ("IID_ID3D12GraphicsCommandList5", &IID_GRAPHICS_COMMAND_LIST5),
    ("IID_ID3D12GraphicsCommandList6", &IID_GRAPHICS_COMMAND_LIST6),
    ("IID_ID3D12GraphicsCommandList7", &IID_GRAPHICS_COMMAND_LIST7),
    ("IID_ID3D12GraphicsCommandList8", &IID_GRAPHICS_COMMAND_LIST8),
    ("IID_ID3D12XboxCounterSet", &IID_XBOX_COUNTER_SET),
    ("IID_ID3D12Tools", &IID_TOOLS),
    ("IID_ID3D12SharingContract", &IID_SHARING_CONTRACT),
    ("IID_ID3D12VirtualizationGuestDevice", &IID_VIRTUALIZATION_GUEST_DEVICE),
    ("IID_ID3D12PipelineLibrary", &IID_PIPELINE_LIBRARY),
    ("IID_ID3D12PipelineLibrary1", &IID_PIPELINE_LIBRARY1),
    ("IID_ID3D10Blob", &IID_BLOB),
];
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Iface {
    Device,
    CommandQueue,
    GraphicsCommandList,
    DmaCommandList,
    CommandAllocator,
    Fence,
    Resource,
    Heap,
    DescriptorHeap,
    RootSignature,
    PipelineState,
    QueryHeap,
    CommandSignature,
    Blob,
    RootSignatureDeserializer,
    VersionedRootSignatureDeserializer,
    DxgiDevice,
    DxgiAdapter,
    DxgiOutput,
    DxgiFactory,
    /// The object model's own tests: a class of no interface the Core implements, in the command
    /// signature's layout.
    #[cfg(test)]
    Test,
}

impl Iface {
    pub const COUNT: usize = 20;

    pub const ALL: [Iface; Iface::COUNT] = [
        Iface::Device,
        Iface::CommandQueue,
        Iface::GraphicsCommandList,
        Iface::DmaCommandList,
        Iface::CommandAllocator,
        Iface::Fence,
        Iface::Resource,
        Iface::Heap,
        Iface::DescriptorHeap,
        Iface::RootSignature,
        Iface::PipelineState,
        Iface::QueryHeap,
        Iface::CommandSignature,
        Iface::Blob,
        Iface::RootSignatureDeserializer,
        Iface::VersionedRootSignatureDeserializer,
        Iface::DxgiDevice,
        Iface::DxgiAdapter,
        Iface::DxgiOutput,
        Iface::DxgiFactory,
    ];

    pub fn layout(self) -> &'static Layout {
        match self {
            Iface::Device => &DEVICE,
            Iface::CommandQueue => &COMMAND_QUEUE,
            Iface::GraphicsCommandList => &GRAPHICS_COMMAND_LIST,
            Iface::DmaCommandList => &DMA_COMMAND_LIST,
            Iface::CommandAllocator => &COMMAND_ALLOCATOR,
            Iface::Fence => &FENCE,
            Iface::Resource => &RESOURCE,
            Iface::Heap => &HEAP,
            Iface::DescriptorHeap => &DESCRIPTOR_HEAP,
            Iface::RootSignature => &ROOT_SIGNATURE,
            Iface::PipelineState => &PIPELINE_STATE,
            Iface::QueryHeap => &QUERY_HEAP,
            Iface::CommandSignature => &COMMAND_SIGNATURE,
            Iface::Blob => &BLOB,
            Iface::RootSignatureDeserializer => &ROOT_SIGNATURE_DESERIALIZER,
            Iface::VersionedRootSignatureDeserializer => &VERSIONED_ROOT_SIGNATURE_DESERIALIZER,
            Iface::DxgiDevice => &DXGI_DEVICE,
            Iface::DxgiAdapter => &DXGI_ADAPTER,
            Iface::DxgiOutput => &DXGI_OUTPUT,
            Iface::DxgiFactory => &DXGI_FACTORY,
            #[cfg(test)]
            Iface::Test => &COMMAND_SIGNATURE,
        }
    }
}

/// The DXGI view of the device the console hands out: `IDXGIDevice` to `IDXGIDevice2`.
pub static DXGI_DEVICE: Layout = Layout {
    name: "IDXGIDevice",
    methods: &[
        "QueryInterface",
        "AddRef",
        "Release",
        "SetPrivateData",
        "SetPrivateDataInterface",
        "GetPrivateData",
        "GetParent",
        "GetAdapter",
        "CreateSurface",
        "QueryResourceResidency",
        "SetGPUThreadPriority",
        "GetGPUThreadPriority",
        "SetMaximumFrameLatency",
        "GetMaximumFrameLatency",
        "OfferResources",
        "ReclaimResources",
        "EnqueueSetEvent",
    ],
    iids: &[IID_DXGI_DEVICE2, IID_DXGI_DEVICE1, IID_DXGI_DEVICE, IID_DXGI_OBJECT],
};

pub static DXGI_ADAPTER: Layout = Layout {
    name: "IDXGIAdapter",
    methods: &[
        "QueryInterface",
        "AddRef",
        "Release",
        "SetPrivateData",
        "SetPrivateDataInterface",
        "GetPrivateData",
        "GetParent",
        "EnumOutputs",
        "GetDesc",
        "CheckInterfaceSupport",
        "GetDesc1",
        "GetDesc2",
    ],
    iids: &[IID_DXGI_ADAPTER2, IID_DXGI_ADAPTER1, IID_DXGI_ADAPTER, IID_DXGI_OBJECT],
};

/// The console's `IDXGIOutput`: the PC's methods, then three of its own.
pub static DXGI_OUTPUT: Layout = Layout {
    name: "IDXGIOutput",
    methods: &[
        "QueryInterface",
        "AddRef",
        "Release",
        "SetPrivateData",
        "SetPrivateDataInterface",
        "GetPrivateData",
        "GetParent",
        "GetDesc",
        "GetDisplayModeList",
        "FindClosestMatchingMode",
        "WaitForVBlank",
        "TakeOwnership",
        "ReleaseOwnership",
        "GetGammaControlCapabilities",
        "SetGammaControl",
        "GetGammaControl",
        "SetDisplaySurface",
        "GetDisplaySurfaceData",
        "GetFrameStatistics",
        "GetRefreshRate",
        "GetAspectRatio",
        "GetDisplayModeListX",
    ],
    iids: &[IID_DXGI_OUTPUT, IID_DXGI_OBJECT],
};

/// `IDXGIFactory` to `IDXGIFactory2`, the console's last.
pub static DXGI_FACTORY: Layout = Layout {
    name: "IDXGIFactory",
    methods: &[
        "QueryInterface",
        "AddRef",
        "Release",
        "SetPrivateData",
        "SetPrivateDataInterface",
        "GetPrivateData",
        "GetParent",
        "EnumAdapters",
        "MakeWindowAssociation",
        "GetWindowAssociation",
        "CreateSwapChain",
        "CreateSoftwareAdapter",
        "EnumAdapters1",
        "IsCurrent",
        "IsWindowedStereoEnabled",
        "CreateSwapChainForHwnd",
        "CreateSwapChainForCoreWindow",
        "GetSharedResourceAdapterLuid",
        "RegisterStereoStatusWindow",
        "RegisterStereoStatusEvent",
        "UnregisterStereoStatus",
        "RegisterOcclusionStatusWindow",
        "RegisterOcclusionStatusEvent",
        "UnregisterOcclusionStatus",
        "CreateSwapChainForComposition",
    ],
    iids: &[IID_DXGI_FACTORY2, IID_DXGI_FACTORY1, IID_DXGI_FACTORY, IID_DXGI_OBJECT],
};

pub static DEVICE: Layout = Layout {
    name: "ID3D12Device",
    methods: &[
        "QueryInterface",
        "AddRef",
        "Release",
        "GetPrivateData",
        "SetPrivateData",
        "SetPrivateDataInterface",
        "SetName",
        "GetNodeCount",
        "CreateCommandQueue",
        "CreateCommandAllocator",
        "CreateGraphicsPipelineState",
        "CreateComputePipelineState",
        "CreateCommandList",
        "CheckFeatureSupport",
        "CreateDescriptorHeap",
        "GetDescriptorHandleIncrementSize",
        "CreateRootSignature",
        "CreateConstantBufferView",
        "CreateShaderResourceView",
        "CreateUnorderedAccessView",
        "CreateRenderTargetView",
        "CreateDepthStencilView",
        "CreateSampler",
        "CopyDescriptors",
        "CopyDescriptorsSimple",
        "GetResourceAllocationInfo",
        "GetCustomHeapProperties",
        "CreateCommittedResource",
        "CreateHeap",
        "CreatePlacedResource",
        "CreateReservedResource",
        "CreateSharedHandle",
        "OpenSharedHandle",
        "OpenSharedHandleByName",
        "MakeResident",
        "Evict",
        "CreateFence",
        "GetDeviceRemovedReason",
        "GetCopyableFootprints",
        "CreateQueryHeap",
        "SetStablePowerState",
        "CreateCommandSignature",
        "GetResourceTiling",
        "GetAdapterLuid",
        "CreatePlacedResourceX",
        "CreateComponentPlacedResourceX",
        "CreatePlacedShaderResourceViewX",
        "CreatePlacedUnorderedAccessViewX",
        "CreateCommandQueueX",
        "SetDriverHintX",
        "SetHangCallbacksX",
        "ReportGpuHangX",
        "SetDebugFlagsX",
        "GetDebugFlagsX",
        "SetDebugCallbackX",
        "CreateDerivedGraphicsPipelineStateX",
        "SerializeGraphicsPipelineStateX",
        "DeserializeGraphicsPipelineStateX",
        "EnableManualGraphicsTLBInvalidationX",
        "GetDefaultMSAAParametersX",
        "CreateGraphicsPipelineStateX",
        "CreateSamplerX",
        "CreateComputePipelineStateX",
        "CreateDerivedComputePipelineStateX",
        "RegisterCustomFenceLocationX",
        "UnregisterCustomFenceLocationX",
        "SerializeComputePipelineStateX",
        "DeserializeComputePipelineStateX",
        "GetGpuHardwareConfigurationX",
        "SetDebugErrorFilterX",
        "CreatePlacedRawShaderResourceViewX",
        "CreatePlacedRawUnorderedAccessViewX",
        "SetGpuMemoryPriorityX",
        "CreateCommandListX",
        "RegisterPagePoolX",
        "UnregisterPagePoolX",
        "CreateCommittedResourceX",
        "CreateComponentPlacedResourceX1",
        "SetFrameIntervalX",
        "ScheduleFrameEventX",
        "WaitFrameEventX",
        "GetFrameStatisticsX",
        "CreateCounterSetX",
        "CreatePipelineLibrary",
        "SetEventOnMultipleFenceCompletion",
        "SetResidencyPriority",
        "CreatePipelineState",
        "OpenExistingHeapFromAddress",
        "OpenExistingHeapFromFileMapping",
        "EnqueueMakeResident",
        "CreateCommandList1",
        "CreateProtectedResourceSession",
        "CreateCommittedResource1",
        "CreateHeap1",
        "CreateReservedResource1",
        "GetResourceAllocationInfo1",
        "CreateLifetimeTracker",
        "RemoveDevice",
        "EnumerateMetaCommands",
        "EnumerateMetaCommandParameters",
        "CreateMetaCommand",
        "CreateStateObject",
        "GetRaytracingAccelerationStructurePrebuildInfo",
        "CheckDriverMatchingIdentifier",
        "StoreDXRStateObjectDescX_DeprecatedUnused",
        "SetBackgroundProcessingMode",
        "AddToStateObject",
        "CreateProtectedResourceSession1",
        "GetResourceAllocationInfo2",
        "CreateCommittedResource2",
        "CreatePlacedResource1",
        "CreateSamplerFeedbackUnorderedAccessViewX",
        "GetCopyableFootprints1",
        "CreateMinMipShaderResourceViewX",
        "SerializeStateObjectX",
        "DeserializeStateObjectX",
        "GetRaytracingAccelerationStructurePrebuildInfoX",
        "GetShaderResourceViewPRTLODIndexX",
        "SetShaderResourceViewPRTLODIndexX",
        "AddBlobToGpuHangDumpX",
        "RegisterPagePool2X",
        "SetShaderRecompileCallbackX",
        "SetCompileTimeShaderPdbPathX",
        "XboxReserved1",
        "CreateCommandQueue1",
        "CreateShaderCacheSession",
        "ShaderCacheControl",
        "CreateCommittedResource3",
        "CreatePlacedResource2",
        "CreateReservedResource2",
        "CreateSampler2",
        "EnableLiveDebuggingX",
        "ReportGpuHaltX",
        "CreatePlacedResourceX1",
        "CreateComponentPlacedResourceX2",
        "IsLiveDebugServerActiveX",
        "RehydrateRaytracingAccelerationStructureX",
        "ValidateAccelerationStructureBuildDescCrc32X",
        "QueryBVHStatsCPUX",
    ],
    iids: &[
        IID_DEVICE,
        IID_DEVICE1,
        IID_DEVICE2,
        IID_DEVICE3,
        IID_DEVICE4,
        IID_DEVICE5,
        IID_DEVICE6,
        IID_DEVICE7,
        IID_DEVICE8,
        IID_DEVICE9,
        IID_DEVICE10,
        IID_DEVICE11,
        IID_OBJECT,
    ],
};

pub static COMMAND_QUEUE: Layout = Layout {
    name: "ID3D12CommandQueue",
    methods: &[
        "QueryInterface",
        "AddRef",
        "Release",
        "GetPrivateData",
        "SetPrivateData",
        "SetPrivateDataInterface",
        "SetName",
        "GetDevice",
        "UpdateTileMappings",
        "CopyTileMappings",
        "ExecuteCommandLists",
        "SetMarker",
        "BeginEvent",
        "EndEvent",
        "InsertGpuMarker",
        "InsertTimingMarker",
        "Signal",
        "Wait",
        "GetTimestampFrequency",
        "GetClockCalibration",
        "PIXGpuCaptureNextFrame",
        "PIXGpuBeginCapture",
        "PIXGpuEndCapture",
        "SuspendX",
        "ResumeX",
        "SignalX",
        "InvalidateGraphicsTLBX",
        "KickoffX",
        "GetDesc",
        "CopyPageMappingsX",
        "ClearPageMappingsX",
        "CopyPageMappingsBatchX",
        "PresentX",
        "SetHDRToneMapperX",
        "Signal2X",
        "ExecuteCommandLists2X",
        "EnableLiveDebuggingX",
        "WaitX",
    ],
    iids: &[IID_COMMAND_QUEUE, IID_PAGEABLE, IID_DEVICE_CHILD, IID_OBJECT],
};

pub static GRAPHICS_COMMAND_LIST: Layout = Layout {
    name: "ID3D12GraphicsCommandList",
    methods: &[
        "QueryInterface",
        "AddRef",
        "Release",
        "GetPrivateData",
        "SetPrivateData",
        "SetPrivateDataInterface",
        "SetName",
        "GetDevice",
        "GetType",
        "Close",
        "Reset",
        "ClearState",
        "DrawInstanced",
        "DrawIndexedInstanced",
        "Dispatch",
        "CopyBufferRegion",
        "CopyTextureRegion",
        "CopyResource",
        "CopyTiles",
        "ResolveSubresource",
        "IASetPrimitiveTopology",
        "RSSetViewports",
        "RSSetScissorRects",
        "OMSetBlendFactor",
        "OMSetStencilRef",
        "SetPipelineState",
        "ResourceBarrier",
        "ExecuteBundle",
        "BeginQuery",
        "EndQuery",
        "ResolveQueryData",
        "SetPredication",
        "SetDescriptorHeaps",
        "SetComputeRootSignature",
        "SetGraphicsRootSignature",
        "SetComputeRootDescriptorTable",
        "SetGraphicsRootDescriptorTable",
        "SetComputeRoot32BitConstant",
        "SetGraphicsRoot32BitConstant",
        "SetComputeRoot32BitConstants",
        "SetGraphicsRoot32BitConstants",
        "SetComputeRootConstantBufferView",
        "SetGraphicsRootConstantBufferView",
        "SetComputeRootShaderResourceView",
        "SetGraphicsRootShaderResourceView",
        "SetComputeRootUnorderedAccessView",
        "SetGraphicsRootUnorderedAccessView",
        "IASetIndexBuffer",
        "IASetVertexBuffers",
        "SOSetTargets",
        "OMSetRenderTargets",
        "ClearDepthStencilView",
        "ClearRenderTargetView",
        "ClearUnorderedAccessViewUint",
        "ClearUnorderedAccessViewFloat",
        "DiscardResource",
        "SetMarker",
        "BeginEvent",
        "EndEvent",
        "InsertGpuMarker",
        "InsertTimingMarker",
        "ExecuteIndirect",
        "CopyMemoryToMemoryX",
        "FillMemoryWith32BitValueX",
        "FillMemoryWith64BitValueX",
        "FillMemoryWith128BitValueX",
        "SetOcclusionQueryControlX",
        "SetPerfectOcclusionQueriesX",
        "SetHiStencilControlX",
        "FlushPipelineX",
        "OMSetDepthBoundsX",
        "Write32BitValueBottomOfPipeX",
        "Write64BitValueBottomOfPipeX",
        "Wait32BitValueX",
        "Wait64BitValueX",
        "SetPixelShaderDepthForceZOrderX",
        "ExecuteIndirectBundleX",
        "SetupOrderedAppendCounterX",
        "WriteGDSX",
        "ReadGDSX",
        "DispatchX",
        "SetHiStencilStateX",
        "RSSetMSAAParametersX",
        "DrawIndexedX",
        "NopX",
        "CopyTextureRegionX",
        "CopyResourceX",
        "Deprecated_SetPredicationBufferX",
        "Deprecated_AdvancePredicationX",
        "ExecuteCommandListsX",
        "Write32BitValueTopOfPipeX",
        "Write64BitValueTopOfPipeX",
        "Write32BitValueBottomOfShaderX",
        "GetExecutionCommandSizeX",
        "CloseBundleX",
        "KickoffX",
        "RSSetDepthBiasX",
        "SetGraphicsShaderLimitsX",
        "SetComputeShaderLimitsX",
        "SetResourceCompressionStateX",
        "DispatchMeshX",
        "DriverHintX",
        "StartCountersX",
        "SampleCountersX",
        "StopCountersX",
        "SetDeferredPrimitiveBatchBinningX",
        "DeferredPrimitiveBreakBatchX",
        "AtomicCopyBufferUINT",
        "AtomicCopyBufferUINT64",
        "OMSetDepthBounds",
        "SetSamplePositions",
        "ResolveSubresourceRegion",
        "SetViewInstanceMask",
        "WriteBufferImmediate",
        "SetProtectedResourceSession",
        "BeginRenderPass",
        "EndRenderPass",
        "InitializeMetaCommand",
        "ExecuteMetaCommand",
        "BuildRaytracingAccelerationStructure",
        "EmitRaytracingAccelerationStructurePostbuildInfo",
        "CopyRaytracingAccelerationStructure",
        "SetPipelineState1",
        "DispatchRays",
        "CpuValidateResultX",
        "BuildRaytracingAccelerationStructureFromCanonicalBVH",
        "RSSetShadingRate",
        "RSSetShadingRateImage",
        "RSSetShadingRateX",
        "DispatchMesh",
        "BuildRaytracingAccelerationStructureBatchedX",
        "SyncTopOfPipeX",
        "SyncBottomOfPipeX",
        "BuildRaytracingAccelerationStructureBatched2X",
        "DispatchRaysX",
        "PrefetchMemoryX",
        "PrefetchPipelineStateX",
        "Write32BitValueBottomOfPipe2X",
        "Write64BitValueBottomOfPipe2X",
        "ResetX",
        "ResourceBarrierX",
        "SetShaderScratchSpaceX",
        "OMSetSampleMaskX",
        "WritePRTLODStatisticsX",
        "EnableLiveDebuggingX",
        "SetComputeShaderLaunchParametersX",
        "Barrier",
        "OMSetFrontAndBackStencilRef",
        "AllocateFromCommandAllocatorX",
        "RehydrateRaytracingAccelerationStructureBatchedX",
    ],
    iids: &[
        IID_COMMAND_LIST,
        IID_GRAPHICS_COMMAND_LIST,
        IID_GRAPHICS_COMMAND_LIST1,
        IID_GRAPHICS_COMMAND_LIST2,
        IID_GRAPHICS_COMMAND_LIST3,
        IID_GRAPHICS_COMMAND_LIST4,
        IID_GRAPHICS_COMMAND_LIST5,
        IID_GRAPHICS_COMMAND_LIST6,
        IID_GRAPHICS_COMMAND_LIST7,
        IID_GRAPHICS_COMMAND_LIST8,
        IID_DEVICE_CHILD,
        IID_OBJECT,
    ],
};

pub static DMA_COMMAND_LIST: Layout = Layout {
    name: "ID3D12XboxDmaCommandList",
    methods: &[
        "QueryInterface",
        "AddRef",
        "Release",
        "GetPrivateData",
        "SetPrivateData",
        "SetPrivateDataInterface",
        "SetName",
        "GetDevice",
        "GetType",
        "Close",
        "Reset",
        "CopyBufferRegion",
        "CopyTextureRegion",
        "CopyResource",
        "CopyTiles",
        "ResourceBarrier",
        "BeginQuery",
        "EndQuery",
        "ResolveQueryData",
        "SetMarker",
        "BeginEvent",
        "EndEvent",
        "InsertGpuMarker",
        "InsertTimingMarker",
        "CopyMemoryToMemoryX",
        "FillMemoryWith32BitValueX",
        "Write64BitValueBottomOfPipeX",
        "Wait64BitValueX",
        "CopyLastErrorCodeToMemoryX",
        "LZDecompressMemoryX",
        "LZCompressMemoryX",
        "JPEGDecodeMemoryX",
        "EnqueueDwordsX",
        "KickoffX",
    ],
    iids: &[IID_XBOX_DMA_COMMAND_LIST, IID_COMMAND_LIST, IID_DEVICE_CHILD, IID_OBJECT],
};

pub static COMMAND_ALLOCATOR: Layout = Layout {
    name: "ID3D12CommandAllocator",
    methods: &[
        "QueryInterface",
        "AddRef",
        "Release",
        "GetPrivateData",
        "SetPrivateData",
        "SetPrivateDataInterface",
        "SetName",
        "GetDevice",
        "Reset",
        "SetAllocatorCallbackX",
    ],
    iids: &[IID_COMMAND_ALLOCATOR, IID_PAGEABLE, IID_DEVICE_CHILD, IID_OBJECT],
};

pub static FENCE: Layout = Layout {
    name: "ID3D12Fence",
    methods: &[
        "QueryInterface",
        "AddRef",
        "Release",
        "GetPrivateData",
        "SetPrivateData",
        "SetPrivateDataInterface",
        "SetName",
        "GetDevice",
        "GetCompletedValue",
        "SetEventOnCompletion",
        "Signal",
        "GetCreationFlags",
        "GetGpuAddressX",
    ],
    iids: &[IID_FENCE, IID_FENCE1, IID_PAGEABLE, IID_DEVICE_CHILD, IID_OBJECT],
};

pub static RESOURCE: Layout = Layout {
    name: "ID3D12Resource",
    methods: &[
        "QueryInterface",
        "AddRef",
        "Release",
        "GetPrivateData",
        "SetPrivateData",
        "SetPrivateDataInterface",
        "SetName",
        "GetDevice",
        "Map",
        "Unmap",
        "GetDesc",
        "GetGPUVirtualAddress",
        "WriteToSubresource",
        "ReadFromSubresource",
        "GetHeapProperties",
        "GetPlacementDescX",
        "GetValidationFlagsX",
        "SetValidationFlagsX",
        "GetProtectedResourceSession",
        "GetDesc1",
    ],
    iids: &[IID_RESOURCE, IID_RESOURCE1, IID_RESOURCE2, IID_PAGEABLE, IID_DEVICE_CHILD, IID_OBJECT],
};

pub static HEAP: Layout = Layout {
    name: "ID3D12Heap",
    methods: &[
        "QueryInterface",
        "AddRef",
        "Release",
        "GetPrivateData",
        "SetPrivateData",
        "SetPrivateDataInterface",
        "SetName",
        "GetDevice",
        "GetDesc",
        "GetProtectedResourceSession",
        "GetGpuAddressX",
    ],
    iids: &[IID_HEAP, IID_HEAP1, IID_PAGEABLE, IID_DEVICE_CHILD, IID_OBJECT],
};

pub static DESCRIPTOR_HEAP: Layout = Layout {
    name: "ID3D12DescriptorHeap",
    methods: &[
        "QueryInterface",
        "AddRef",
        "Release",
        "GetPrivateData",
        "SetPrivateData",
        "SetPrivateDataInterface",
        "SetName",
        "GetDevice",
        "GetDesc",
        "GetCPUDescriptorHandleForHeapStart",
        "GetGPUDescriptorHandleForHeapStart",
        "GetSamplerBorderColorTableX",
    ],
    iids: &[IID_DESCRIPTOR_HEAP, IID_PAGEABLE, IID_DEVICE_CHILD, IID_OBJECT],
};

pub static ROOT_SIGNATURE: Layout = Layout {
    name: "ID3D12RootSignature",
    methods: &[
        "QueryInterface",
        "AddRef",
        "Release",
        "GetPrivateData",
        "SetPrivateData",
        "SetPrivateDataInterface",
        "SetName",
        "GetDevice",
        "GetComputeDescriptorX",
    ],
    iids: &[IID_ROOT_SIGNATURE, IID_DEVICE_CHILD, IID_OBJECT],
};

pub static PIPELINE_STATE: Layout = Layout {
    name: "ID3D12PipelineState",
    methods: &[
        "QueryInterface",
        "AddRef",
        "Release",
        "GetPrivateData",
        "SetPrivateData",
        "SetPrivateDataInterface",
        "SetName",
        "GetDevice",
        "GetCachedBlob",
        "GetGraphicsDesc",
        "GetComputeDesc",
        "GetInformationX",
        "SetOptionX",
        "PatchShadersX",
    ],
    iids: &[IID_PIPELINE_STATE, IID_PAGEABLE, IID_DEVICE_CHILD, IID_OBJECT],
};

pub static QUERY_HEAP: Layout = Layout {
    name: "ID3D12QueryHeap",
    methods: &[
        "QueryInterface",
        "AddRef",
        "Release",
        "GetPrivateData",
        "SetPrivateData",
        "SetPrivateDataInterface",
        "SetName",
        "GetDevice",
    ],
    iids: &[IID_QUERY_HEAP, IID_PAGEABLE, IID_DEVICE_CHILD, IID_OBJECT],
};

pub static COMMAND_SIGNATURE: Layout = Layout {
    name: "ID3D12CommandSignature",
    methods: &[
        "QueryInterface",
        "AddRef",
        "Release",
        "GetPrivateData",
        "SetPrivateData",
        "SetPrivateDataInterface",
        "SetName",
        "GetDevice",
    ],
    iids: &[IID_COMMAND_SIGNATURE, IID_PAGEABLE, IID_DEVICE_CHILD, IID_OBJECT],
};

pub static BLOB: Layout = Layout {
    name: "ID3D10Blob",
    methods: &["QueryInterface", "AddRef", "Release", "GetBufferPointer", "GetBufferSize"],
    iids: &[IID_BLOB],
};

pub static ROOT_SIGNATURE_DESERIALIZER: Layout = Layout {
    name: "ID3D12RootSignatureDeserializer",
    methods: &["QueryInterface", "AddRef", "Release", "GetRootSignature"],
    iids: &[IID_ROOT_SIGNATURE_DESERIALIZER],
};

pub static VERSIONED_ROOT_SIGNATURE_DESERIALIZER: Layout = Layout {
    name: "ID3D12VersionedRootSignatureDeserializer",
    methods: &["QueryInterface", "AddRef", "Release", "GetRootSignatureDescAtVersion", "GetUnconvertedRootSignatureDesc"],
    iids: &[IID_VERSIONED_ROOT_SIGNATURE_DESERIALIZER],
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xs::com::MAX_SLOTS;

    #[test]
    fn every_layout_has_unique_names_and_fits_the_trap_table() {
        for iface in Iface::ALL {
            let l = iface.layout();
            assert!(l.methods.len() <= MAX_SLOTS, "{}", l.name);
            for (i, m) in l.methods.iter().enumerate() {
                assert_eq!(l.slot(m), Some(i), "{} has {m} twice", l.name);
            }
            assert_eq!(&l.methods[..3], &["QueryInterface", "AddRef", "Release"], "{}", l.name);
        }
    }

    #[test]
    fn slot_counts_and_anchors_are_the_gdk_261000_ones() {
        let counts: Vec<(Iface, usize)> = Iface::ALL.iter().map(|&i| (i, i.layout().methods.len())).collect();
        assert_eq!(
            counts,
            vec![
                (Iface::Device, 139),
                (Iface::CommandQueue, 38),
                (Iface::GraphicsCommandList, 150),
                (Iface::DmaCommandList, 34),
                (Iface::CommandAllocator, 10),
                (Iface::Fence, 13),
                (Iface::Resource, 20),
                (Iface::Heap, 11),
                (Iface::DescriptorHeap, 12),
                (Iface::RootSignature, 9),
                (Iface::PipelineState, 14),
                (Iface::QueryHeap, 8),
                (Iface::CommandSignature, 8),
                (Iface::Blob, 5),
                (Iface::RootSignatureDeserializer, 4),
                (Iface::VersionedRootSignatureDeserializer, 5),
                (Iface::DxgiDevice, 17),
                (Iface::DxgiAdapter, 12),
                (Iface::DxgiOutput, 22),
                (Iface::DxgiFactory, 25),
            ]
        );
        let anchors = [
            (&DEVICE, "GetNodeCount", 7),
            (&DEVICE, "CreatePlacedResourceX", 44),
            (&DEVICE, "CreateCommandQueueX", 48),
            (&DEVICE, "CreateCommandListX", 73),
            (&DEVICE, "SetFrameIntervalX", 78),
            (&DEVICE, "WaitFrameEventX", 80),
            (&DEVICE, "CreatePipelineLibrary", 83),
            (&DEVICE, "QueryBVHStatsCPUX", 138),
            (&COMMAND_QUEUE, "ExecuteCommandLists", 10),
            (&COMMAND_QUEUE, "Signal", 16),
            (&COMMAND_QUEUE, "SignalX", 25),
            (&COMMAND_QUEUE, "KickoffX", 27),
            (&COMMAND_QUEUE, "GetDesc", 28),
            (&COMMAND_QUEUE, "PresentX", 32),
            (&COMMAND_QUEUE, "WaitX", 37),
            (&GRAPHICS_COMMAND_LIST, "ResourceBarrier", 26),
            (&GRAPHICS_COMMAND_LIST, "ClearRenderTargetView", 52),
            (&GRAPHICS_COMMAND_LIST, "InsertGpuMarker", 59),
            (&GRAPHICS_COMMAND_LIST, "CopyTextureRegionX", 85),
            (&GRAPHICS_COMMAND_LIST, "KickoffX", 95),
            (&GRAPHICS_COMMAND_LIST, "AtomicCopyBufferUINT", 107),
            (&GRAPHICS_COMMAND_LIST, "RehydrateRaytracingAccelerationStructureBatchedX", 149),
            (&DMA_COMMAND_LIST, "CopyBufferRegion", 11),
            (&DMA_COMMAND_LIST, "KickoffX", 33),
            (&FENCE, "GetGpuAddressX", 12),
            (&DESCRIPTOR_HEAP, "GetSamplerBorderColorTableX", 11),
            (&RESOURCE, "GetDesc1", 19),
            (&BLOB, "GetBufferSize", 4),
        ];
        for (layout, method, slot) in anchors {
            assert_eq!(layout.slot(method), Some(slot), "{}::{method}", layout.name);
        }
    }

    #[test]
    fn the_unmarked_edition_moves_what_follows_the_markers_two_slots_down() {
        let moved = [
            (&COMMAND_QUEUE, "ExecuteCommandLists", 10, 10),
            (&COMMAND_QUEUE, "Signal", 16, 14),
            (&COMMAND_QUEUE, "GetDesc", 28, 26),
            (&COMMAND_QUEUE, "SignalX", 25, 23),
            (&COMMAND_QUEUE, "PresentX", 32, 30),
            (&COMMAND_QUEUE, "WaitX", 37, 35),
            (&GRAPHICS_COMMAND_LIST, "ClearRenderTargetView", 52, 52),
            (&GRAPHICS_COMMAND_LIST, "ExecuteIndirect", 61, 59),
            (&GRAPHICS_COMMAND_LIST, "CopyResourceX", 86, 84),
            (&GRAPHICS_COMMAND_LIST, "ResetX", 139, 137),
            (&DMA_COMMAND_LIST, "CopyBufferRegion", 11, 11),
        ];
        for (layout, method, marked, unmarked) in moved {
            assert_eq!(layout.slot_in(method, Edition::Marked), Some(marked), "{}::{method}", layout.name);
            assert_eq!(layout.slot_in(method, Edition::Unmarked), Some(unmarked), "{}::{method}", layout.name);
        }
        for iface in Iface::ALL {
            let l = iface.layout();
            let markers = l.methods.iter().filter(|m| MARKERS.contains(m)).count();
            assert!(markers == 0 || markers == 2, "{}", l.name);
            assert_eq!(l.methods_in(Edition::Unmarked).len(), l.methods.len() - markers, "{}", l.name);
            assert_eq!(l.methods_in(Edition::Marked), l.methods, "{}", l.name);
        }
        assert_eq!(GRAPHICS_COMMAND_LIST.slot_in("InsertGpuMarker", Edition::Unmarked), None);
    }

    #[test]
    fn the_edition_comes_from_the_xbld_section() {
        let section = b"\0\0_xbld_edition_sdktype=GXDK,241000\0_xbld_other=1\0";
        assert_eq!(Edition::gdk_of_xbld(section), Some(241000));
        assert_eq!(Edition::of_gdk(241000), Edition::Unmarked);
        assert_eq!(format!("{IID_COMMAND_QUEUE:?}"), "{0ec870a6-5d7e-4c22-8cfc-5baae07616ed} IID_ID3D12CommandQueue");
        assert_eq!(format!("{:?}", Guid::new(1, 2, 3, [4; 8])), "{00000001-0002-0003-0404-040404040404}");
        assert_eq!(Edition::of_gdk(250400), Edition::Marked);
        assert_eq!(Edition::of_gdk(261000), Edition::Marked);
        assert_eq!(Edition::gdk_of_xbld(b"_xbld_edition_sdktype=GXDK,"), None);
        assert_eq!(Edition::gdk_of_xbld(b"nothing here"), None);
    }

    #[test]
    fn the_console_iids_that_differ_from_the_pc() {
        assert_eq!(IID_DEVICE8.data1, 0x728f1fa2);
        assert_eq!(IID_GRAPHICS_COMMAND_LIST5.data4, [0x98, 0xcf, 0x64, 0x5b, 0x51, 0xdc, 0x48, 0x74]);
        assert_eq!(IID_GRAPHICS_COMMAND_LIST6.data1, 0xc3827890);
        assert_eq!(IID_DEVICE.data4, [0xbe, 0x54, 0x18, 0x21, 0x33, 0x9b, 0x85, 0xf7]);
        let names: Vec<&str> = IID_EXPORTS.iter().map(|(n, _)| *n).collect();
        for n in [
            "IID_ID3D12Device",
            "IID_ID3D12CommandQueue",
            "IID_ID3D12GraphicsCommandList",
            "IID_ID3D12XboxDmaCommandList",
            "IID_ID3D12Fence",
        ] {
            assert!(names.contains(&n), "{n}");
        }
    }
}
