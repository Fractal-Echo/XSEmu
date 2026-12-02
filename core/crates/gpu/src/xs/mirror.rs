//! The D3D12 descriptions of the mirror's plans ([`super::translate`]): the read view's SRV, the
//! write twin's UAV, a host sampler, and the null views a slot holds when its descriptor names
//! nothing the host can view.

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_R32_TYPELESS};

use super::translate::{Sampler, Tex, TexDim, View};

/// A null view's description: a raw buffer, which every resource type reads as zeros.
pub fn null_srv() -> D3D12_SHADER_RESOURCE_VIEW_DESC {
    raw_srv(0, 0)
}

pub fn null_uav() -> D3D12_UNORDERED_ACCESS_VIEW_DESC {
    D3D12_UNORDERED_ACCESS_VIEW_DESC {
        Format: DXGI_FORMAT_R32_TYPELESS,
        ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
        Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
            Buffer: D3D12_BUFFER_UAV { Flags: D3D12_BUFFER_UAV_FLAG_RAW, ..Default::default() },
        },
    }
}

fn raw_srv(first_byte: u64, bytes: u64) -> D3D12_SHADER_RESOURCE_VIEW_DESC {
    D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R32_TYPELESS,
        ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Buffer: D3D12_BUFFER_SRV {
                FirstElement: first_byte / 4,
                NumElements: (bytes / 4) as u32,
                StructureByteStride: 0,
                Flags: D3D12_BUFFER_SRV_FLAG_RAW,
            },
        },
    }
}

/// The SRV of a read view; none for [`View::Null`].
pub fn srv(view: View) -> Option<D3D12_SHADER_RESOURCE_VIEW_DESC> {
    Some(match view {
        View::Null => return None,
        View::Raw { first_byte, bytes } => raw_srv(first_byte, bytes),
        View::Typed { format, first, count, mapping } => D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT(format as i32),
            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
            Shader4ComponentMapping: mapping,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_SRV {
                    FirstElement: first,
                    NumElements: count,
                    StructureByteStride: 0,
                    Flags: D3D12_BUFFER_SRV_FLAG_NONE,
                },
            },
        },
        View::Texture(t) => texture_srv(&t),
    })
}

fn texture_srv(t: &Tex) -> D3D12_SHADER_RESOURCE_VIEW_DESC {
    let (dimension, anonymous) = match t.dim {
        TexDim::D1 => (
            D3D12_SRV_DIMENSION_TEXTURE1D,
            D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture1D: D3D12_TEX1D_SRV { MostDetailedMip: t.first_mip, MipLevels: t.mips, ResourceMinLODClamp: t.min_lod },
            },
        ),
        TexDim::D1Array => (
            D3D12_SRV_DIMENSION_TEXTURE1DARRAY,
            D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture1DArray: D3D12_TEX1D_ARRAY_SRV {
                    MostDetailedMip: t.first_mip,
                    MipLevels: t.mips,
                    FirstArraySlice: t.first_slice,
                    ArraySize: t.slices,
                    ResourceMinLODClamp: t.min_lod,
                },
            },
        ),
        TexDim::D2 => (
            D3D12_SRV_DIMENSION_TEXTURE2D,
            D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D12_TEX2D_SRV {
                    MostDetailedMip: t.first_mip,
                    MipLevels: t.mips,
                    PlaneSlice: t.plane,
                    ResourceMinLODClamp: t.min_lod,
                },
            },
        ),
        TexDim::D2Array => (
            D3D12_SRV_DIMENSION_TEXTURE2DARRAY,
            D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2DArray: D3D12_TEX2D_ARRAY_SRV {
                    MostDetailedMip: t.first_mip,
                    MipLevels: t.mips,
                    FirstArraySlice: t.first_slice,
                    ArraySize: t.slices,
                    PlaneSlice: t.plane,
                    ResourceMinLODClamp: t.min_lod,
                },
            },
        ),
        TexDim::D2Ms => (D3D12_SRV_DIMENSION_TEXTURE2DMS, D3D12_SHADER_RESOURCE_VIEW_DESC_0 { Texture2DMS: D3D12_TEX2DMS_SRV::default() }),
        TexDim::D2MsArray => (
            D3D12_SRV_DIMENSION_TEXTURE2DMSARRAY,
            D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2DMSArray: D3D12_TEX2DMS_ARRAY_SRV { FirstArraySlice: t.first_slice, ArraySize: t.slices },
            },
        ),
        TexDim::D3 => (
            D3D12_SRV_DIMENSION_TEXTURE3D,
            D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture3D: D3D12_TEX3D_SRV { MostDetailedMip: t.first_mip, MipLevels: t.mips, ResourceMinLODClamp: t.min_lod },
            },
        ),
        TexDim::Cube => (
            D3D12_SRV_DIMENSION_TEXTURECUBE,
            D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                TextureCube: D3D12_TEXCUBE_SRV { MostDetailedMip: t.first_mip, MipLevels: t.mips, ResourceMinLODClamp: t.min_lod },
            },
        ),
        TexDim::CubeArray => (
            D3D12_SRV_DIMENSION_TEXTURECUBEARRAY,
            D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                TextureCubeArray: D3D12_TEXCUBE_ARRAY_SRV {
                    MostDetailedMip: t.first_mip,
                    MipLevels: t.mips,
                    First2DArrayFace: t.first_slice,
                    NumCubes: t.slices / 6,
                    ResourceMinLODClamp: t.min_lod,
                },
            },
        ),
    };
    D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT(t.format as i32),
        ViewDimension: dimension,
        Shader4ComponentMapping: t.mapping,
        Anonymous: anonymous,
    }
}

