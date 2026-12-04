//! What a DXIL shader declares about itself: its stage, signatures, resources and properties. One [`Entry`] is written
//! twice, as the module's `dx.*` metadata ([`Entry::metadata`]) and as the container parts the runtime reads
//! (`ISG1`/`OSG1`/`PSG1`, `PSV0`, `SFI0`, in [`super::container`]); the validator rejects a container where the two
//! disagree, so both come from here.

use super::module::{Const, FuncId, MdId, Module, Type, TypeId, Value};

/// The shader's stage, with DXIL's shader kind numbers. Tessellation and amplification stages need state of their own
/// in the metadata and `PSV0`, and come with the translator's support for them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Pixel = 0,
    Vertex = 1,
    Geometry = 2,
    Compute = 5,
    /// Shader model 6.5 and up, with its state in [`Entry::mesh`].
    Mesh = 13,
}

impl Kind {
    pub fn prefix(self) -> &'static str {
        match self {
            Kind::Pixel => "ps",
            Kind::Vertex => "vs",
            Kind::Geometry => "gs",
            Kind::Compute => "cs",
            Kind::Mesh => "ms",
        }
    }
}

/// DXIL's semantic kinds.
pub mod semantic {
    pub const ARBITRARY: u8 = 0;
    pub const VERTEX_ID: u8 = 1;
    pub const INSTANCE_ID: u8 = 2;
    pub const POSITION: u8 = 3;
    pub const RENDER_TARGET_ARRAY_INDEX: u8 = 4;
    pub const VIEWPORT_ARRAY_INDEX: u8 = 5;
    pub const CLIP_DISTANCE: u8 = 6;
    pub const CULL_DISTANCE: u8 = 7;
    pub const PRIMITIVE_ID: u8 = 10;
    pub const SAMPLE_INDEX: u8 = 12;
    pub const IS_FRONT_FACE: u8 = 13;
    pub const COVERAGE: u8 = 14;
    pub const TARGET: u8 = 16;
    pub const DEPTH: u8 = 17;
    pub const STENCIL_REF: u8 = 20;
    pub const BARYCENTRICS: u8 = 28;
    pub const CULL_PRIMITIVE: u8 = 30;
}

/// DXIL's component types.
pub mod component {
    pub const I1: u8 = 1;
    pub const I16: u8 = 2;
    pub const U16: u8 = 3;
    pub const I32: u8 = 4;
    pub const U32: u8 = 5;
    pub const I64: u8 = 6;
    pub const U64: u8 = 7;
    pub const F16: u8 = 8;
    pub const F32: u8 = 9;
    pub const F64: u8 = 10;
}

/// DXIL's interpolation modes.
pub mod interp {
    pub const UNDEFINED: u8 = 0;
    pub const CONSTANT: u8 = 1;
    pub const LINEAR: u8 = 2;
    pub const LINEAR_CENTROID: u8 = 3;
    pub const LINEAR_NOPERSPECTIVE: u8 = 4;
    pub const LINEAR_NOPERSPECTIVE_CENTROID: u8 = 5;
    pub const LINEAR_SAMPLE: u8 = 6;
    pub const LINEAR_NOPERSPECTIVE_SAMPLE: u8 = 7;
}

/// The start row of an element with no register, such as `SV_Depth`.
pub const UNALLOCATED: u32 = u32::MAX;

/// One signature element: `indices.len()` rows from `start_row`, `cols` columns from `start_col`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Element {
    pub name: String,
    pub indices: Vec<u32>,
    pub semantic: u8,
    pub component: u8,
    pub interp: u8,
    pub start_row: u32,
    pub start_col: u8,
    pub cols: u8,
    /// The columns the shader reads (inputs) or writes (outputs), bit 0 for `start_col`.
    pub usage: u8,
    pub stream: u8,
}

impl Element {
    pub fn rows(&self) -> u32 {
        self.indices.len() as u32
    }

