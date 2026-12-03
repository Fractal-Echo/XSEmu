//! The DXBC container a DXIL shader travels in: `SFI0`, the signatures, `PSV0`, `HASH` and the `DXIL` program, in the
//! order DXC writes them. [`build`] leaves the header's digest zero; [`sign`] writes the validator's hash into it, which
//! is what the D3D12 runtime checks (the tests also run the validator itself, `dxil.dll` or DXC's `dxv`).
//!
//! `PSV0` (pipeline state validation) is what the runtime reads instead of parsing bitcode:
//!
//! ```text
//! u32 info size, info        (24/36/48/52 B for PSV versions 0-3, picked by the validator version)
//! u32 resource count, u32 bind size, binds          (CBVs, samplers, SRVs, UAVs)
//! version 1+: u32 string table size, strings        ("\0", arbitrary semantic names, the entry name)
//!             u32 index count, semantic indices
//!             u32 16, signature elements            (inputs, outputs, a mesh shader's primitive outputs)
//!             per output stream: input scalar -> output scalar dependency bits
//! ```
//!
//! A mesh shader has no inputs, so no dependency bits, and it doesn't use the view ID, so no view-ID masks. Its info
//! starts with the group-shared bytes the module declares, its payload and its most vertices and primitives, and holds
//! its primitive signature's vectors and its topology where a geometry shader's most vertices go.

use super::entry::{Class, Element, Entry, Kind, UNALLOCATED, component, semantic, shape};
use super::md5::{md5, validator_hash};
use super::module::Module;

/// The container for `module`, which `entry` describes.
pub fn build(module: &Module, entry: &Entry) -> Vec<u8> {
    let bitcode = super::bitcode::write(module);
    let mut parts: Vec<(&[u8; 4], Vec<u8>)> = vec![
        (b"SFI0", entry.features.to_le_bytes().to_vec()),
        (b"ISG1", signature(&entry.inputs, false)),
        (b"OSG1", signature(&entry.outputs, true)),
    ];
    if entry.kind == Kind::Mesh && !entry.primitive_outputs.is_empty() {
        parts.push((b"PSG1", signature(&entry.primitive_outputs, true)));
    }
    parts.push((b"PSV0", psv(entry, module.group_shared_bytes())));
    let mut hash = vec![0u8; 4];
    hash.extend_from_slice(&md5(&bitcode));
    parts.push((b"HASH", hash));
    parts.push((b"DXIL", program(entry, &bitcode)));
    assemble(&parts)
}

/// Where the validator's digest sits in a container's header, and where the bytes it covers start.
const DIGEST: std::ops::Range<usize> = 4..20;

/// Signs `container` as the DXIL validator does once a container passes: its hash of the bytes from the header's
/// version field to the end goes into the header's digest. The runtime accepts such a container on every version, with
/// no validator at run time; checking the DXIL is the tests' job. A buffer shorter than a header is left as it is.
pub fn sign(container: &mut [u8]) {
    if container.len() >= DIGEST.end {
        let digest = validator_hash(&container[DIGEST.end..]);
        container[DIGEST].copy_from_slice(&digest);
    }
}

pub fn assemble(parts: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
    let header = 32 + 4 * parts.len();
    let mut offsets = Vec::new();
    let mut body = Vec::new();
    for (tag, data) in parts {
        offsets.push((header + body.len()) as u32);
        body.extend_from_slice(*tag);
        let padded = data.len().next_multiple_of(4);
        body.extend_from_slice(&(padded as u32).to_le_bytes());
        body.extend_from_slice(data);
        body.resize(body.len() + padded - data.len(), 0);
    }
    let mut out = Vec::with_capacity(header + body.len());
    out.extend_from_slice(b"DXBC");
    out.extend_from_slice(&[0; 16]);
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&((header + body.len()) as u32).to_le_bytes());
    out.extend_from_slice(&(parts.len() as u32).to_le_bytes());
    for o in offsets {
        out.extend_from_slice(&o.to_le_bytes());
    }
    out.extend_from_slice(&body);
    out
}

/// The `DXIL` part: the program header, the bitcode header, the bitcode.
fn program(entry: &Entry, bitcode: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(24 + bitcode.len());
    let version = (entry.kind as u32) << 16 | 6 << 4 | entry.model;
    for word in [version, ((24 + bitcode.len()) / 4) as u32, u32::from_le_bytes(*b"DXIL"), 1 << 8 | entry.model, 16, bitcode.len() as u32] {
        out.extend_from_slice(&word.to_le_bytes());
    }
    out.extend_from_slice(bitcode);
    out
}

