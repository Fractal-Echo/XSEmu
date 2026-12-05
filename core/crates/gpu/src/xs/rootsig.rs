//! Root signatures as titles describe them and as they are serialized: the `RTS0` part, versions
//! 1.0, 1.1 and 1.2, alone or in a DXBC container. `D3D12SerializeRootSignature` and its versioned
//! form write it, the deserializers and pipeline creation read it back; the descriptions are the
//! PC's layouts, which the console shares. Plain Rust.

use xsemu_shader::container::native::{HwStage, RootParam, RootType};
use xsemu_shader::container::{Dxbc, FourCC};

pub const V1_0: u32 = 1;
pub const V1_1: u32 = 2;
pub const V1_2: u32 = 3;

pub const TABLE: u32 = 0;
pub const CONSTANTS: u32 = 1;
pub const CBV: u32 = 2;
pub const SRV: u32 = 3;
pub const UAV: u32 = 4;

const RANGE_SAMPLER: u32 = 3;
const CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED: u32 = 0x400;
const SAMPLER_HEAP_DIRECTLY_INDEXED: u32 = 0x800;
const DESCRIPTORS_VOLATILE: u32 = 0x1;
const DATA_VOLATILE: u32 = 0x2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RootSig {
    pub version: u32,
    pub flags: u32,
    pub params: Vec<Param>,
    pub samplers: Vec<Sampler>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Param {
    pub visibility: u32,
    pub body: Body,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Body {
    Table(Vec<Range>),
    Constants {
        register: u32,
        space: u32,
        count: u32,
    },
    /// A root CBV, SRV or UAV (`kind` is the parameter type).
    Descriptor {
        kind: u32,
        register: u32,
        space: u32,
        flags: u32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Range {
    pub kind: u32,
    pub count: u32,
    pub base: u32,
    pub space: u32,
    pub flags: u32,
    pub offset: u32,
}

/// A static sampler: the 13 words of `D3D12_STATIC_SAMPLER_DESC` (filter to visibility), and
/// version 1.2's flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sampler {
    pub words: [u32; 13],
    pub flags: u32,
}

impl Body {
    pub fn kind(&self) -> u32 {
        match self {
            Body::Table(_) => TABLE,
            Body::Constants { .. } => CONSTANTS,
            Body::Descriptor { kind, .. } => *kind,
        }
    }
}

fn words(bytes: &[u8], at: usize, n: usize) -> Result<Vec<u32>, String> {
    let end = n.checked_mul(4).and_then(|len| at.checked_add(len)).filter(|&e| e <= bytes.len());
    let end = end.ok_or_else(|| format!("RTS0 is {} bytes; {n} words at {at:#x} are past its end", bytes.len()))?;
    Ok(bytes[at..end].as_chunks::<4>().0.iter().map(|w| u32::from_le_bytes(*w)).collect())
}

impl RootSig {
    /// A serialized root signature: a DXBC container with an `RTS0` part, or the part alone.
    pub fn parse(blob: &[u8]) -> Result<RootSig, String> {
        if blob.starts_with(b"DXBC") {
            let dxbc = Dxbc::parse(blob).map_err(|e| e.to_string())?;
            let part = dxbc.part(FourCC::RTS0).ok_or("a container with no RTS0 part")?;
            return RootSig::from_rts0(part);
        }
        RootSig::from_rts0(blob)
    }

    pub fn from_rts0(b: &[u8]) -> Result<RootSig, String> {
        let h = words(b, 0, 6)?;
        let (version, flags) = (h[0], h[5]);
        if !(V1_0..=V1_2).contains(&version) {
            return Err(format!("root signature version {version:#x}"));
        }
        let wide = version >= V1_1;
        let params = (0..h[1] as usize)
            .map(|i| {
                let p = words(b, h[2] as usize + 12 * i, 3)?;
                let at = p[2] as usize;
                let body = match p[0] {
                    TABLE => {
                        let t = words(b, at, 2)?;
                        let n = if wide { 6 } else { 5 };
                        let ranges = (0..t[0] as usize)
                            .map(|r| {
                                let w = words(b, t[1] as usize + 4 * n * r, n)?;
                                let (flags, offset) = if wide { (w[4], w[5]) } else { (0, w[4]) };
                                Ok(Range { kind: w[0], count: w[1], base: w[2], space: w[3], flags, offset })
                            })
                            .collect::<Result<_, String>>()?;
                        Body::Table(ranges)
                    }
                    CONSTANTS => {
                        let w = words(b, at, 3)?;
                        Body::Constants { register: w[0], space: w[1], count: w[2] }
                    }
                    kind @ (CBV | SRV | UAV) => {
                        let w = words(b, at, if wide { 3 } else { 2 })?;
                        Body::Descriptor { kind, register: w[0], space: w[1], flags: if wide { w[2] } else { 0 } }
                    }
                    kind => return Err(format!("root parameter {i} of type {kind}")),
                };
                Ok(Param { visibility: p[1], body })
            })
            .collect::<Result<_, String>>()?;
        let n = if version >= V1_2 { 14 } else { 13 };
        let samplers = (0..h[3] as usize)
            .map(|i| {
                let w = words(b, h[4] as usize + 4 * n * i, n)?;
                Ok(Sampler { words: w[..13].try_into().unwrap(), flags: if n == 14 { w[13] } else { 0 } })
            })
            .collect::<Result<_, String>>()?;
        Ok(RootSig { version, flags, params, samplers })
    }

    /// The `RTS0` part: the header, the parameters, each one's payload, then the static samplers.
    pub fn to_rts0(&self) -> Vec<u8> {
        let wide = self.version >= V1_1;
        let mut w: Vec<u32> = vec![self.version, self.params.len() as u32, 24, self.samplers.len() as u32, 0, self.flags];
        let first_payload = 24 + 12 * self.params.len();
        let mut payload: Vec<u32> = Vec::new();
        for p in &self.params {
            let at = (first_payload + 4 * payload.len()) as u32;
            w.extend([p.body.kind(), p.visibility, at]);
            match &p.body {
                Body::Table(ranges) => {
                    payload.extend([ranges.len() as u32, at + 8]);
                    for r in ranges {
                        payload.extend([r.kind, r.count, r.base, r.space]);
                        if wide {
                            payload.push(r.flags);
                        }
                        payload.push(r.offset);
                    }
                }
                Body::Constants { register, space, count } => payload.extend([*register, *space, *count]),
                Body::Descriptor { register, space, flags, .. } => {
                    payload.extend([*register, *space]);
                    if wide {
                        payload.push(*flags);
                    }
                }
            }
        }
        w.extend(payload);
        w[4] = (4 * w.len()) as u32;
        for s in &self.samplers {
            w.extend(s.words);
            if self.version >= V1_2 {
                w.push(s.flags);
            }
        }
        w.iter().flat_map(|x| x.to_le_bytes()).collect()
    }

    /// The blob `D3D12SerializeRootSignature` hands out: a DXBC container with the `RTS0` part.
    pub fn to_container(&self) -> Vec<u8> {
        xsemu_shader::dxil::container::assemble(&[(b"RTS0", self.to_rts0())])
    }

    /// What a program's root layout takes from this root signature ([`Fit::apply`]).
    pub fn fit(&self) -> Fit {
        Fit {
            constants: self
                .params
                .iter()
                .map(|p| match p.body {
                    Body::Constants { count, .. } => Some(count),
                    _ => None,
                })
                .collect(),
            dwords: self
                .params
                .iter()
                .map(|p| match p.body {
                    Body::Constants { count, .. } => count,
                    Body::Table(_) => 1,
                    Body::Descriptor { .. } => 2,
                })
                .collect(),
            resource_heap: self.flags & CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED != 0,
            sampler_heap: self.flags & SAMPLER_HEAP_DIRECTLY_INDEXED != 0,
        }
    }

    /// What each root parameter's descriptor table spans, `None` for a parameter that isn't a table.
    pub fn tables(&self) -> Vec<Option<TableSpan>> {
        self.params
            .iter()
            .map(|p| match &p.body {
                Body::Table(ranges) => Some(TableSpan::of(ranges)),
                _ => None,
            })
            .collect()
    }

    /// Whether each root parameter is a descriptor table whose descriptors stay as they are from when it is set on a list
    /// until the list has run: version 1.1 or later with no range `DESCRIPTORS_VOLATILE` (1.0's ranges all are).
    pub fn static_tables(&self) -> Vec<bool> {
        self.params
            .iter()
            .map(|p| match &p.body {
                Body::Table(ranges) => self.version >= V1_1 && ranges.iter().all(|r| r.flags & DESCRIPTORS_VOLATILE == 0),
                _ => false,
            })
            .collect()
    }

    /// The same root signature described at `version`, as D3D12's deserializer converts it: going
    /// up, 1.0's ranges are volatile (descriptors, and data except for samplers) and its root
    /// descriptors' data volatile; going down, the flags a version lacks are dropped.
    pub fn at_version(&self, version: u32) -> RootSig {
        let mut s = self.clone();
        s.version = version;
        let up = self.version == V1_0 && version >= V1_1;
        for p in &mut s.params {
            match &mut p.body {
                Body::Table(ranges) => {
                    for r in ranges {
                        r.flags = match (version, up) {
                            (V1_0, _) => 0,
                            (_, true) if r.kind == RANGE_SAMPLER => DESCRIPTORS_VOLATILE,
                            (_, true) => DESCRIPTORS_VOLATILE | DATA_VOLATILE,
                            _ => r.flags,
                        };
                    }
                }
                Body::Descriptor { flags, .. } => {
                    *flags = match (version, up) {
                        (V1_0, _) => 0,
                        (_, true) => DATA_VOLATILE,
                        _ => *flags,
                    };
                }
                Body::Constants { .. } => {}
            }
        }
        if version < V1_2 {
            s.samplers.iter_mut().for_each(|x| x.flags = 0);
        }
        s
    }
}

/// What a program's root layout takes from the root signature it runs with: each parameter's constant count, and
/// which heaps the program may index directly.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Fit {
    constants: Vec<Option<u32>>,
    /// The user data each parameter takes: its constants, a table's 32-bit address, a root descriptor's 64-bit one.
    dwords: Vec<u32>,
    resource_heap: bool,
    sampler_heap: bool,
}

impl Fit {
    /// `layout`, a program's root layout as its metadata gives it, fitted to the root signature. The metadata places
    /// each parameter but not its size: root constants are taken to run to the next parameter or the last user SGPR,
    /// so they hold the constants the signature declares and no more. A signature that indexes a heap directly
    /// (`CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED`, `SAMPLER_HEAP_DIRECTLY_INDEXED`) has the console's driver pass that
    /// heap's 32-bit address in the user SGPR after all of the signature's parameters, the resource heap's first,
    /// where the metadata doesn't place it itself: the parameters take user data in slot order, each its
    /// [`Fit::dwords`], from where the layout's own parameters say they start ([`Fit::signature_end`]), so a program
    /// that reads only some of them still finds the heaps past the rest. With no parameter to place the signature by,
    /// or one the slot order doesn't hold for, the heaps go after the layout's parameters. Each takes a root slot
    /// past the signature's parameters and the layout's. A heap whose SGPR would be past the stage's user SGPRs isn't
    /// one the program reads.
    pub fn apply(&self, layout: &[RootParam], stage: HwStage) -> Vec<RootParam> {
        let mut out: Vec<RootParam> = layout
            .iter()
            .map(|&p| match (p.root, self.constants.get(usize::from(p.slot))) {
                (RootType::Constants, Some(&Some(count))) => RootParam { sgprs: p.sgprs.min(count.max(1)), ..p },
                _ => p,
            })
            .collect();
        let after_layout = out.iter().map(|p| u32::from(p.user_data) + p.sgprs).max().unwrap_or(0);
        let mut next = self.signature_end(&out).map_or(after_layout, |end| end.max(after_layout));
        let mut slot = out.iter().map(|p| usize::from(p.slot) + 1).fold(self.constants.len(), usize::max);
        for (wanted, root) in [(self.resource_heap, RootType::ResourceHeap), (self.sampler_heap, RootType::SamplerHeap)] {
            if !wanted || out.iter().any(|p| p.root == root) {
                continue;
            }
            let (Ok(user_data), Ok(at)) = (u8::try_from(next), u8::try_from(slot)) else { break };
            if u32::from(stage.user_sgpr(user_data)) >= super::binder::user_registers(stage) {
                break;
            }
            out.push(RootParam { root, table_offset_dwords: 0, sgprs: 1, base_register: 0, user_data, slot: at });
            next += 1;
            slot += 1;
        }
        out
    }

    /// The user data past the signature's parameters, placed by the layout's root parameters: where each says the
    /// first parameter starts, by the dwords of those before it, when they all agree.
    fn signature_end(&self, layout: &[RootParam]) -> Option<u32> {
        let mut starts =
            layout.iter().filter(|p| matches!(p.root, RootType::Constants | RootType::Descriptor | RootType::Table)).map(|p| {
                let before: u32 = self.dwords.get(..usize::from(p.slot))?.iter().sum();
                u32::from(p.user_data).checked_sub(before)
            });
        let start = starts.next()??;
        starts.all(|s| s == Some(start)).then(|| start + self.dwords.iter().sum::<u32>())
    }
}

/// A descriptor table's extent: the descriptors its ranges reach from its start, `None` when a range is unbounded,
/// and whether it holds samplers (a table holds one kind or the other).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TableSpan {
    pub descriptors: Option<u32>,
    pub sampler: bool,
}

const UNBOUNDED: u32 = u32::MAX;
const APPEND: u32 = u32::MAX;

impl TableSpan {
    fn of(ranges: &[Range]) -> TableSpan {
        let mut next = Some(0u32);
        let mut end = Some(0u32);
        for r in ranges {
            let start = if r.offset == APPEND { next } else { Some(r.offset) };
            let stop = match (start, r.count) {
                (_, UNBOUNDED) | (None, _) => None,
                (Some(s), n) => Some(s.saturating_add(n)),
            };
            next = stop;
            end = end.zip(stop).map(|(e, s)| e.max(s));
        }
        TableSpan { descriptors: end, sampler: ranges.first().is_some_and(|r| r.kind == RANGE_SAMPLER) }
    }
}

/// `D3D12_ROOT_SIGNATURE_DESC` (and `DESC1`, `DESC2`: the same layout, with the parameters and
/// samplers of their version).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct DescC {
    pub num_params: u32,
    pub params: *const ParamC,
    pub num_samplers: u32,
    pub samplers: *const u32,
    pub flags: u32,
}