    /// The register mask of its columns.
    pub fn mask(&self) -> u8 {
        ((1u8 << self.cols) - 1) << self.start_col
    }

    pub fn end_row(&self) -> u32 {
        self.start_row + self.rows()
    }
}

/// The resource classes, with the numbers `dx.op.createHandle` takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Class {
    Srv = 0,
    Uav = 1,
    Cbv = 2,
    Sampler = 3,
}

/// DXIL's resource kinds.
pub mod shape {
    pub const TEXTURE_1D: u8 = 1;
    pub const TEXTURE_2D: u8 = 2;
    pub const TEXTURE_2D_MS: u8 = 3;
    pub const TEXTURE_3D: u8 = 4;
    pub const TEXTURE_CUBE: u8 = 5;
    pub const TEXTURE_1D_ARRAY: u8 = 6;
    pub const TEXTURE_2D_ARRAY: u8 = 7;
    pub const TEXTURE_2D_MS_ARRAY: u8 = 8;
    pub const TEXTURE_CUBE_ARRAY: u8 = 9;
    pub const TYPED_BUFFER: u8 = 10;
    pub const RAW_BUFFER: u8 = 11;
    pub const STRUCTURED_BUFFER: u8 = 12;
    pub const CBUFFER: u8 = 13;
    pub const SAMPLER: u8 = 14;
}

/// A range of descriptors the shader binds: `count` registers of `class` from `lower` in `space` (`u32::MAX` is
/// unbounded).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resource {
    pub class: Class,
    pub shape: u8,
    pub space: u32,
    pub lower: u32,
    pub count: u32,
    /// The element's component type, for typed buffers and textures.
    pub element: u8,
    /// The element's size, for structured buffers.
    pub stride: u32,
    /// A constant buffer's size in bytes.
    pub size: u32,
    pub globally_coherent: bool,
    pub counter: bool,
    pub rasterizer_ordered: bool,
    pub comparison_sampler: bool,
}

impl Resource {
    pub fn new(class: Class, shape: u8, space: u32, lower: u32, count: u32) -> Self {
        Resource {
            class,
            shape,
            space,
            lower,
            count,
            element: 0,
            stride: 0,
            size: 0,
            globally_coherent: false,
            counter: false,
            rasterizer_ordered: false,
            comparison_sampler: false,
        }
    }
}

/// A geometry shader's state, in its metadata and `PSV0`: DXIL's input primitive (3 triangles), most vertices emitted
/// and output topology (5 triangle strips), on stream 0 alone, one instance.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GeometryInfo {
    pub input_primitive: u32,
    pub max_vertices: u32,
    pub output_topology: u32,
}

/// A mesh shader's output topology, with DXIL's numbers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Topology {
    Line = 1,
    #[default]
    Triangle = 2,
}

/// A mesh shader's state, in its metadata and `PSV0`: the most vertices and primitives one group outputs, what they
/// form, and the payload it reads from an amplification shader (0 with none). Its thread-group size is
/// [`Entry::threads`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MeshInfo {
    pub max_vertices: u32,
    pub max_primitives: u32,
    pub topology: Topology,
    pub payload_bytes: u32,
}

/// Pixel shader facts the runtime reads from `PSV0`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PixelInfo {
    pub depth_output: bool,
    pub sample_frequency: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub kind: Kind,
    /// The shader model's minor version (6.x). The DXIL version is 1.x with the same minor.
    pub model: u32,
    /// The validator version the module is written for, (major, minor); it fixes the `PSV0` layout.
    pub validator: (u32, u32),
    pub name: String,
    pub inputs: Vec<Element>,
    /// A mesh shader's per-vertex outputs, like any other stage's outputs.
    pub outputs: Vec<Element>,
    /// A mesh shader's per-primitive outputs (`PSG1`); empty for every other stage.
    pub primitive_outputs: Vec<Element>,
    /// In `dx.resources` order within each class: each resource's ID is its position among its class.
    pub resources: Vec<Resource>,
    pub threads: [u32; 3],
    /// The lanes per wave the shader needs (`WaveSize`), when it depends on them. Only a compute shader can pin them;
    /// the host may run a mesh shader in waves of 32 or 64 lanes.
    pub wave_size: Option<u32>,
    /// The shader flags of the entry's metadata.
    pub flags: u64,
    /// The feature bits of the `SFI0` part.
    pub features: u64,
    pub pixel: PixelInfo,
    pub geometry: GeometryInfo,
    pub mesh: MeshInfo,
    pub output_position: bool,
    /// For each input scalar (`row * 4 + column`), the output scalars of stream 0 it contributes to.
    pub dependencies: Vec<u128>,
}