/// D3D's system value name for a semantic kind.
fn system_value(e: &Element) -> u32 {
    match e.semantic {
        semantic::POSITION => 1,
        semantic::CLIP_DISTANCE => 2,
        semantic::CULL_DISTANCE => 3,
        semantic::RENDER_TARGET_ARRAY_INDEX => 4,
        semantic::VIEWPORT_ARRAY_INDEX => 5,
        semantic::VERTEX_ID => 6,
        semantic::PRIMITIVE_ID => 7,
        semantic::INSTANCE_ID => 8,
        semantic::IS_FRONT_FACE => 9,
        semantic::SAMPLE_INDEX => 10,
        semantic::TARGET => 64,
        semantic::DEPTH => 65,
        semantic::COVERAGE => 66,
        semantic::STENCIL_REF => 69,
        semantic::BARYCENTRICS => 23,
        semantic::CULL_PRIMITIVE => 25,
        _ => 0,
    }
}

/// D3D's register component type: 1 uint, 2 sint, 3 float.
fn register_type(component: u8) -> u8 {
    match component {
        component::I1 | component::U16 | component::U32 | component::U64 => 1,
        component::I16 | component::I32 | component::I64 => 2,
        _ => 3,
    }
}

fn min_precision(component: u8) -> u32 {
    match component {
        component::F16 => 1,
        component::I16 => 4,
        component::U16 => 5,
        _ => 0,
    }
}

/// An `ISG1`/`OSG1`/`PSG1` part: one element per row, ordered by stream, register and name as DXC orders them, so the
/// rows of an element over several registers go between the elements packed beside them. Outputs record the columns
/// never written, inputs the ones read.
fn signature(sig: &[Element], output: bool) -> Vec<u8> {
    let count: usize = sig.iter().map(|e| e.indices.len()).sum();
    let base = 8 + 32 * count;
    let mut names: Vec<u8> = Vec::new();
    let mut rows = Vec::with_capacity(count);
    for e in sig {
        let at = find_name(&names, &e.name).unwrap_or_else(|| {
            let at = names.len();
            names.extend_from_slice(e.name.as_bytes());
            names.push(0);
            at
        });
        for (r, &index) in e.indices.iter().enumerate() {
            let register = if e.start_row == UNALLOCATED { u32::MAX } else { e.start_row + r as u32 };
            rows.push((e, index, register, (base + at) as u32));
        }
    }
    rows.sort_by_key(|&(e, _, register, name)| (e.stream, register, name));
    let mut out = Vec::new();
    out.extend_from_slice(&(rows.len() as u32).to_le_bytes());
    out.extend_from_slice(&8u32.to_le_bytes());
    for (e, index, register, name) in rows {
        let used = e.usage << e.start_col;
        // Outputs record the components never written, over the whole register.
        let rw = if output { !used & 0xF } else { used };
        for word in [u32::from(e.stream), name, index, system_value(e), register_type(e.component).into(), register] {
            out.extend_from_slice(&word.to_le_bytes());
        }
        out.extend_from_slice(&[e.mask(), rw, 0, 0]);
        out.extend_from_slice(&min_precision(e.component).to_le_bytes());
    }
    out.extend_from_slice(&names);
    out
}

fn find_name(names: &[u8], name: &str) -> Option<usize> {
    let mut at = 0;
    for s in names.split(|&c| c == 0) {
        if s == name.as_bytes() && at < names.len() {
            return Some(at);
        }
        at += s.len() + 1;
    }
    None
}

/// The `PSV0` layout version the validator `(major, minor)` expects.
fn psv_version(validator: (u32, u32)) -> u32 {
    match validator {
        (1, 0) | (0, _) => 0,
        (1, 1..=5) => 1,
        (1, 6..=7) => 2,
        _ => 3,
    }
}

struct Strings(Vec<u8>);

impl Strings {
    fn insert(&mut self, s: &str) -> u32 {
        if s.is_empty() {
            return 0;
        }
        if let Some(at) = find_name(&self.0, s) {
            return at as u32;
        }
        let at = self.0.len() as u32;
        self.0.extend_from_slice(s.as_bytes());
        self.0.push(0);
        at
    }
}

