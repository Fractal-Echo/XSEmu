//! Compute pipelines run in parts (`xsemu_shader::translate::split`): a program the host refuses whole with
//! `E_OUTOFMEMORY` (`gpu.split_programs`), or one whose DXIL is past `gpu.split_above_kib` before it is tried whole, is
//! cut into parts, each compiled as its own host pipeline against [`split_root`]. A dispatch of it runs the parts back
//! to back on the same list, the same groups each time, with a UAV barrier between, and hands registers and LDS on
//! through a scratch buffer of the list's allocator (`Allocator::gather_chunk`), dropped at its reset. Each part is
//! given the header its translation reads at `b2`: the groups, how many the scratch holds and the first it holds. A
//! direct dispatch whose groups don't all fit in [`SCRATCH_BYTES`] runs the parts again for each run of groups that
//! does; an indirect one, whose groups are on the GPU, holds the groups that fit there and its parts read the groups
//! from the arguments the host's `ExecuteIndirect` reads, bound as `t0, space 101`, one command a call.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

#[cfg(windows)]
use windows::Win32::Graphics::Direct3D::ID3DBlob;
#[cfg(windows)]
use windows::Win32::Graphics::Direct3D12::*;
#[cfg(windows)]
use xsemu_shader::binding::{BINDINGS, SPACE, USER_DATA};
#[cfg(windows)]
use xsemu_shader::container::NativeProgram;
#[cfg(windows)]
use xsemu_shader::translate::Known;
#[cfg(windows)]
use xsemu_shader::translate::split::{self, HEADER_REGISTER, SPLIT_SPACE};

#[cfg(windows)]
use super::com::E_FAIL;

static ON: AtomicBool = AtomicBool::new(true);
static ABOVE_KIB: AtomicU32 = AtomicU32::new(0);

/// Runs a compute program the host refuses whole in parts from now on (`gpu.split_programs`).
pub fn set_on(on: bool) {
    ON.store(on, Ordering::Relaxed);
}

pub fn on() -> bool {
    ON.load(Ordering::Relaxed)
}

/// Cuts a compute program whose DXIL is past `kib` KiB into parts before trying it whole (`gpu.split_above_kib`); 0
/// never does.
pub fn set_above_kib(kib: u32) {
    ABOVE_KIB.store(kib, Ordering::Relaxed);
}

/// Whether a program of `dxil` bytes translated from `code` is cut into parts before it is tried whole.
pub fn ahead(dxil: usize, code: &[u32]) -> bool {
    let kib = ABOVE_KIB.load(Ordering::Relaxed);
    #[cfg(test)]
    if FORCED.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|c| c == code) {
        return true;
    }
    let _ = code;
    on() && kib > 0 && dxil > kib as usize * 1024
}

/// Programs the tests cut into parts ahead, by their code.
#[cfg(test)]
pub static FORCED: std::sync::Mutex<Vec<Vec<u32>>> = std::sync::Mutex::new(Vec::new());

#[cfg(test)]
pub static HELD: std::sync::Mutex<Vec<(windows::Win32::Graphics::Direct3D12::ID3D12Resource, [u32; 8])>> =
    std::sync::Mutex::new(Vec::new());

/// Compute programs run in parts so far.
pub static CUT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The most scratch one run of a dispatch's groups takes.
pub const SCRATCH_BYTES: u64 = 256 << 20;

/// How many parts a program is cut into, in turn, until the host takes every part: from the first that leaves each
/// part about [`PART_BYTES`] of the whole program's DXIL.
#[cfg(any(windows, test))]
const PIECES: [usize; 6] = [2, 3, 4, 6, 8, 12];

/// The DXIL a part is aimed at. The RTX 3080 took parts of 64-200 KiB of the 7,536-dword compute program and refused
/// ones of 175-300 KiB, so a part's size alone doesn't decide it; past the first count tried, more parts are tried.
#[cfg(any(windows, test))]
const PART_BYTES: usize = 128 << 10;