impl Entry {
    pub fn new(kind: Kind, model: u32) -> Self {
        debug_assert!(kind != Kind::Mesh || model >= 5, "a mesh shader needs shader model 6.5");
        Entry {
            kind,
            model,
            validator: (1, 8),
            name: "main".to_owned(),
            inputs: Vec::new(),
            outputs: Vec::new(),
            primitive_outputs: Vec::new(),
            resources: Vec::new(),
            threads: [0; 3],
            wave_size: None,
            flags: 0,
            features: 0,
            pixel: PixelInfo::default(),
            geometry: GeometryInfo::default(),
            mesh: MeshInfo::default(),
            output_position: false,
            dependencies: Vec::new(),
        }
    }

    /// The ID of the `index`th resource within its class.
    pub fn resource_id(&self, index: usize) -> u32 {
        let class = self.resources[index].class;
        self.resources[..index].iter().filter(|r| r.class == class).count() as u32
    }

    /// Scalars up to the last column any element of `sig` uses, as the view-ID state counts them.
    pub(crate) fn scalars(sig: &[Element]) -> u32 {
        sig.iter()
            .filter(|e| e.start_row != UNALLOCATED)
            .map(|e| (e.end_row() - 1) * 4 + u32::from(e.start_col + e.cols))
            .max()
            .unwrap_or(0)
    }

    pub(super) fn vectors(sig: &[Element], stream: u8) -> u32 {
        sig.iter().filter(|e| e.stream == stream && e.start_row != UNALLOCATED).map(Element::end_row).max().unwrap_or(0)
    }

    /// The module's `dx.*` metadata for this entry, whose function is `func`.
    pub fn metadata(&self, m: &mut Module, func: FuncId) {
        let ident = m.md_str(&ident());
        let ident = m.md_node(vec![Some(ident)]);
        m.named_md("llvm.ident", vec![ident]);
        let (a, b) = (m.md_i32(1), m.md_i32(self.model.into()));
        let version = m.md_node(vec![Some(a), Some(b)]);
        m.named_md("dx.version", vec![version]);
        let (a, b) = (m.md_i32(self.validator.0.into()), m.md_i32(self.validator.1.into()));
        let valver = m.md_node(vec![Some(a), Some(b)]);
        m.named_md("dx.valver", vec![valver]);
        let (k, major, minor) = (m.md_str(self.kind.prefix()), m.md_i32(6), m.md_i32(self.model.into()));
        let model = m.md_node(vec![Some(k), Some(major), Some(minor)]);
        m.named_md("dx.shaderModel", vec![model]);

        let resources = self.resources_md(m);
        if let Some(r) = resources {
            m.named_md("dx.resources", vec![r]);
        }
        if let Some(state) = self.view_id_state(m) {
            m.named_md("dx.viewIdState", vec![state]);
        }
        let sigs = [signature_md(m, &self.inputs), signature_md(m, &self.outputs), signature_md(m, &self.primitive_outputs)];
        let sigs = sigs.iter().any(Option::is_some).then(|| m.md_node(sigs.to_vec()));
        let props = self.properties_md(m);
        let f = m.md_value(Value::Func(func));
        let name = m.md_str(&self.name);
        let entry = m.md_node(vec![Some(f), Some(name), sigs, resources, props]);
        m.named_md("dx.entryPoints", vec![entry]);
    }