/// The UAV of a write view; none for [`View::Null`] and for views a UAV can't be (MSAA, cubes).
pub fn uav(view: View) -> Option<D3D12_UNORDERED_ACCESS_VIEW_DESC> {
    let buffer = |format: DXGI_FORMAT, first: u64, count: u32, flags| D3D12_UNORDERED_ACCESS_VIEW_DESC {
        Format: format,
        ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
        Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
            Buffer: D3D12_BUFFER_UAV {
                FirstElement: first,
                NumElements: count,
                StructureByteStride: 0,
                CounterOffsetInBytes: 0,
                Flags: flags,
            },
        },
    };
    Some(match view {
        View::Null => return None,
        View::Raw { first_byte, bytes } => buffer(DXGI_FORMAT_R32_TYPELESS, first_byte / 4, (bytes / 4) as u32, D3D12_BUFFER_UAV_FLAG_RAW),
        View::Typed { format, first, count, .. } => buffer(DXGI_FORMAT(format as i32), first, count, D3D12_BUFFER_UAV_FLAG_NONE),
        View::Texture(t) => {
            let (dimension, anonymous) = match t.dim {
                TexDim::D1 => (
                    D3D12_UAV_DIMENSION_TEXTURE1D,
                    D3D12_UNORDERED_ACCESS_VIEW_DESC_0 { Texture1D: D3D12_TEX1D_UAV { MipSlice: t.first_mip } },
                ),
                TexDim::D1Array => (
                    D3D12_UAV_DIMENSION_TEXTURE1DARRAY,
                    D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                        Texture1DArray: D3D12_TEX1D_ARRAY_UAV {
                            MipSlice: t.first_mip,
                            FirstArraySlice: t.first_slice,
                            ArraySize: t.slices,
                        },
                    },
                ),
                TexDim::D2 => (
                    D3D12_UAV_DIMENSION_TEXTURE2D,
                    D3D12_UNORDERED_ACCESS_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_UAV { MipSlice: t.first_mip, PlaneSlice: 0 } },
                ),
                TexDim::D2Array => (
                    D3D12_UAV_DIMENSION_TEXTURE2DARRAY,
                    D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                        Texture2DArray: D3D12_TEX2D_ARRAY_UAV {
                            MipSlice: t.first_mip,
                            FirstArraySlice: t.first_slice,
                            ArraySize: t.slices,
                            PlaneSlice: 0,
                        },
                    },
                ),
                TexDim::D3 => (
                    D3D12_UAV_DIMENSION_TEXTURE3D,
                    D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                        Texture3D: D3D12_TEX3D_UAV { MipSlice: t.first_mip, FirstWSlice: t.first_slice, WSize: t.slices },
                    },
                ),
                TexDim::D2Ms | TexDim::D2MsArray | TexDim::Cube | TexDim::CubeArray => return None,
            };
            D3D12_UNORDERED_ACCESS_VIEW_DESC { Format: DXGI_FORMAT(t.format as i32), ViewDimension: dimension, Anonymous: anonymous }
        }
    })
}

/// The format a write view writes in, if typed: the host must support typed UAVs of it.
pub fn typed_format(view: View) -> Option<u32> {
    match view {
        View::Typed { format, .. } => Some(format),
        View::Texture(t) => Some(t.format),
        _ => None,
    }
}

pub fn sampler(s: &Sampler) -> D3D12_SAMPLER_DESC {
    D3D12_SAMPLER_DESC {
        Filter: D3D12_FILTER(s.filter as i32),
        AddressU: D3D12_TEXTURE_ADDRESS_MODE(s.address[0] as i32),
        AddressV: D3D12_TEXTURE_ADDRESS_MODE(s.address[1] as i32),
        AddressW: D3D12_TEXTURE_ADDRESS_MODE(s.address[2] as i32),
        MipLODBias: s.mip_lod_bias,
        MaxAnisotropy: s.max_anisotropy,
        ComparisonFunc: D3D12_COMPARISON_FUNC(s.comparison as i32),
        BorderColor: s.border,
        MinLOD: s.min_lod,
        MaxLOD: s.max_lod,
    }
}