/// `D3D12_VERSIONED_ROOT_SIGNATURE_DESC`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct VersionedC {
    pub version: u32,
    pub desc: DescC,
}

/// `D3D12_ROOT_PARAMETER` and `D3D12_ROOT_PARAMETER1`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ParamC {
    pub kind: u32,
    pub body: BodyC,
    pub visibility: u32,
}

/// The parameter's union: a table's range count and ranges, or three words (the constants'
/// register, space and count; a descriptor's register, space and, from 1.1, flags).
#[repr(C)]
#[derive(Clone, Copy)]
pub union BodyC {
    pub table: TableC,
    pub words: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct TableC {
    pub count: u32,
    pub ranges: *const u32,
}

const _: () = assert!(size_of::<DescC>() == 40);
const _: () = assert!(size_of::<VersionedC>() == 48);
const _: () = assert!(size_of::<ParamC>() == 32 && std::mem::offset_of!(ParamC, visibility) == 24);

/// `n` words at `p`, none when `n` is 0.
///
/// # Safety
/// `p` points to `n` readable words when `n` isn't 0.
unsafe fn read<'a>(p: *const u32, n: usize) -> Result<&'a [u32], String> {
    match (n, p.is_null()) {
        (0, _) => Ok(&[]),
        (_, true) => Err(format!("{n} entries at a null pointer")),
        // SAFETY: the caller's contract.
        _ => Ok(unsafe { std::slice::from_raw_parts(p, n) }),
    }
}

impl RootSig {
    /// A title's description at `version`.
    ///
    /// # Safety
    /// `d`'s pointers hold their counts of entries of `version`'s layouts.
    pub unsafe fn from_desc(version: u32, d: &DescC) -> Result<RootSig, String> {
        if !(V1_0..=V1_2).contains(&version) {
            return Err(format!("root signature version {version:#x}"));
        }
        let wide = version >= V1_1;
        if d.num_params != 0 && d.params.is_null() {
            return Err(format!("{} parameters at a null pointer", d.num_params));
        }
        let params = (0..d.num_params as usize)
            .map(|i| {
                // SAFETY: the parameter `i`, in the range checked above.
                let p = unsafe { &*d.params.add(i) };
                let word = |k: usize| {
                    // SAFETY: word `k` of the union, which the parameter's type and version say
                    // the title wrote.
                    unsafe { (&raw const p.body).cast::<u32>().add(k).read() }
                };
                let body = match p.kind {
                    TABLE => {
                        // SAFETY: a table parameter's union member.
                        let t = unsafe { p.body.table };
                        let n = if wide { 6 } else { 5 };
                        // SAFETY: the caller's contract.
                        let ranges = unsafe { read(t.ranges, n * t.count as usize) }?;
                        Body::Table(
                            ranges
                                .chunks_exact(n)
                                .map(|w| {
                                    let (flags, offset) = if wide { (w[4], w[5]) } else { (0, w[4]) };
                                    Range { kind: w[0], count: w[1], base: w[2], space: w[3], flags, offset }
                                })
                                .collect(),
                        )
                    }
                    CONSTANTS => Body::Constants { register: word(0), space: word(1), count: word(2) },
                    kind @ (CBV | SRV | UAV) => {
                        Body::Descriptor { kind, register: word(0), space: word(1), flags: if wide { word(2) } else { 0 } }
                    }
                    kind => return Err(format!("root parameter {i} of type {kind}")),
                };
                Ok(Param { visibility: p.visibility, body })
            })
            .collect::<Result<_, String>>()?;
        let n = if version >= V1_2 { 14 } else { 13 };
        // SAFETY: the caller's contract.
        let samplers = unsafe { read(d.samplers, n * d.num_samplers as usize) }?
            .chunks_exact(n)
            .map(|w| Sampler { words: w[..13].try_into().unwrap(), flags: if n == 14 { w[13] } else { 0 } })
            .collect();
        Ok(RootSig { version, flags: d.flags, params, samplers })
    }