    fn resources_md(&self, m: &mut Module) -> Option<MdId> {
        if self.resources.is_empty() {
            return None;
        }
        let i32_ty = m.int(32);
        let mut lists: [Vec<Option<MdId>>; 4] = Default::default();
        for (i, r) in self.resources.iter().enumerate() {
            let symbol_ty = resource_symbol_type(m, r.class, i32_ty);
            let symbol_ptr = m.pointer(symbol_ty, 0);
            let symbol = m.undef(symbol_ptr);
            let mut ops = vec![
                Some(m.md_i32(self.resource_id(i).into())),
                Some(m.md_value(symbol)),
                Some(m.md_str("")),
                Some(m.md_i32(r.space.into())),
                Some(m.md_i32(r.lower.into())),
                Some(m.md_i32(if r.count == u32::MAX { -1 } else { r.count.into() })),
            ];
            let mut tags = Vec::new();
            match r.class {
                Class::Srv | Class::Uav => {
                    ops.push(Some(m.md_i32(r.shape.into())));
                    if r.class == Class::Uav {
                        for flag in [r.globally_coherent, r.counter, r.rasterizer_ordered] {
                            let c = m.i1(flag);
                            ops.push(Some(m.md_value(c)));
                        }
                    } else {
                        ops.push(Some(m.md_i32(0)));
                    }
                    if r.element != 0 {
                        tags.extend([0, i64::from(r.element)]);
                    }
                    if r.shape == shape::STRUCTURED_BUFFER {
                        tags.extend([1, i64::from(r.stride)]);
                    }
                }
                Class::Cbv => ops.push(Some(m.md_i32(r.size.into()))),
                Class::Sampler => ops.push(Some(m.md_i32(r.comparison_sampler.into()))),
            }
            let extra = (!tags.is_empty()).then(|| {
                let ops = tags.into_iter().map(|t| Some(m.md_i32(t))).collect();
                m.md_node(ops)
            });
            ops.push(extra);
            let node = m.md_node(ops);
            lists[r.class as usize].push(Some(node));
        }
        let lists = lists.map(|l| (!l.is_empty()).then(|| m.md_node(l)));
        Some(m.md_node(lists.to_vec()))
    }

    fn properties_md(&self, m: &mut Module) -> Option<MdId> {
        let mut ops = Vec::new();
        if self.flags != 0 {
            ops.push(Some(m.md_i32(0)));
            let c = m.int_const(64, self.flags as i64);
            ops.push(Some(m.md_value(c)));
        }
        if self.kind == Kind::Geometry {
            let g = self.geometry;
            ops.push(Some(m.md_i32(1)));
            let state = [g.input_primitive, g.max_vertices, 1, g.output_topology, 1].map(|v| Some(m.md_i32(v.into())));
            ops.push(Some(m.md_node(state.to_vec())));
        }
        if self.kind == Kind::Compute {
            ops.push(Some(m.md_i32(4)));
            let threads = self.threads.map(|t| Some(m.md_i32(t.into())));
            ops.push(Some(m.md_node(threads.to_vec())));
        }
        if self.kind == Kind::Mesh {
            let s = self.mesh;
            ops.push(Some(m.md_i32(9)));
            let threads = self.threads.map(|t| Some(m.md_i32(t.into())));
            let threads = m.md_node(threads.to_vec());
            let state = [s.max_vertices, s.max_primitives, s.topology as u32, s.payload_bytes].map(|v| Some(m.md_i32(v.into())));
            ops.push(Some(m.md_node([&[Some(threads)][..], &state].concat())));
        }
        debug_assert!(self.kind == Kind::Compute || self.wave_size.is_none(), "WaveSize is only for compute shaders");
        if let Some(lanes) = self.wave_size {
            ops.push(Some(m.md_i32(11)));
            let lanes = m.md_i32(lanes.into());
            ops.push(Some(m.md_node(vec![Some(lanes)])));
        }
        (!ops.is_empty()).then(|| m.md_node(ops))
    }