/// The part counts [`build`] tries for a program whose whole DXIL is `whole` bytes.
#[cfg(any(windows, test))]
fn pieces(whole: usize) -> &'static [usize] {
    let first = PIECES.iter().position(|&p| whole.div_ceil(p) <= PART_BYTES).unwrap_or(PIECES.len() - 1);
    &PIECES[first..]
}

/// The parts of a compute program, each a host pipeline against `root`.
#[cfg(windows)]
pub struct Parts {
    pub root: ID3D12RootSignature,
    pub pipelines: Vec<ID3D12PipelineState>,
    /// Scratch bytes a group takes.
    pub group_bytes: u64,
}

/// Where a dispatch's groups come from: counted on the CPU, or an indirect dispatch's arguments at the GPU address the
/// host reads them from.
#[derive(Clone, Copy, Debug)]
pub enum Launch {
    Groups([u32; 3]),
    Indirect { args: u64, max: u32 },
}

#[cfg(windows)]
impl Parts {
    /// The header each run of a dispatch's parts reads ([`runs`]).
    pub fn runs(&self, launch: Launch) -> Result<Vec<[u32; 8]>, String> {
        runs(self.group_bytes, launch)
    }

    /// The scratch bytes one run takes.
    pub fn scratch_bytes(&self, header: &[u32; 8]) -> u64 {
        (u64::from(header[2]) * self.group_bytes).max(4)
    }
}

/// The header each run of a dispatch's parts reads, for parts of `group_bytes` a group: the groups each run holds (`cap` from `first`), no more than a direct dispatch
/// has, so its scratch fits in [`SCRATCH_BYTES`]. `Err` for an indirect dispatch the parts can't run.
#[cfg(any(windows, test))]
fn runs(group_bytes: u64, launch: Launch) -> Result<Vec<[u32; 8]>, String> {
    let cap = (SCRATCH_BYTES / group_bytes.max(1)).clamp(1, u64::from(u32::MAX)) as u32;
    match launch {
        Launch::Groups([x, y, z]) => {
            let groups = u64::from(x) * u64::from(y) * u64::from(z);
            let cap = u64::from(cap).min(groups);
            Ok((0..groups.div_ceil(cap.max(1))).map(|k| [x, y, cap as u32, (k * cap) as u32, 0, 0, 0, 0]).collect())
        }
        Launch::Indirect { max, .. } if max != 1 => Err(format!("an indirect dispatch of {max} commands of a program in parts")),
        Launch::Indirect { .. } => Ok(vec![[0, 0, cap, 0, 1, 0, 0, 0]]),
    }
}

/// `native`, whose whole DXIL is `whole` bytes, cut into parts and each compiled on `device` by `compile`, in each
/// count of [`pieces`] in turn until every part compiles; `place` places its static samplers.
#[cfg(windows)]
pub fn build(
    device: &ID3D12Device,
    native: &NativeProgram,
    known: &Known,
    place: &mut xsemu_shader::translate::PlaceSampler<'_>,
    whole: usize,
    compile: impl Fn(&ID3D12RootSignature, &[u8]) -> windows::core::Result<ID3D12PipelineState>,
) -> Result<Parts, String> {
    let root = split_root(device).map_err(|e| format!("the split root signature: {e}"))?;
    let mut why = String::new();
    for &pieces in pieces(whole) {
        let s = split::translate_on_host(native, place, known, pieces).map_err(|e| format!("the translator can't cut it: {e}"))?;
        let mut pipelines = Vec::with_capacity(s.parts.len());
        for (i, part) in s.parts.iter().enumerate() {
            let mut dxil = part.container.clone();
            xsemu_shader::dxil::container::sign(&mut dxil);
            match compile(&root, &dxil) {
                Ok(p) => pipelines.push(p),
                Err(e) => {
                    why = format!("in {pieces} parts, the host refused part {i} ({} KiB): {e}", dxil.len().div_ceil(1024));
                    break;
                }
            }
        }
        if pipelines.len() == s.parts.len() {
            if CUT.fetch_add(1, Ordering::Relaxed) == 0 {
                eprintln!(
                    "xsemu-core: d3d12_xs: gpu.split_programs: a compute pipeline runs in {pieces} parts ({} bytes of scratch a group)",
                    s.group_bytes()
                );
            }
            return Ok(Parts { root, pipelines, group_bytes: s.group_bytes() });
        }
    }
    Err(why)
}