    /// The description at this root signature's version, in memory it owns.
    pub fn described(&self) -> Described {
        let wide = self.version >= V1_1;
        let ranges: Vec<Vec<u32>> = self
            .params
            .iter()
            .map(|p| match &p.body {
                Body::Table(rs) => rs
                    .iter()
                    .flat_map(|r| {
                        if wide {
                            vec![r.kind, r.count, r.base, r.space, r.flags, r.offset]
                        } else {
                            vec![r.kind, r.count, r.base, r.space, r.offset]
                        }
                    })
                    .collect(),
                _ => Vec::new(),
            })
            .collect();
        let params: Vec<ParamC> = self
            .params
            .iter()
            .zip(&ranges)
            .map(|(p, r)| {
                let body = match &p.body {
                    Body::Table(rs) => BodyC {
                        table: TableC { count: rs.len() as u32, ranges: if rs.is_empty() { std::ptr::null() } else { r.as_ptr() } },
                    },
                    Body::Constants { register, space, count } => BodyC { words: [*register, *space, *count] },
                    Body::Descriptor { register, space, flags, .. } => BodyC { words: [*register, *space, *flags] },
                };
                ParamC { kind: p.body.kind(), body, visibility: p.visibility }
            })
            .collect();
        let samplers: Vec<u32> =
            self.samplers.iter().flat_map(|s| s.words.into_iter().chain((self.version >= V1_2).then_some(s.flags))).collect();
        let desc = DescC {
            num_params: params.len() as u32,
            params: if params.is_empty() { std::ptr::null() } else { params.as_ptr() },
            num_samplers: self.samplers.len() as u32,
            samplers: if samplers.is_empty() { std::ptr::null() } else { samplers.as_ptr() },
            flags: self.flags,
        };
        Described { versioned: Box::new(VersionedC { version: self.version, desc }), _params: params, _ranges: ranges, _samplers: samplers }
    }
}

/// A description and the arrays it points into, kept together; the vectors' buffers don't move
/// when the struct does.
pub struct Described {
    pub versioned: Box<VersionedC>,
    _params: Vec<ParamC>,
    _ranges: Vec<Vec<u32>>,
    _samplers: Vec<u32>,
}

// SAFETY: the pointers only reach into the vectors this owns, which nothing changes.
unsafe impl Send for Described {}
// SAFETY: as above.
unsafe impl Sync for Described {}

#[cfg(test)]
mod tests {
    use super::*;