/// The `PSV0` part; a mesh shader's records `group_shared`, the bytes of the module's group-shared variables.
fn psv(entry: &Entry, group_shared: u32) -> Vec<u8> {
    let version = psv_version(entry.validator);
    let mut info = [0u8; 52];
    match entry.kind {
        Kind::Vertex => info[0] = entry.output_position.into(),
        Kind::Pixel => info[..2].copy_from_slice(&[entry.pixel.depth_output.into(), entry.pixel.sample_frequency.into()]),
        Kind::Geometry => {
            let g = entry.geometry;
            for (k, v) in [g.input_primitive, g.output_topology, 1].into_iter().enumerate() {
                info[4 * k..4 * k + 4].copy_from_slice(&v.to_le_bytes());
            }
            info[12] = entry.output_position.into();
            info[26..28].copy_from_slice(&(g.max_vertices as u16).to_le_bytes());
        }
        Kind::Mesh => {
            let s = entry.mesh;
            info[0..4].copy_from_slice(&group_shared.to_le_bytes());
            info[8..12].copy_from_slice(&s.payload_bytes.to_le_bytes());
            info[12..14].copy_from_slice(&(s.max_vertices as u16).to_le_bytes());
            info[14..16].copy_from_slice(&(s.max_primitives as u16).to_le_bytes());
            info[26] = Entry::vectors(&entry.primitive_outputs, 0) as u8;
            info[27] = s.topology as u8;
        }
        _ => {}
    }
    let (min_lanes, max_lanes) = entry.wave_size.map_or((0, u32::MAX), |w| (w, w));
    info[16..20].copy_from_slice(&min_lanes.to_le_bytes());
    info[20..24].copy_from_slice(&max_lanes.to_le_bytes());
    let sigs = [&entry.inputs, &entry.outputs, &entry.primitive_outputs];
    let input_vectors = Entry::vectors(&entry.inputs, 0);
    let output_vectors: [u32; 4] = std::array::from_fn(|s| Entry::vectors(&entry.outputs, s as u8));
    info[24] = entry.kind as u8;
    info[28] = entry.inputs.len() as u8;
    info[29] = entry.outputs.len() as u8;
    info[30] = entry.primitive_outputs.len() as u8;
    info[31] = input_vectors as u8;
    for (s, v) in output_vectors.iter().enumerate() {
        info[32 + s] = *v as u8;
    }
    for (i, t) in entry.threads.iter().enumerate() {
        info[36 + 4 * i..40 + 4 * i].copy_from_slice(&t.to_le_bytes());
    }
    let mut strings = Strings(vec![0]);
    let mut indices: Vec<u32> = Vec::new();
    let mut elements = Vec::new();
    for e in sigs.iter().flat_map(|s| s.iter()) {
        let name = if e.semantic == semantic::ARBITRARY || e.start_row == UNALLOCATED { strings.insert(&e.name) } else { 0 };
        let index = find_run(&indices, &e.indices).unwrap_or_else(|| {
            indices.extend_from_slice(&e.indices);
            indices.len() - e.indices.len()
        });
        let allocated = e.start_row != UNALLOCATED;
        elements.extend_from_slice(&name.to_le_bytes());
        elements.extend_from_slice(&(index as u32).to_le_bytes());
        elements.extend_from_slice(&[
            e.rows() as u8,
            if allocated { e.start_row as u8 } else { 0 },
            e.cols | if allocated { e.start_col << 4 | 1 << 6 } else { 0 },
            e.semantic,
            register_type(e.component),
            e.interp,
            e.stream << 4,
            0,
        ]);
    }
    let name = strings.insert(&entry.name);
    info[48..52].copy_from_slice(&name.to_le_bytes());

    let info_size = [24, 36, 48, 52][version as usize];
    let mut out = Vec::new();
    let word = |out: &mut Vec<u8>, w: u32| out.extend_from_slice(&w.to_le_bytes());
    word(&mut out, info_size);
    out.extend_from_slice(&info[..info_size as usize]);
    let mut binds: Vec<_> = entry.resources.iter().collect();
    binds.sort_by_key(|r| match r.class {
        Class::Cbv => 0,
        Class::Sampler => 1,
        Class::Srv => 2,
        Class::Uav => 3,
    });
    word(&mut out, binds.len() as u32);
    if !binds.is_empty() {
        let size = if version >= 2 { 24 } else { 16 };
        word(&mut out, size);
        for r in binds {
            let raw_or_structured = match r.shape {
                shape::RAW_BUFFER => 1,
                shape::STRUCTURED_BUFFER => 2,
                _ => 0,
            };
            let ty = match r.class {
                Class::Sampler => 1,
                Class::Cbv => 2,
                Class::Srv => 3 + raw_or_structured,
                Class::Uav if r.counter => 9,
                Class::Uav => 6 + raw_or_structured,
            };
            let upper = if r.count == u32::MAX { u32::MAX } else { r.lower + r.count - 1 };
            for w in [ty, r.space, r.lower, upper] {
                word(&mut out, w);
            }
            if version >= 2 {
                word(&mut out, r.shape.into());
                word(&mut out, 0);
            }
        }
    }
    if version == 0 {
        return out;
    }
    strings.0.resize(strings.0.len().next_multiple_of(4), 0);
    word(&mut out, strings.0.len() as u32);
    out.extend_from_slice(&strings.0);
    word(&mut out, indices.len() as u32);
    for i in &indices {
        word(&mut out, *i);
    }
    if !elements.is_empty() {
        word(&mut out, 16);
        out.extend_from_slice(&elements);
    }
    let inputs = input_vectors * 4;
    let outputs = output_vectors[0];
    if inputs > 0 && outputs > 0 {
        let words = outputs.div_ceil(8);
        for i in 0..inputs {
            let mask = entry.dependencies.get(i as usize).copied().unwrap_or(0);
            for w in 0..words {
                word(&mut out, (mask >> (32 * w)) as u32);
            }
        }
    }
    out
}

fn find_run(table: &[u32], run: &[u32]) -> Option<usize> {
    if run.is_empty() {
        return Some(0);
    }
    table.windows(run.len()).position(|w| w == run)
}