/// The binding contract's compute root signature (`b0`, `b1`) with a part's scratch (`u0, space 101`), header (`b2`)
/// and an indirect dispatch's arguments (`t0, space 101`): parameters 0 to 4 in that order ([`SCRATCH_PARAM`],
/// [`HEADER_PARAM`], [`ARGUMENTS_PARAM`]).
#[cfg(windows)]
pub fn split_root(device: &ID3D12Device) -> windows::core::Result<ID3D12RootSignature> {
    let param = |kind, register, space| D3D12_ROOT_PARAMETER1 {
        ParameterType: kind,
        Anonymous: D3D12_ROOT_PARAMETER1_0 {
            Descriptor: D3D12_ROOT_DESCRIPTOR1 { ShaderRegister: register, RegisterSpace: space, Flags: D3D12_ROOT_DESCRIPTOR_FLAG_NONE },
        },
        ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
    };
    let params = [
        param(D3D12_ROOT_PARAMETER_TYPE_CBV, USER_DATA, SPACE),
        param(D3D12_ROOT_PARAMETER_TYPE_CBV, BINDINGS, SPACE),
        param(D3D12_ROOT_PARAMETER_TYPE_UAV, 0, SPLIT_SPACE),
        param(D3D12_ROOT_PARAMETER_TYPE_CBV, HEADER_REGISTER, 0),
        param(D3D12_ROOT_PARAMETER_TYPE_SRV, 0, SPLIT_SPACE),
    ];
    let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
        Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
        Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
            Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                NumParameters: params.len() as u32,
                pParameters: params.as_ptr(),
                Flags: D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED
                    | D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED,
                ..Default::default()
            },
        },
    };
    let mut blob: Option<ID3DBlob> = None;
    // SAFETY: a valid description and out pointer.
    unsafe { D3D12SerializeVersionedRootSignature(&desc, &mut blob, None)? };
    let blob = blob.ok_or_else(|| windows::core::Error::from_hresult(windows::core::HRESULT(E_FAIL)))?;
    // SAFETY: the blob holds the serialized signature.
    unsafe { device.CreateRootSignature(0, std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize())) }
}

/// The parameters of [`split_root`].
pub const SCRATCH_PARAM: u32 = 2;
pub const HEADER_PARAM: u32 = 3;
pub const ARGUMENTS_PARAM: u32 = 4;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_is_cut_into_parts_of_about_the_aimed_size_first() {
        assert_eq!(pieces(100 << 10), &PIECES[..]);
        assert_eq!(pieces(332 << 10), &[3, 4, 6, 8, 12]);
        assert_eq!(pieces(529 << 10), &[6, 8, 12]);
        assert_eq!(pieces(4 << 20), &[12]);
    }

    #[test]
    fn a_dispatch_past_the_scratch_runs_again_for_each_run_of_groups() {
        let bytes = SCRATCH_BYTES / 10;
        let r = runs(bytes, Launch::Groups([7, 3, 1])).unwrap();
        assert_eq!(r.iter().map(|h| h[3]).collect::<Vec<_>>(), vec![0, 10, 20]);
        assert!(r.iter().all(|h| h[..3] == [7, 3, 10]));
        assert_eq!(runs(bytes, Launch::Groups([4, 1, 1])).unwrap(), vec![[4, 1, 4, 0, 0, 0, 0, 0]]);
        assert_eq!(runs(bytes, Launch::Indirect { args: 0x1_2345_6780, max: 1 }).unwrap(), vec![[0, 0, 10, 0, 1, 0, 0, 0]]);
        assert!(runs(bytes, Launch::Indirect { args: 0, max: 2 }).is_err());
    }
}