    fn param(root: RootType, user_data: u8, sgprs: u32, slot: u8) -> RootParam {
        RootParam { root, table_offset_dwords: 0, sgprs, base_register: 0, user_data, slot }
    }

    fn table_and_constants(flags: u32, count: u32) -> RootSig {
        let range = Range { kind: 0, count: 1, base: 2, space: 1, flags: 1, offset: APPEND };
        RootSig {
            version: V1_1,
            flags,
            params: vec![
                Param { visibility: 0, body: Body::Table(vec![range]) },
                Param { visibility: 0, body: Body::Constants { register: 500, space: 0, count } },
            ],
            samplers: Vec::new(),
        }
    }

    /// A pixel program as a title's text draws have it: a table at user data 8 and root constants at 9, which its
    /// metadata runs to its last user SGPR, 11, where the driver passes the sampler heap its signature indexes.
    #[test]
    fn a_layout_takes_its_constant_counts_and_directly_indexed_heaps_from_the_root_signature() {
        let metadata = [param(RootType::Table, 8, 1, 0), param(RootType::Constants, 9, 3, 1)];
        let sampler_heap = table_and_constants(0x801, 2).fit().apply(&metadata, HwStage::Ps);
        assert_eq!(
            sampler_heap,
            [param(RootType::Table, 8, 1, 0), param(RootType::Constants, 9, 2, 1), param(RootType::SamplerHeap, 11, 1, 2)]
        );
        let both = table_and_constants(0xC01, 2).fit().apply(&metadata, HwStage::Ps);
        assert_eq!(both[2..], [param(RootType::ResourceHeap, 11, 1, 2), param(RootType::SamplerHeap, 12, 1, 3)]);
        let neither = table_and_constants(0x1, 2).fit().apply(&metadata, HwStage::Ps);
        assert_eq!(neither, [param(RootType::Table, 8, 1, 0), param(RootType::Constants, 9, 2, 1)]);
        // Constants the metadata already ends early at the next parameter stay as they are.
        assert_eq!(table_and_constants(0x1, 8).fit().apply(&metadata, HwStage::Ps), metadata);
    }