    /// The serialized view-ID state: input scalars, then for each output stream (four in a geometry shader, whose
    /// streams past 0 are empty) its scalars and, for each input scalar, the bit mask of the outputs it reaches. A mesh
    /// shader, which has no inputs, ends with its primitive outputs' scalars.
    fn view_id_state(&self, m: &mut Module) -> Option<MdId> {
        if self.kind == Kind::Compute {
            return None;
        }
        let inputs = Self::scalars(&self.inputs);
        let outputs = Self::scalars(&self.outputs);
        let words = outputs.div_ceil(32);
        let mut state = vec![inputs, outputs];
        for i in 0..inputs {
            let mask = self.dependencies.get(i as usize).copied().unwrap_or(0);
            state.extend((0..words).map(|w| (mask >> (32 * w)) as u32));
        }
        if self.kind == Kind::Geometry {
            state.extend([0; 3]);
        }
        if self.kind == Kind::Mesh {
            state.push(Self::scalars(&self.primitive_outputs));
        }
        let i32_ty = m.int(32);
        let ty = m.ty(Type::Array(state.len() as u64, i32_ty));
        let elements = state.into_iter().map(|v| m.constant(Const::Int(i32_ty, i64::from(v as i32)))).collect();
        let array = m.constant(Const::Aggregate(ty, elements));
        let md = m.md_value(Value::Const(array));
        Some(m.md_node(vec![Some(md)]))
    }
}

/// The named struct a resource's metadata points at; only its being a struct matters to the validator.
fn resource_symbol_type(m: &mut Module, class: Class, i32_ty: TypeId) -> TypeId {
    let name = match class {
        Class::Srv => "struct.xsemu.srv",
        Class::Uav => "struct.xsemu.uav",
        Class::Cbv => "struct.xsemu.cbv",
        Class::Sampler => "struct.xsemu.sampler",
    };
    m.ty(Type::Struct(Some(name.to_owned()), vec![i32_ty]))
}

fn signature_md(m: &mut Module, sig: &[Element]) -> Option<MdId> {
    if sig.is_empty() {
        return None;
    }
    let elements = sig
        .iter()
        .enumerate()
        .map(|(id, e)| {
            let indices = e.indices.iter().map(|&i| Some(m.md_i32(i.into()))).collect();
            let usage = (e.usage != 0).then(|| {
                let (tag, mask) = (m.md_i32(3), m.md_i32(e.usage.into()));
                m.md_node(vec![Some(tag), Some(mask)])
            });
            let ops = vec![
                Some(m.md_i32(id as i64)),
                Some(m.md_str(&e.name)),
                Some(m.md_i8(e.component.into())),
                Some(m.md_i8(e.semantic.into())),
                Some(m.md_node(indices)),
                Some(m.md_i8(e.interp.into())),
                Some(m.md_i32(e.rows().into())),
                Some(m.md_i8(e.cols.into())),
                Some(m.md_i32(if e.start_row == UNALLOCATED { -1 } else { e.start_row.into() })),
                Some(m.md_i8(if e.start_row == UNALLOCATED { -1 } else { e.start_col.into() })),
                usage,
            ];
            Some(m.md_node(ops))
        })
        .collect();
    Some(m.md_node(elements))
}

/// The module's `llvm.ident`: the crate and its version, and under the tests' feature the nonce
/// [`crate::testing::set_ident_nonce`] set, so a driver's cache, which keys on the module, can't have seen it.
fn ident() -> String {
    let ident = concat!("xsemu-shader ", env!("CARGO_PKG_VERSION"));
    #[cfg(any(test, feature = "testing"))]
    if let n @ 1.. = crate::testing::IDENT_NONCE.load(std::sync::atomic::Ordering::Relaxed) {
        return format!("{ident} {n:08x}");
    }
    ident.to_string()
}