    #[test]
    fn a_heap_the_metadata_places_or_past_the_user_sgprs_isnt_added() {
        let placed = [param(RootType::Constants, 0, 2, 1), param(RootType::SamplerHeap, 4, 1, 0)];
        assert_eq!(table_and_constants(0x800, 2).fit().apply(&placed, HwStage::Cs), placed);
        let full = [param(RootType::Constants, 0, 16, 1)];
        assert_eq!(table_and_constants(0x800, 16).fit().apply(&full, HwStage::Cs), full);
        assert_eq!(
            RootSig { flags: 0x800, ..table_and_constants(0, 1) }.fit().apply(&[], HwStage::Ps),
            [param(RootType::SamplerHeap, 0, 1, 2)]
        );
        // A resource heap the metadata places on the slot past the parameters: the sampler heap goes on the next.
        let resources = [param(RootType::Constants, 0, 2, 1), param(RootType::ResourceHeap, 2, 1, 2)];
        assert_eq!(table_and_constants(0xC00, 2).fit().apply(&resources, HwStage::Ps)[2], param(RootType::SamplerHeap, 3, 1, 3));
    }

    /// The shapes the captured pipelines show: a program reads its directly indexed heaps from the user SGPRs past all
    /// of its signature's parameters, which take user data in slot order, however few of them it reads itself.
    #[test]
    fn directly_indexed_heaps_follow_every_parameter_of_the_signature() {
        let range = Range { kind: 0, count: 1, base: 0, space: 0, flags: 0, offset: APPEND };
        let table = || Param { visibility: 0, body: Body::Table(vec![range]) };
        let descriptor = Param { visibility: 0, body: Body::Descriptor { kind: 2, register: 0, space: 0, flags: 0 } };
        let params = vec![table(), table(), table(), descriptor, table(), table()];
        let rs = RootSig { version: V1_1, flags: 0xC00, params, samplers: Vec::new() };
        let heaps = [param(RootType::ResourceHeap, 15, 1, 6), param(RootType::SamplerHeap, 16, 1, 7)];
        let one = [param(RootType::Table, 9, 1, 1)];
        assert_eq!(rs.fit().apply(&one, HwStage::Ps)[1..], heaps, "one table of six parameters");
        let four = [
            param(RootType::Table, 8, 1, 0),
            param(RootType::Table, 9, 1, 1),
            param(RootType::Table, 10, 1, 2),
            param(RootType::Descriptor, 11, 2, 3),
        ];
        assert_eq!(rs.fit().apply(&four, HwStage::Ms)[4..], heaps, "the first four");
        let compute = RootSig { params: vec![table(), table()], ..rs.clone() };
        assert_eq!(compute.fit().apply(&[param(RootType::Table, 5, 1, 1)], HwStage::Cs)[1], param(RootType::ResourceHeap, 6, 1, 2));
        // A layout the slot order doesn't hold for places the heaps after its own parameters.
        let odd = [param(RootType::Table, 8, 1, 0), param(RootType::Table, 11, 1, 1)];
        assert_eq!(rs.fit().apply(&odd, HwStage::Ps)[2], param(RootType::ResourceHeap, 12, 1, 6));
    }

    fn sample(version: u32) -> RootSig {
        let wide = version >= V1_1;
        RootSig {
            version,
            flags: 0x1,
            params: vec![
                Param {
                    visibility: 0,
                    body: Body::Table(vec![
                        Range { kind: 0, count: 4, base: 1, space: 0, flags: if wide { 0x4 } else { 0 }, offset: 0 },
                        Range { kind: 1, count: u32::MAX, base: 0, space: 2, flags: 0, offset: u32::MAX },
                    ]),
                },
                Param { visibility: 5, body: Body::Constants { register: 3, space: 0, count: 16 } },
                Param { visibility: 0, body: Body::Descriptor { kind: CBV, register: 0, space: 1, flags: if wide { 0x8 } else { 0 } } },
                Param { visibility: 1, body: Body::Table(Vec::new()) },
            ],
            samplers: vec![Sampler {
                words: [0x15, 1, 1, 1, 0, 16, 2, 0, 0, 0x7f7f_ffff, 0, 0, 0],
                flags: if version >= V1_2 { 1 } else { 0 },
            }],
        }
    }

    #[test]
    fn every_version_comes_back_as_it_was_written() {
        for v in [V1_0, V1_1, V1_2] {
            let s = sample(v);
            assert_eq!(RootSig::from_rts0(&s.to_rts0()), Ok(s.clone()), "version {v}");
            assert_eq!(RootSig::parse(&s.to_container()), Ok(s.clone()), "version {v} in a container");
            let d = s.described();
            // SAFETY: the description and the arrays `d` owns.
            assert_eq!(unsafe { RootSig::from_desc(v, &d.versioned.desc) }, Ok(s), "version {v} described");
        }
    }

    /// A table spans its ranges' furthest descriptor, an appended range starting where the one before ends; an
    /// unbounded range leaves it unbounded; a sampler table says so; other parameters span nothing.
    #[test]
    fn a_table_spans_the_descriptors_its_ranges_reach() {
        let range = |kind, count, offset| Range { kind, count, base: 0, space: 0, flags: 0, offset };
        let table = |ranges: Vec<Range>| Param { visibility: 0, body: Body::Table(ranges) };
        let s = RootSig {
            version: V1_1,
            flags: 0,
            params: vec![
                table(vec![range(0, 4, 0), range(1, 2, APPEND), range(2, 1, 10)]),
                table(vec![range(0, 8, 2), range(1, 3, 0)]),
                table(vec![range(0, 1, 0), range(0, UNBOUNDED, APPEND)]),
                table(vec![range(RANGE_SAMPLER, 16, 0)]),
                Param { visibility: 0, body: Body::Constants { register: 0, space: 0, count: 4 } },
                table(Vec::new()),
            ],
            samplers: Vec::new(),
        };
        let span = |descriptors, sampler| Some(TableSpan { descriptors, sampler });
        assert_eq!(
            s.tables(),
            [span(Some(11), false), span(Some(10), false), span(None, false), span(Some(16), true), None, span(Some(0), false)]
        );
    }

    /// A table's descriptors are static from 1.1 on unless a range says they're volatile; 1.0's are volatile.
    #[test]
    fn tables_are_static_from_1_1_unless_a_range_is_volatile() {
        let range = |flags| Range { kind: 0, count: 1, base: 0, space: 0, flags, offset: APPEND };
        let table = |ranges: Vec<Range>| Param { visibility: 0, body: Body::Table(ranges) };
        let params = vec![
            table(vec![range(0), range(DATA_VOLATILE)]),
            table(vec![range(0), range(DESCRIPTORS_VOLATILE)]),
            Param { visibility: 0, body: Body::Constants { register: 0, space: 0, count: 4 } },
        ];
        let s = RootSig { version: V1_1, flags: 0, params, samplers: Vec::new() };
        assert_eq!(s.static_tables(), [true, false, false]);
        assert_eq!(s.at_version(V1_0).static_tables(), [false, false, false]);
        assert_eq!(s.at_version(V1_0).at_version(V1_1).static_tables(), [false, false, false]);
    }

    /// The bytes D3D12's serializer writes for one root CBV at b0 (1.0): the header, the
    /// parameter, its payload, and the sampler offset after it.
    #[test]
    fn the_part_has_the_runtimes_layout() {
        let s = RootSig {
            version: V1_0,
            flags: 0,
            params: vec![Param { visibility: 0, body: Body::Descriptor { kind: CBV, register: 0, space: 0, flags: 0 } }],
            samplers: Vec::new(),
        };
        let w: Vec<u32> = s.to_rts0().chunks(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect();
        assert_eq!(w, [1, 1, 24, 0, 44, 0, CBV, 0, 36, 0, 0]);
    }

    #[test]
    fn versions_convert_as_the_deserializer_does() {
        let up = sample(V1_0).at_version(V1_1);
        let Body::Table(r) = &up.params[0].body else { panic!() };
        assert_eq!(r[0].flags, DESCRIPTORS_VOLATILE | DATA_VOLATILE);
        assert_eq!(up.params[2].body, Body::Descriptor { kind: CBV, register: 0, space: 1, flags: DATA_VOLATILE });
        let down = sample(V1_2).at_version(V1_0);
        let Body::Table(r) = &down.params[0].body else { panic!() };
        assert_eq!(r[0].flags, 0);
        assert_eq!(down.samplers[0].flags, 0);
        assert_eq!(sample(V1_1).at_version(V1_1), sample(V1_1));
    }

    #[test]
    fn broken_input_is_an_error_not_a_panic() {
        let bytes = sample(V1_1).to_rts0();
        for cut in [0, 8, 30, bytes.len() - 4] {
            assert!(RootSig::from_rts0(&bytes[..cut]).is_err(), "cut at {cut}");
        }
        let mut bad = bytes.clone();
        bad[24..28].copy_from_slice(&9u32.to_le_bytes());
        assert!(RootSig::from_rts0(&bad).is_err());
        assert!(RootSig::parse(b"DXBC").is_err());
        let d = DescC { num_params: 2, params: std::ptr::null(), num_samplers: 0, samplers: std::ptr::null(), flags: 0 };
        // SAFETY: a null pointer with a count, which it refuses before reading.
        assert!(unsafe { RootSig::from_desc(V1_0, &d) }.is_err());
    }
}
