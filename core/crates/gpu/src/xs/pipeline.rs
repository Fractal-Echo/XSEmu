//! Pipelines on the host: the console's pipeline state object, made from a title's containers through `compute.rs`
//! (each program translated) and `graphics.rs` (what a graphics pipeline asks for) against the binding contract's root
//! signatures, and the graphics list's `SetPipelineState`, `Dispatch` and `DispatchX`. Draws aren't built yet.
//!
//! The host root signatures (`b0` the user data, `b1` the `Bindings`, both root CBVs, with both descriptor heaps
//! directly indexed) are made once per device, when the first pipeline of their kind is: compute's with one `b0`,
//! graphics' with a `b0` per stage, each visible to its stage alone. A pipeline keeps the title's root signature as
//! its identity; what binds is each program's own root layout.
//!
//! Under `gpu.lazy_pipelines` (on by default) a creation call only checks what it is given and keeps a [`Recipe`]: the
//! parsed programs, the vertex program's links and fetches, and the state. The pipeline is built (each program
//! translated, its code placed, the host pipeline compiled) as one job on the compile pool the first time a draw or
//! dispatch binds it; that draw is skipped under `gpu.skip_compiling`, and a refusal then drops each draw that binds the
//! pipeline. A title makes its whole library of pipelines at start and binds a few of them, so the rest never cost a
//! translation, a compile or the driver's memory. Off, a creation call builds the pipeline as it always did.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::*;
use xsemu_shader::binding::{BINDINGS, ConstantTable, SPACE, USER_DATA};
use xsemu_shader::container::native::RootParam;
use xsemu_shader::container::{HwStage, NativeProgram, Shader, StageIo};
use xsemu_shader::translate::{self, BufferPlace, ImagePair, Known};
use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

use super::abi::{Guid, Iface};
use super::capture;
use super::com::{Class, Com, ComPtr, E_FAIL, E_INVALIDARG, E_NOTIMPL, Hresult, Unknown, hand_out};
use super::compile::{self, Need, Pending};
use super::compute::{self, ComputeStream, Program, dispatch_groups};
use super::device::{Device, name_host};
use super::failures::{failed, failed_each};
use super::graphics::{self, Expanded, Graphics, Stage};
use super::list::GraphicsList;
use super::pipeline_cache;
use super::pipeline_stats::{self, STATS};
use super::record;
use super::rootsig::TableSpan;
use super::serialized;
use super::signature::RootSignature;
use windows::core::Interface;

/// The compute root signature's parameters: `b0` and `b1`.
pub const USER_DATA_PARAM: u32 = 0;
pub const BINDINGS_PARAM: u32 = 1;
/// The graphics root signature's: a `b0` per stage in `Stage::ALL`'s order, then `b1`.
pub const GRAPHICS_BINDINGS_PARAM: u32 = Stage::ALL.len() as u32;

/// The graphics root signature's parameter holding `stage`'s `b0`.
pub fn user_data_param(stage: Stage) -> u32 {
    Stage::ALL.iter().position(|&s| s == stage).expect("every stage") as u32
}
fn visibility(stage: Stage) -> D3D12_SHADER_VISIBILITY {
    match stage {
        Stage::Vertex => D3D12_SHADER_VISIBILITY_VERTEX,
        Stage::Pixel => D3D12_SHADER_VISIBILITY_PIXEL,
        Stage::Mesh => D3D12_SHADER_VISIBILITY_MESH,
        Stage::Amplification => D3D12_SHADER_VISIBILITY_AMPLIFICATION,
    }
}

/// The console's pipeline state object. Its first field is the 32-byte packet a title's inlined `SetPipelineState`
/// would copy, read only when the list's put buffer has room, which the Core's lists never have; it stays zero.
#[repr(C)]
pub struct PipelineState {
    packet: [u32; 8],
    /// Its programs and host pipeline once built: at creation, or with `gpu.lazy_pipelines` when first bound.
    built: OnceLock<Pending<Result<Built, Refusal>>>,
    /// Its builds for the V# words its draws and dispatches bound, one per shape, under `gpu.specialize_buffers`; a bind
    /// of a shape past the last takes `built`.
    variants: [OnceLock<(Shape, Building)>; VARIANTS],
    /// Whether its binds take the variant for the V# words they bind (`gpu.specialize_buffers` with lazy pipelines).
    specialize: bool,
    /// What it is built from, and what the pipelines derived from it are; `None` only for the tests' pipelines.
    recipe: Option<Recipe>,
    /// The console's primitives its draws expand through its geometry shader.
    pub expanded: Expanded,
    /// The title's root signature, kept as the pipeline's identity and for its tables' spans; `None` when it gave none.
    root_signature: Option<ComPtr<RootSignature>>,
    /// The name the title gave it, for its host pipeline whenever that is made.
    name: Arc<Mutex<Option<Vec<u16>>>>,
    /// Whether a draw or dispatch has bound it yet.
    bound_once: AtomicBool,
    /// Whether a V# a bind read from one of its volatile tables changed before the list ran: its binds read none from then
    /// on.
    pub volatile_changed: AtomicBool,
    /// Its programs as `gpu.time_calls` names them, worked out the first time they're asked for.
    named: OnceLock<Vec<super::call_times::Program>>,
    device: ComPtr<Device>,
}

/// What a bind read for each of a pipeline's programs, in its recipe's order: the V# words its build is written for.
type Shape = Vec<Known>;

/// A pipeline's build, on the compile pool or made.
type Building = Pending<Result<Built, Refusal>>;

/// The most shapes one pipeline is built for; a bind of another takes the build that reads each V# as it runs.
const VARIANTS: usize = 4;

/// A built pipeline: what its draws and dispatches bind, and its host pipeline.
pub struct Built {
    pub programs: Programs,
    host: Pending<Result<ID3D12PipelineState, Refusal>>,
}

/// What a pipeline is built from: everything translation reads, kept from the creation call.
#[derive(Clone)]
enum Recipe {
    Compute { program: Arc<StageRecipe>, threads: [u32; 3] },
    Graphics(Arc<GraphicsRecipe>),
}

impl Recipe {
    /// Its programs, in the order a [`Shape`] holds them.
    fn programs(&self) -> Vec<&StageRecipe> {
        match self {
            Recipe::Compute { program, .. } => vec![program],
            Recipe::Graphics(r) => r.stages.programs.iter().map(|(_, s)| s).collect(),
        }
    }
}

/// A graphics pipeline's state and its programs, which the pipelines derived from it share.
struct GraphicsRecipe {
    g: Graphics,
    stages: Arc<Stages>,
}

/// `g` as a recipe keeps it, past the creation call: its title addresses (the programs' bytecode, the input layout)
/// are no longer the title's to read, so only whether each program is there is kept.
fn kept(mut g: Graphics) -> Graphics {
    for b in [&mut g.vs, &mut g.ps, &mut g.ds, &mut g.hs, &mut g.gs, &mut g.amplification, &mut g.mesh] {
        b.at = u64::from(b.at != 0);
    }
    g.input_layout = (0, 0);
    g
}

/// A graphics pipeline's programs, translated and placed once for it and every pipeline derived from it.
struct Stages {
    programs: Vec<(Stage, StageRecipe)>,
    /// A serialized pipeline's refusal names every program's reason, a container pipeline's the first.
    serialized: bool,
    /// Each shape's build, made once for every pipeline running these stages.
    built: Mutex<Vec<(Shape, StagesOnce)>>,
}

/// One shape's build of a pipeline's stages, made once.
type StagesOnce = Arc<OnceLock<Result<BuiltStages, Refusal>>>;

/// What the stages bind, and each one's DXIL for the host pipelines compiled from them.
type BuiltStages = (Arc<[(Stage, Bound)]>, Vec<(Stage, Arc<Vec<u8>>)>);

impl Stages {
    fn new(programs: Vec<(Stage, StageRecipe)>, serialized: bool) -> Arc<Stages> {
        Arc::new(Stages { programs, serialized, built: Mutex::default() })
    }

    /// The stages translated for `shape` and placed on `device`, the first time any pipeline running them is built
    /// for it.
    fn built(&self, device: &Device, shape: &[Known]) -> Result<BuiltStages, Refusal> {
        let once = {
            let mut built = self.built.lock().unwrap_or_else(|e| e.into_inner());
            match built.iter().find(|(s, _)| s[..] == *shape) {
                Some((_, once)) => once.clone(),
                None => {
                    let once = Arc::new(OnceLock::new());
                    built.push((shape.to_vec(), once.clone()));
                    once
                }
            }
        };
        once.get_or_init(|| {
            let mut programs = Vec::new();
            let mut refusals: Vec<Refusal> = Vec::new();
            for (k, (stage, s)) in self.programs.iter().enumerate() {
                match translated(device, s, shape.get(k).unwrap_or(&Known::default())) {
                    Ok(program) => programs.push((*stage, program)),
                    Err(refusal) if self.serialized => refusals.push(refusal),
                    Err(refusal) => return Err(refusal),
                }
            }
            if let Some(&(hr, _)) = refusals.first() {
                return Err((hr, refusals.into_iter().map(|(_, why)| why).collect::<Vec<_>>().join("; ")));
            }
            let dxil = programs.iter_mut().map(|(s, p)| (*s, std::mem::take(&mut p.dxil))).collect();
            let stages = programs.into_iter().map(|(s, p)| Ok((s, bound(device, p)?))).collect::<Result<Vec<_>, Refusal>>()?;
            Ok((stages.into(), dxil))
        })
        .clone()
    }
}

/// One program as translation takes it, and how its refusal is named.
struct StageRecipe {
    native: Arc<NativeProgram>,
    params: Option<Vec<(u8, u8)>>,
    attributes: Vec<translate::Attribute>,
    named: String,
    /// Where its V#s are read from, found on the compile pool at its first bind under `gpu.specialize_buffers`.
    places: OnceLock<Pending<Found>>,
    /// Whether it traces rays ([`translate::traces_rays`]), found at its first build.
    rays: OnceLock<bool>,
    /// Its digest in the pipeline record, once recorded; `None` while no record is open.
    recorded: OnceLock<Option<record::Digest>>,
}

impl StageRecipe {
    fn new(native: Arc<NativeProgram>, params: Option<Vec<(u8, u8)>>, attributes: Vec<translate::Attribute>, named: String) -> Self {
        StageRecipe { native, params, attributes, named, places: OnceLock::new(), rays: OnceLock::new(), recorded: OnceLock::new() }
    }

    /// The program recorded in the pipeline record the first time a pipeline running it is, and its digest there.
    fn recorded(&self) -> Option<record::Digest> {
        *self
            .recorded
            .get_or_init(|| record::program(&self.native, self.params.as_deref(), &self.attributes, &self.named, self.traces_rays()))
    }

    fn traces_rays(&self) -> bool {
        *self.rays.get_or_init(|| {
            let _scope = owner_scope(Owner::GpuObjects);
            translate::traces_rays(&self.native)
        })
    }

    /// Where the program's V#s are read from ([`translate::buffer_places`]) and its image pairs ([`translate::image_pairs`]),
    /// none where it can't be built, and whether it traces rays.
    fn places(&self) -> &Pending<Found> {
        self.places.get_or_init(|| {
            let native = self.native.clone();
            Pending::make(Need::Bound, move || {
                let _scope = owner_scope(Owner::GpuObjects);
                Found {
                    places: translate::buffer_places(&native).unwrap_or_default(),
                    pairs: translate::image_pairs(&native),
                    rays: translate::traces_rays(&native),
                }
            })
        })
    }
}

/// What a bind reads for a program of a root layout with V#s at those places and those image pairs.
pub type Reads<'a> = dyn Fn(&[RootParam], &[BufferPlace], &[ImagePair]) -> Known + 'a;

/// What a program's first bind finds on the compile pool under `gpu.specialize_buffers`.
struct Found {
    places: Vec<BufferPlace>,
    pairs: Vec<ImagePair>,
    rays: bool,
}

/// A translated program as a pipeline binds it.
pub struct Bound {
    /// Where the program takes its root parameters, for the binder.
    pub layout: Vec<RootParam>,
    /// The program's code where it reads it; its address goes in `b0`.
    pub code: super::code::Code,
    /// The root slots the program reads images through.
    pub heap_slots: Vec<u32>,
    /// The root constants it reads a table's address from (`Translated::constant_tables`).
    pub constant_tables: Vec<ConstantTable>,
}

/// What a pipeline runs.
pub enum Programs {
    Compute {
        program: Bound,
        threads: [u32; 3],
    },
    /// Each stage it has, whose `b0` is that stage's parameter of the graphics root signature.
    Graphics(Arc<[(Stage, Bound)]>),
}

#[cfg(test)]
mod compile_cost;
pub mod warm;

#[cfg(test)]
impl PipelineState {
    /// A graphics pipeline with no stages whose host pipeline is `host`, for the tests of a compile still running.
    pub(super) fn pending_for_tests(device: ComPtr<Device>, host: Pending<Result<ID3D12PipelineState, Refusal>>) -> PipelineState {
        PipelineState::ready(device, Built { programs: Programs::Graphics(Arc::new([])), host })
    }

    /// A graphics pipeline of host-built `host` whose stages take their root arguments as `stages` lays them out, for
    /// the draw tests while the translator has no vertex stage.
    pub(super) fn graphics_for_tests(
        device: ComPtr<Device>,
        host: ID3D12PipelineState,
        stages: Vec<(Stage, Vec<RootParam>)>,
    ) -> PipelineState {
        let d = &device.inner;
        let stages = stages
            .into_iter()
            .map(|(s, layout)| {
                (
                    s,
                    Bound {
                        layout,
                        code: d.code.place(&d.gpu.device, &d.bindless, &[0xBF81_0000]).unwrap(),
                        heap_slots: Vec::new(),
                        constant_tables: Vec::new(),
                    },
                )
            })
            .collect::<Vec<_>>();
        PipelineState::ready(device, Built { programs: Programs::Graphics(stages.into()), host: Pending::ready(Ok(host)) })
    }

    fn ready(device: ComPtr<Device>, built: Built) -> PipelineState {
        PipelineState {
            packet: [0; 8],
            built: OnceLock::from(Pending::ready(Ok(built))),
            variants: Default::default(),
            specialize: false,
            recipe: None,
            expanded: Expanded::None,
            root_signature: None,
            name: Arc::default(),
            bound_once: AtomicBool::new(false),
            volatile_changed: AtomicBool::new(false),
            named: OnceLock::new(),
            device,
        }
    }
}

impl PipelineState {
    /// Its programs as `gpu.time_calls` names them, worked out once: from what it was made of, or for one built at
    /// creation, from its build once that's made (nothing until then).
    pub fn programs_named(&self) -> &[super::call_times::Program] {
        if let Some(named) = self.named.get() {
            return named;
        }
        let named: Vec<super::call_times::Program> = match &self.recipe {
            Some(r) => r.programs().iter().map(|s| super::call_times::Program::of(&s.native.code)).collect(),
            None => match self.built.get().and_then(|b| b.try_get()) {
                Some(Ok(built)) => match &built.programs {
                    Programs::Compute { program, .. } => vec![program.code.program],
                    Programs::Graphics(stages) => stages.iter().map(|(_, p)| p.code.program).collect(),
                },
                _ => return &[],
            },
        };
        self.named.get_or_init(|| named)
    }

    /// Whether one of its programs traces rays, or comes from the acceleration-structure builder, worked out once each.
    fn traces_rays(&self) -> bool {
        match &self.recipe {
            Some(Recipe::Compute { program, .. }) => program.traces_rays(),
            Some(Recipe::Graphics(r)) => r.stages.programs.iter().any(|(_, s)| s.traces_rays()),
            None => false,
        }
    }

    /// What each of its root signature's parameters spans as a descriptor table; nothing without one.
    pub fn table_spans(&self) -> &[Option<TableSpan>] {
        self.root_signature.as_ref().map_or(&[], |r| &r.inner.tables)
    }

    /// Whether each of its root signature's parameters is a table whose descriptors are static while set; nothing without
    /// one.
    pub fn static_tables(&self) -> &[bool] {
        self.root_signature.as_ref().map_or(&[], |r| &r.inner.static_tables)
    }

    /// What a draw or dispatch binds: the programs and the host pipeline, built the first time it is asked for under
    /// `gpu.lazy_pipelines`. `Err` when it was refused; while it is built or compiled, `Err` with
    /// [`compile::COMPILING`], counted, under [`compile::skips`], else it waits.
    ///
    /// Under `gpu.specialize_buffers`, `read` gives what the bind reads for a program of its root layout whose V#s are
    /// read at those places and whose images make those pairs, and the pipeline is built for those words and whether the
    /// pairs are apart; a bind of a shape past [`VARIANTS`], or that reads nothing, takes the build that reads each V#
    /// and checks each pair as it runs.
    pub fn bind(&self, read: &Reads) -> Result<(&Programs, &ID3D12PipelineState), Refusal> {
        let first = !self.bound_once.swap(true, Ordering::Relaxed);
        if first {
            STATS.bound.fetch_add(1, Ordering::Relaxed);
            if let Some(built) = self.built.get() {
                named_when_built(built, &self.name);
            }
            if !compile::is_lazy()
                && let (Some(order), Some(recipe)) = (record::order(), self.recipe.clone())
            {
                // built at creation: recorded at its first bind all the same, off the title's thread
                drop(Pending::make(Need::Bound, move || {
                    let _scope = owner_scope(Owner::GpuObjects);
                    note(Some(order), &recipe, &[]);
                }));
            }
        }
        if !self.device.inner.raytracing && self.traces_rays() {
            if first {
                rays_off();
            }
            return Err((compile::RAYS_OFF, "its programs trace rays, and gpu.raytracing is off".into()));
        }
        let built = match self.shape(read)? {
            Some(shape) => self.variant(shape),
            None => self.generic(),
        };
        let built = ready(built)?.as_ref().map_err(|(hr, why)| (*hr, why.clone()))?;
        let host = ready(&built.host)?.as_ref().map_err(|(hr, why)| (*hr, format!("the pipeline's compile failed: {why}")))?;
        Ok((&built.programs, host))
    }

    /// What a bind reads for each of the pipeline's programs, under `gpu.specialize_buffers`; `None` where it reads no
    /// V# word and finds no images apart, or traces rays while `gpu.raytracing` is off. `Err` with [`compile::COMPILING`] while the places are found,
    /// as [`ready`] says.
    fn shape(&self, read: &Reads) -> Result<Option<Shape>, Refusal> {
        let Some(recipe) = self.recipe.as_ref().filter(|_| self.specialize) else { return Ok(None) };
        let mut shape = Vec::new();
        for s in recipe.programs() {
            let found = ready(s.places())?;
            if found.rays && !self.device.inner.raytracing {
                return Ok(None);
            }
            shape.push(read(&s.native.layout, &found.places, &found.pairs));
        }
        Ok(shape.iter().any(|k| !k.buffer_word3.is_empty() || k.images_apart).then_some(shape))
    }

    /// The build for `shape`, made the first time a bind reads it; past [`VARIANTS`] shapes, the generic build.
    fn variant(&self, shape: Shape) -> &Pending<Result<Built, Refusal>> {
        for slot in &self.variants {
            let (kept, built) = slot.get_or_init(|| {
                STATS.shapes.fetch_add(1, Ordering::Relaxed);
                (shape.clone(), self.build_later(shape.clone()))
            });
            if *kept == shape {
                return built;
            }
        }
        STATS.past_shapes.fetch_add(1, Ordering::Relaxed);
        self.generic()
    }

    /// The build that reads each V# as it runs: made at creation, or the first time a bind takes it.
    fn generic(&self) -> &Pending<Result<Built, Refusal>> {
        self.built.get_or_init(|| self.build_later(Vec::new()))
    }

    /// The pipeline's build for `shape` as a job on the compile pool, named as the title named the pipeline; a refusal is
    /// counted and logged once.
    fn build_later(&self, shape: Shape) -> Pending<Result<Built, Refusal>> {
        let device = self.device.clone();
        let recipe = self.recipe.clone().expect("only the tests' pipelines have no recipe, and they are built");
        let order = record::order();
        let pending = Pending::make(Need::Bound, move || {
            let _scope = owner_scope(Owner::GpuObjects);
            note(order, &recipe, &shape);
            let built = build(&device, &recipe, false, &shape);
            if let Err((compile::RAYS_OFF, _)) = &built {
                rays_off();
            } else if let Err((hr, why)) = &built {
                STATS.late_refused.fetch_add(1, Ordering::Relaxed);
                let site = match recipe {
                    Recipe::Compute { .. } => "a compute pipeline, built at its first bind",
                    Recipe::Graphics(_) => "a graphics pipeline, built at its first bind",
                };
                let why = format!("{why}, built for {}", built_for(&shape));
                failed_each(*hr, site, &why, || format!("{why}; each draw and dispatch that binds the pipeline is dropped"));
            }
            built
        });
        named_when_built(&pending, &self.name);
        pending
    }
}

/// Records `recipe` built for `shape` in the pipeline record at `order`, the place its first bind took.
fn note(order: Option<u64>, recipe: &Recipe, shape: &[Known]) {
    let Some(order) = order else { return };
    let of = match recipe {
        Recipe::Compute { program, threads } => {
            let Some(program) = program.recorded() else { return };
            record::Of::Compute { program, threads: *threads }
        }
        Recipe::Graphics(r) => {
            let stages = r.stages.programs.iter().map(|(stage, s)| Some((*stage, s.recorded()?))).collect::<Option<Vec<_>>>();
            let Some(stages) = stages else { return };
            record::Of::Graphics { g: r.g, serialized: r.stages.serialized, stages }
        }
    };
    record::pipeline(order, &record::Pipeline { of, shape: shape.to_vec() });
}

/// What a build for `shape` reads its buffers as.
fn built_for(shape: &[Known]) -> String {
    match shape {
        [] => "any buffer, read as it runs".to_string(),
        shape => format!(
            "{} V# words bound{}",
            shape.iter().map(|k| k.buffer_word3.len()).sum::<usize>(),
            if shape.iter().any(|k| k.images_apart) { ", its images apart" } else { "" }
        ),
    }
}

/// The program `s` runs as `gpu.time_calls` names it, with its `dxil` bytes and VGPRs.
fn compiled_program(s: &StageRecipe, dxil: usize) -> String {
    let p = super::call_times::Program::of(&s.native.code);
    format!("{:016x}/{} ({} KiB of DXIL, {} VGPRs)", p.id, p.dwords, dxil.div_ceil(1024), s.native.vgprs)
}

/// Counts a pipeline built as nothing because its programs trace rays with `gpu.raytracing` off, and says once that
/// such pipelines are skipped.
fn rays_off() {
    STATS.rays_off.fetch_add(1, Ordering::Relaxed);
    static SAID: std::sync::Once = std::sync::Once::new();
    SAID.call_once(|| {
        eprintln!("xsemu-core: d3d12_xs: gpu.raytracing is off: pipelines whose programs trace rays are skipped, and each draw and dispatch with one")
    });
}

/// `pending`'s value: now under [`compile::skips`] or `Err` with [`compile::COMPILING`], counted, while it is made;
/// else once it is made.
fn ready<T: Send + Sync + 'static>(pending: &Pending<T>) -> Result<&T, Refusal> {
    if !compile::skips() {
        return Ok(pending.get());
    }
    pending.try_get().ok_or_else(|| {
        STATS.skipped.fetch_add(1, Ordering::Relaxed);
        super::activity::add(super::activity::Count::SkippedCompiling, 1);
        (compile::COMPILING, "its pipeline is still compiling".to_string())
    })
}

/// Gives the host pipeline the name the title gave its pipeline, as it is when the host pipeline is made.
fn named_when_built(built: &Pending<Result<Built, Refusal>>, name: &Arc<Mutex<Option<Vec<u16>>>>) {
    let name = name.clone();
    built.then(move |b| {
        let Ok(b) = b else { return };
        b.host.then(move |host| {
            let name = name.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let (Ok(host), Some(name)) = (host, name) {
                name_host(host, &name);
            }
        });
    });
}

impl Class for PipelineState {
    const IFACE: Iface = Iface::PipelineState;

    fn methods() -> Vec<(&'static str, usize)> {
        vec![("GetCachedBlob", get_cached_blob as *const () as usize)]
    }

    fn parent(&self) -> Option<Unknown> {
        Some(self.device.clone().into())
    }

    fn named(&self, name: &[u16]) {
        *self.name.lock().unwrap_or_else(|e| e.into_inner()) = Some(name.to_vec());
        if let Some(built) = self.built.get() {
            named_when_built(built, &self.name);
        }
    }
}

/// The binding contract's compute root signature, made the first time a device needs it.
pub fn host_root(device: &Device) -> Result<ID3D12RootSignature, Hresult> {
    device
        .compute_root
        .get_or_init(|| {
            let _scope = owner_scope(Owner::GpuObjects);
            make_root(&device.gpu.device, &[(USER_DATA, D3D12_SHADER_VISIBILITY_ALL), (BINDINGS, D3D12_SHADER_VISIBILITY_ALL)])
                .map_err(|e| e.code().0)
        })
        .clone()
}

/// Its graphics root signature, likewise: a `b0` per stage in `Stage::ALL`'s order, each seen by its stage alone, then
/// `b1`.
pub fn graphics_root(device: &Device) -> Result<ID3D12RootSignature, Hresult> {
    device
        .graphics_root
        .get_or_init(|| {
            let _scope = owner_scope(Owner::GpuObjects);
            let mut params: Vec<_> = Stage::ALL.iter().map(|&s| (USER_DATA, visibility(s))).collect();
            params.push((BINDINGS, D3D12_SHADER_VISIBILITY_ALL));
            make_root(&device.gpu.device, &params).map_err(|e| e.code().0)
        })
        .clone()
}

/// A root signature of root CBVs, each a register of the contract's space seen by its stages, with both descriptor
/// heaps directly indexed.
pub(super) fn make_root(device: &ID3D12Device, cbvs: &[(u32, D3D12_SHADER_VISIBILITY)]) -> windows::core::Result<ID3D12RootSignature> {
    let params: Vec<D3D12_ROOT_PARAMETER1> = cbvs
        .iter()
        .map(|&(register, visibility)| D3D12_ROOT_PARAMETER1 {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_CBV,
            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                    ShaderRegister: register,
                    RegisterSpace: SPACE,
                    Flags: D3D12_ROOT_DESCRIPTOR_FLAG_DATA_STATIC,
                },
            },
            ShaderVisibility: visibility,
        })
        .collect();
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

/// `D3D12_COMPUTE_PIPELINE_STATE_DESC`, the PC's layout, which the console shares.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ComputeDesc {
    pub root_signature: *mut c_void,
    pub cs: *const c_void,
    pub cs_bytes: usize,
    pub node_mask: u32,
    pub cached: *const c_void,
    pub cached_bytes: usize,
    pub flags: u32,
}

const _: () = assert!(size_of::<ComputeDesc>() == 56);

/// `D3D12_PIPELINE_STATE_STREAM_DESC`: the stream's size and its first subobject.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct StreamDesc {
    pub bytes: usize,
    pub stream: *const c_void,
}

/// Why a pipeline wasn't made: the result its creation returns and the reason it logs.
type Refusal = (Hresult, String);

fn refused(r: compute::Refused) -> Refusal {
    (r.hr, r.why)
}

/// The title's root signature, `None` for null.
///
/// # Safety
/// `root` is null or a live COM object.
unsafe fn title_root(root: *mut c_void) -> Result<Option<ComPtr<RootSignature>>, Refusal> {
    if root.is_null() {
        return Ok(None);
    }
    // SAFETY: the caller's contract.
    match unsafe { ComPtr::<RootSignature>::from_title(root) } {
        Some(r) => Ok(Some(r)),
        None => Err((E_INVALIDARG, "the root signature isn't one the Core made".into())),
    }
}

fn device_of(p: *mut Com<Device>) -> Result<ComPtr<Device>, Refusal> {
    // SAFETY: the table only reaches device methods through our devices.
    unsafe { ComPtr::<Device>::from_title(p.cast()) }.ok_or((E_INVALIDARG, String::new()))
}

/// `program` bound: its code placed where it reads it. One that loads images through their write views is refused on
/// a host that can't load every format a console image is viewed in that it takes typed UAVs of, since the format is
/// only known as it runs.
fn bound(device: &Device, program: Program) -> Result<Bound, Refusal> {
    let console_formats = (1..xsemu_shader::binding::UavFormats::FORMATS).filter(|&f| crate::formats::dxgi::format(f).is_some());
    if program.uav_loads && !device.bindless.uav_formats.loads_all(console_formats) {
        return Err((
            E_NOTIMPL,
            "the program loads images through typed UAVs, and the host can't load every format it takes them of".into(),
        ));
    }
    let code = device
        .code
        .place(&device.gpu.device, &device.bindless, &program.code)
        .map_err(|e| (e.code().0, "no memory the GPU reads for the program's code".to_string()))?;
    Ok(Bound { layout: program.layout, code, heap_slots: program.heap_slots, constant_tables: program.constant_tables })
}

/// Logs a creation's outcome at `site` and returns its result.
fn outcome(made: Result<Hresult, Refusal>, site: &'static str, inputs: impl FnOnce(&str) -> String) -> Hresult {
    match made {
        Ok(hr) => failed(hr, site, || inputs("")),
        Err((hr, why)) => failed_each(hr, site, &why, || inputs(&why)),
    }
}

/// Makes a compute pipeline from the title's root signature (or null) and container, handing it out as `iid`.
///
/// # Safety
/// `root` is null or a live COM object; `cs` points to `cs_bytes` readable bytes; `iid` and `out` are as for
/// [`hand_out`].
unsafe fn create(
    p: *mut Com<Device>,
    root: *mut c_void,
    cs: *const c_void,
    cs_bytes: usize,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> Result<Hresult, Refusal> {
    let _scope = owner_scope(Owner::GpuObjects);
    let call = pipeline_stats::Call::start();
    if cs.is_null() || cs_bytes == 0 {
        return Err((E_INVALIDARG, "no compute shader".into()));
    }
    // SAFETY: the caller's contract.
    let container = unsafe { std::slice::from_raw_parts(cs.cast::<u8>(), cs_bytes) };
    capture::capture(container);
    // SAFETY: the caller's contract.
    let root_signature = unsafe { title_root(root) }?;
    let device = device_of(p)?;
    let named = format!("the compute shader (container {})", container_id(container));
    let refusal = |r: compute::Refused| (r.hr, format!("{named}: {}", r.why));
    let shader = pipeline_stats::parse(container, || compute::parse(container)).map_err(refusal)?;
    let native = compute::program_of(&shader, &[HwStage::Cs], "compute").map_err(refusal)?;
    let StageIo::Cs(io) = &native.io else { return Err((E_INVALIDARG, format!("{named}: the compute program has no dispatch settings"))) };
    let threads = io.threads;
    let program = StageRecipe::new(fitted(native, &root_signature), None, Vec::new(), named);
    if pipeline_stats::time(&STATS.origins, || super::entry::from_bvh_builder(cs as u64)) {
        let _ = program.rays.set(true);
    }
    let program = Arc::new(program);
    // SAFETY: the caller's contract.
    unsafe { make(device, root_signature, Recipe::Compute { program, threads }, Expanded::None, iid, out, call) }
}

/// `native`, shared, with its root layout fitted to the root signature it runs with ([`super::rootsig::Fit`]).
fn fitted(native: &NativeProgram, root_signature: &Option<ComPtr<RootSignature>>) -> Arc<NativeProgram> {
    pipeline_stats::time(&STATS.shares, || {
        let Some(r) = root_signature else { return compute::shared_native(native) };
        let layout = r.inner.fit.apply(&native.layout, native.stage);
        if layout == native.layout {
            return compute::shared_native(native);
        }
        compute::shared_native(&NativeProgram { layout, ..native.clone() })
    })
}

/// Hands out a pipeline built from `recipe` as `iid`: built now, or when first bound under `gpu.lazy_pipelines`.
///
/// # Safety
/// `iid` and `out` are as for [`hand_out`].
unsafe fn make(
    device: ComPtr<Device>,
    root_signature: Option<ComPtr<RootSignature>>,
    recipe: Recipe,
    expanded: Expanded,
    iid: *const Guid,
    out: *mut *mut c_void,
    mut call: pipeline_stats::Call,
) -> Result<Hresult, Refusal> {
    if expanded == Expanded::Rectangles && reads_halves(&recipe) {
        return Err((E_NOTIMPL, RECT_HALVES.to_string()));
    }
    let built = OnceLock::new();
    if !compile::is_lazy() {
        let made = build(&device, &recipe, compile::is_async(), &[]);
        match &made {
            Err((compile::RAYS_OFF, _)) => rays_off(),
            Err(refusal) => return Err(refusal.clone()),
            Ok(_) => {}
        }
        let _ = built.set(Pending::ready(made));
    }
    let pipeline = PipelineState {
        packet: [0; 8],
        built,
        variants: Default::default(),
        specialize: compile::is_lazy() && compile::specializes(),
        recipe: (compile::is_lazy() || matches!(recipe, Recipe::Graphics(_)) || record::enabled()).then_some(recipe),
        expanded,
        root_signature,
        name: Arc::default(),
        bound_once: AtomicBool::new(false),
        volatile_changed: AtomicBool::new(false),
        named: OnceLock::new(),
        device,
    };
    // SAFETY: the caller's contract.
    let hr = unsafe { hand_out(pipeline, iid, out) };
    if hr >= 0 {
        call.made();
    }
    Ok(hr)
}

/// Why rectangles are refused with a pixel program that reads a 16-bit input: the rectangle geometry shader extrapolates
/// each output's fourth corner as one 32-bit value, which two packed halves are not.
const RECT_HALVES: &str =
    "rectangles with a 16-bit pixel input, whose fourth corner the rectangle geometry shader extrapolates as a 32-bit value";

/// Whether `recipe`'s pixel program reads a 16-bit input.
fn reads_halves(recipe: &Recipe) -> bool {
    let Recipe::Graphics(r) = recipe else { return false };
    r.stages.programs.iter().any(|(_, s)| matches!(&s.native.io, StageIo::Ps { inputs, .. } if inputs.iter().any(|i| i.fp16)))
}

/// `s` translated and signed for `device`, its time added to the translations.
fn translated(device: &Device, s: &StageRecipe, known: &Known) -> Result<Program, Refusal> {
    pipeline_stats::time(&STATS.translations, || {
        let place = &mut |w: &[u32; 4]| device.bindless.static_sampler(w);
        compute::finish(&s.native, xsemu_shader::cache::translate(&s.native, s.params.as_deref(), &s.attributes, place, known))
    })
    .map_err(|r| (r.hr, format!("{}: {}", s.named, r.why)))
}

/// `recipe` built on `device` for the V# words `shape` holds: each program translated and its code placed, and the host
/// pipeline compiled, on the compile pool when `on_pool`.
fn build(device: &ComPtr<Device>, recipe: &Recipe, on_pool: bool, shape: &[Known]) -> Result<Built, Refusal> {
    if !device.inner.raytracing && recipe.programs().iter().any(|s| s.traces_rays()) {
        return Err((compile::RAYS_OFF, "its programs trace rays, and gpu.raytracing is off".into()));
    }
    match recipe {
        Recipe::Compute { program: program_recipe, threads } => {
            let mut program = translated(&device.inner, program_recipe, shape.first().unwrap_or(&Known::default()))?;
            let root = host_root(&device.inner).map_err(|hr| (hr, "the host refused the binding contract's root signature".to_string()))?;
            let dxil = std::mem::take(&mut program.dxil);
            let refused = format!(
                "the host refused the translated program ({} KiB of DXIL from {} dwords of console code, {} VGPRs, {} bytes of LDS)",
                dxil.len().div_ceil(1024),
                program.code.len(),
                program_recipe.native.vgprs,
                program_recipe.native.lds_bytes
            );
            let site = "ID3D12Device::CreateComputePipelineState (its compile)";
            let programs = format!("compute {}, built for {}", compiled_program(program_recipe, dxil.len()), built_for(shape));
            let host = compiled(device, on_pool, site, "the compute program".into(), programs, dxil.len(), move |d| {
                compute_pipeline(d, &root, &dxil).map_err(|e| (e.code().0, refused))
            })?;
            Ok(Built { programs: Programs::Compute { program: bound(&device.inner, program)?, threads: *threads }, host })
        }
        Recipe::Graphics(r) => {
            let (stages, dxil) = r.stages.built(&device.inner, shape)?;
            let programs = r
                .stages
                .programs
                .iter()
                .map(|(stage, s)| {
                    let bytes = dxil.iter().find(|(d, _)| d == stage).map_or(0, |(_, code)| code.len());
                    format!("{} {}", stage.name(), compiled_program(s, bytes))
                })
                .collect::<Vec<_>>()
                .join(" and ");
            let programs = format!("{programs}, built for {}", built_for(shape));
            let host = compile_graphics(device, on_pool, drawn_topology(r.g, &r.stages), dxil, programs)?;
            Ok(Built { programs: Programs::Graphics(stages), host })
        }
    }
}

/// The host pipeline for `g`, its stages' DXIL in `shaders`, against the graphics root signature.
#[cfg(test)]
pub(super) fn host_graphics(device: &Device, g: &Graphics, shaders: &[(Stage, &[u8])]) -> Result<ID3D12PipelineState, Refusal> {
    let root = graphics_root(device).map_err(|hr| (hr, "the host refused the binding contract's graphics root signature".to_string()))?;
    stream_pipeline(&device.gpu.device, &root, g, shaders)
}

/// The host pipeline for `g` on `device`, its stages' DXIL in `shaders`, against `root`; for rectangles and quads,
/// with the geometry shader that draws each as two triangles.
fn stream_pipeline(
    device: &ID3D12Device,
    root: &ID3D12RootSignature,
    g: &Graphics,
    shaders: &[(Stage, &[u8])],
) -> Result<ID3D12PipelineState, Refusal> {
    let (geometry, key) = graphics_key(g, shaders)?;
    let at: Vec<_> = shaders.iter().map(|&(s, dxil)| (s, dxil.as_ptr() as u64, dxil.len() as u64)).collect();
    let gs = geometry.as_ref().map(|gs| (gs.as_ptr() as u64, gs.len() as u64));
    let words = graphics::host_stream(g, root.as_raw() as u64, &at, gs);
    let host: ID3D12Device2 = device.cast().map_err(|e| (e.code().0, "the host has no pipeline-state streams".to_string()))?;
    with_kept(&key, |kept| {
        let mut words = words.clone();
        if let Some(blob) = kept {
            words.extend([CACHED_PSO, blob.as_ptr() as u64, blob.len() as u64]);
        }
        let desc =
            D3D12_PIPELINE_STATE_STREAM_DESC { SizeInBytes: words.len() * 8, pPipelineStateSubobjectStream: words.as_mut_ptr().cast() };
        // SAFETY: a valid stream whose pointers (root signature, DXIL, the kept form) outlive the call.
        unsafe { host.CreatePipelineState(&desc) }
    })
    .map_err(|e| (e.code().0, "the host refused the pipeline".to_string()))
}

/// The geometry shader `g` draws its rectangles or quads through, if it has them, and the pipeline cache's key of `g`
/// running `shaders` with it: its stream with the pointers left out, every stage's DXIL and the geometry shader's.
fn graphics_key(g: &Graphics, shaders: &[(Stage, &[u8])]) -> Result<(Option<Vec<u8>>, [u8; 16]), Refusal> {
    let vertex = || {
        let vertex = shaders.iter().find(|(s, _)| *s == Stage::Vertex).map(|&(_, dxil)| dxil);
        vertex.ok_or((E_INVALIDARG, "rectangles or quads without a vertex program".to_string()))
    };
    let geometry = match g.expanded() {
        Expanded::None => None,
        Expanded::Rectangles => {
            Some(translate::rect_gs(vertex()?).map_err(|why| (E_NOTIMPL, format!("the rectangle geometry shader: {why}")))?)
        }
        Expanded::Quads => Some(translate::quad_gs(vertex()?).map_err(|why| (E_NOTIMPL, format!("the quad geometry shader: {why}")))?),
    };
    let unplaced: Vec<_> = shaders.iter().map(|&(s, dxil)| (s, 0, dxil.len() as u64)).collect();
    let described = graphics::host_stream(g, 0, &unplaced, geometry.as_ref().map(|gs| (0, gs.len() as u64)));
    let described: Vec<u8> = described.iter().flat_map(|w| w.to_le_bytes()).collect();
    let mut parts: Vec<&[u8]> = vec![b"graphics", &described];
    parts.extend(shaders.iter().map(|&(_, dxil)| dxil));
    parts.extend(geometry.as_deref());
    let key = pipeline_cache::key(&parts);
    Ok((geometry, key))
}

/// The pipeline cache's key of the compute pipeline running `dxil`.
fn compute_key(dxil: &[u8]) -> [u8; 16] {
    pipeline_cache::key(&[b"compute", dxil])
}

/// The host compute pipeline of `dxil` against `root`, given its kept compiled form where the pipeline cache has one.
fn compute_pipeline(device: &ID3D12Device, root: &ID3D12RootSignature, dxil: &[u8]) -> windows::core::Result<ID3D12PipelineState> {
    let key = compute_key(dxil);
    with_kept(&key, |kept| {
        let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
            // SAFETY: a bitwise copy of the interface pointer without AddRef, used while `root` is alive and never dropped.
            pRootSignature: unsafe { std::mem::transmute_copy(root) },
            CS: D3D12_SHADER_BYTECODE { pShaderBytecode: dxil.as_ptr().cast(), BytecodeLength: dxil.len() },
            CachedPSO: cached(kept),
            ..Default::default()
        };
        // SAFETY: a valid description whose pointers (the root signature, the DXIL, the kept form) outlive the call.
        unsafe { device.CreateComputePipelineState(&desc) }
    })
}

/// The pipeline-state stream's subobject type for a pipeline's compiled form (`D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_CACHED_PSO`).
const CACHED_PSO: u64 = D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_CACHED_PSO.0 as u64;

/// A description's compiled form: the kept one, or none.
fn cached(kept: Option<&[u8]>) -> D3D12_CACHED_PIPELINE_STATE {
    kept.map_or_else(Default::default, |blob| D3D12_CACHED_PIPELINE_STATE {
        pCachedBlob: blob.as_ptr().cast(),
        CachedBlobSizeInBytes: blob.len(),
    })
}

/// The host pipeline `create` makes, given the compiled form the pipeline cache kept under `key` where it has one; one
/// the driver turns down is compiled again. A pipeline compiled here is kept under `key`.
fn with_kept(
    key: &[u8; 16],
    create: impl Fn(Option<&[u8]>) -> windows::core::Result<ID3D12PipelineState>,
) -> windows::core::Result<ID3D12PipelineState> {
    use std::sync::atomic::Ordering::Relaxed;
    if let Some(blob) = pipeline_cache::load(key) {
        match create(Some(&blob)) {
            Ok(made) => {
                pipeline_cache::STATS.taken.fetch_add(1, Relaxed);
                return Ok(made);
            }
            Err(e) => {
                pipeline_cache::STATS.turned_down.fetch_add(1, Relaxed);
                pipeline_cache::STATS.turned_down_with.store(e.code().0 as u32, Relaxed);
            }
        }
    }
    let made = create(None)?;
    if pipeline_cache::enabled() {
        // SAFETY: a plain query on a live pipeline.
        if let Ok(blob) = unsafe { made.GetCachedBlob() } {
            // SAFETY: the blob's bytes, read while it is held.
            let bytes = unsafe { std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize()) };
            pipeline_cache::store(key, bytes);
        }
    }
    Ok(made)
}

/// Makes a graphics pipeline from what the title asked for (or the reason it can't), handing it out as `iid`. Each
/// stage's container is translated; a refusal names the stage.
///
/// # Safety
/// `g`'s root signature is null or a live COM object and its bytecode readable; `iid` and `out` are as for
/// [`hand_out`].
unsafe fn create_graphics_from(
    p: *mut Com<Device>,
    g: Result<Graphics, compute::Refused>,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> Result<Hresult, Refusal> {
    let _scope = owner_scope(Owner::GpuObjects);
    let call = pipeline_stats::Call::start();
    let g = g.map_err(refused)?;
    for code in [g.vs, g.ps, g.ds, g.hs, g.gs, g.amplification, g.mesh] {
        if code.at != 0 && code.bytes != 0 {
            // SAFETY: the caller's contract.
            capture::capture(unsafe { std::slice::from_raw_parts(code.at as *const u8, code.bytes as usize) });
        }
    }
    // SAFETY: the caller's contract.
    let root_signature = unsafe { title_root(g.root_signature as *mut c_void) }?;
    if let Some(what) = g.unbuilt() {
        return Err((E_NOTIMPL, format!("the pipeline uses {what}, which the Core doesn't build yet")));
    }
    let device = device_of(p)?;
    let mut containers = Vec::new();
    for (stage, code) in g.stages() {
        if code.bytes == 0 {
            return Err((E_INVALIDARG, format!("the {} shader has no bytecode", stage.name())));
        }
        // SAFETY: the caller's contract.
        containers.push((stage, unsafe { std::slice::from_raw_parts(code.at as *const u8, code.bytes as usize) }));
    }
    let ids: Vec<(Stage, String)> = containers.iter().map(|&(stage, c)| (stage, container_id(c))).collect();
    let named = |stage: Stage| {
        let id = ids.iter().find(|(s, _)| *s == stage).map_or("", |(_, id)| id.as_str());
        move |r: compute::Refused| (r.hr, format!("the {} shader (container {id}): {}", stage.name(), r.why))
    };
    let shaders = containers
        .iter()
        .map(|&(stage, container)| Ok((stage, pipeline_stats::parse(container, || compute::parse(container)).map_err(named(stage))?)))
        .collect::<Result<Vec<_>, Refusal>>()?;
    let natives = shaders
        .iter()
        .map(|(stage, shader)| Ok((*stage, shader, compute::program_of(shader, stage.hardware(), stage.name()).map_err(named(*stage))?)))
        .collect::<Result<Vec<_>, Refusal>>()?;
    let params = linked_parameters(&natives)?;
    // SAFETY: the caller's contract.
    let attributes = unsafe { fetched_attributes(&g, &natives) }?;
    let stages: Vec<(Stage, StageRecipe)> = natives
        .iter()
        .map(|&(stage, _, native)| {
            let (params, attributes) = match stage {
                Stage::Vertex => (Some(params.clone()), attributes.clone()),
                Stage::Mesh => (Some(params.clone()), Vec::new()),
                _ => (None, Vec::new()),
            };
            let id = ids.iter().find(|(s, _)| *s == stage).map_or("", |(_, id)| id.as_str());
            let named = format!("the {} shader (container {id})", stage.name());
            (stage, StageRecipe::new(fitted(native, &root_signature), params, attributes, named))
        })
        .collect();
    let recipe = Recipe::Graphics(Arc::new(GraphicsRecipe { g: kept(g), stages: Stages::new(stages, false) }));
    // SAFETY: the caller's contract.
    unsafe { make(device, root_signature, recipe, g.expanded(), iid, out, call) }
}

/// `g` with the topology type its mesh program draws, if it has one ([`graphics::mesh_topology_type`]).
fn drawn_topology(g: Graphics, stages: &Stages) -> Graphics {
    drawn_by(g, stages.programs.iter().map(|(_, s)| &*s.native))
}

/// `g` with the topology type the mesh program among `programs` draws, if there is one.
fn drawn_by<'a>(mut g: Graphics, programs: impl IntoIterator<Item = &'a NativeProgram>) -> Graphics {
    for p in programs {
        if let StageIo::Ms(io) = &p.io {
            g.topology = graphics::mesh_topology_type(io.topology);
        }
    }
    g
}

/// The host pipeline for `g` running `dxil`, compiled as [`compiled`] does.
fn compile_graphics(
    device: &ComPtr<Device>,
    on_pool: bool,
    g: Graphics,
    dxil: Vec<(Stage, Arc<Vec<u8>>)>,
    programs: String,
) -> Result<Pending<Result<ID3D12PipelineState, Refusal>>, Refusal> {
    let root =
        graphics_root(&device.inner).map_err(|hr| (hr, "the host refused the binding contract's graphics root signature".to_string()))?;
    let stages = dxil.iter().map(|(s, _)| s.name()).collect::<Vec<_>>().join(" and ");
    let site = "ID3D12Device::CreatePipelineState (a graphics pipeline's compile)";
    let bytes = dxil.iter().map(|(_, code)| code.len()).sum();
    compiled(device, on_pool, site, format!("{stages} programs"), programs, bytes, move |d| {
        let shaders: Vec<(Stage, &[u8])> = dxil.iter().map(|(s, code)| (*s, &code[..])).collect();
        stream_pipeline(d, &root, &g, &shaders)
    })
}

/// The most change records one `CreateDerivedGraphicsPipelineStateX` is read with: one of each kind twice over.
const MAX_CHANGE_RECORDS: u32 = 16;

/// `CreateDerivedGraphicsPipelineStateX(base, count, changes, iid, out)`: a pipeline running `base`'s programs with
/// some of its state replaced. `changes` is an array of `count` records, each a `u32` kind and the state it replaces
/// in [`graphics::CHANGE_STRIDE`] bytes ([`graphics::derive`]). No record copies `base`; more than
/// [`MAX_CHANGE_RECORDS`] are refused by name.
pub unsafe extern "system" fn create_derived_graphics_x(
    p: *mut Com<Device>,
    base: *mut c_void,
    count: u32,
    changes: *const u32,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> Hresult {
    // SAFETY: the title's base pipeline, changes and out pointer.
    let made = unsafe { derive_graphics(p, base, count, changes, iid, out) };
    if made.is_err() && !out.is_null() {
        // SAFETY: the title's out pointer.
        unsafe { *out = std::ptr::null_mut() };
    }
    outcome(made, "ID3D12Device::CreateDerivedGraphicsPipelineStateX", |why| {
        // SAFETY: the title's changes, read only to describe a failure.
        let kind = (!changes.is_null()).then(|| unsafe { changes.read_unaligned() });
        format!(
            "p = {p:?}, base = {base:?}, count = {count}, changes = {changes:?} (kind {kind:?}), iid = {:?}, out = {out:?}: {why}",
            iid_of(iid)
        )
    })
}

/// `CreateDerivedComputePipelineStateX`, refused by name with its arguments: its change records' layout is unseen, so
/// nothing is read or written through its pointers.
pub extern "system" fn create_derived_compute_x(
    p: *mut Com<Device>,
    base: *mut c_void,
    count: u32,
    changes: *const u32,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> Hresult {
    let why = "a derived compute pipeline, whose change records the Core hasn't seen".to_string();
    outcome(Err((E_NOTIMPL, why)), "ID3D12Device::CreateDerivedComputePipelineStateX", |why| {
        format!("p = {p:?}, base = {base:?}, count = {count}, changes = {changes:?}, iid = {iid:?}, out = {out:?}: {why}")
    })
}

/// # Safety
/// `base` is null or a live COM object, `changes` null or `count` records as the title lays them out; `iid` and
/// `out` are as for [`hand_out`].
unsafe fn derive_graphics(
    p: *mut Com<Device>,
    base: *mut c_void,
    count: u32,
    changes: *const u32,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> Result<Hresult, Refusal> {
    let _scope = owner_scope(Owner::GpuObjects);
    let call = pipeline_stats::Call::start();
    // SAFETY: the caller's contract.
    let base = unsafe { super::com::downcast::<PipelineState>(base) }.ok_or((E_INVALIDARG, "no base pipeline".to_string()))?;
    let Some(Recipe::Graphics(source)) = &base.inner.recipe else {
        return Err((E_INVALIDARG, "a base pipeline that isn't graphics".to_string()));
    };
    if count > MAX_CHANGE_RECORDS {
        return Err((E_NOTIMPL, format!("{count} change records")));
    }
    let mut g = source.g;
    if count > 0 {
        if changes.is_null() {
            return Err((E_INVALIDARG, "no change record".to_string()));
        }
        // SAFETY: the caller's contract: `count` records, each `CHANGE_STRIDE` bytes.
        let records = unsafe { std::slice::from_raw_parts(changes.cast::<u8>(), count as usize * graphics::CHANGE_STRIDE) };
        g = graphics::derive(g, records).map_err(refused)?;
    }
    let device = device_of(p)?;
    let recipe = Recipe::Graphics(Arc::new(GraphicsRecipe { g, stages: source.stages.clone() }));
    let root_signature = base.inner.root_signature.clone();
    // SAFETY: the caller's contract.
    unsafe { make(device, root_signature, recipe, base.inner.expanded, iid, out, call) }
}

/// The host pipeline `compile` makes on `device`'s host device, its time added to the driver compiles and logged with
/// its `programs` when slow ([`pipeline_stats::set_slow_compiles`]): on the `gpu.compile` pool when `on_pool`, where a refusal can no
/// longer reach the title and is logged at `site` with `what` it compiles and counted, else now, a refusal returned.
/// It starts once [`compile::admit`] lets its `dxil` bytes.
fn compiled(
    device: &ComPtr<Device>,
    on_pool: bool,
    site: &'static str,
    what: String,
    programs: String,
    dxil: usize,
    compile: impl FnOnce(&ID3D12Device) -> Result<ID3D12PipelineState, Refusal> + Send + 'static,
) -> Result<Pending<Result<ID3D12PipelineState, Refusal>>, Refusal> {
    let host = device.inner.gpu.device.clone();
    let timed = move |host: &ID3D12Device| pipeline_stats::compile(&programs, || compile(host));
    if !on_pool {
        let _admitted = compile::admit(dxil);
        return timed(&host).map(|h| Pending::ready(Ok(h)));
    }
    Ok(Pending::make(Need::Ahead, move || {
        let _scope = owner_scope(Owner::GpuObjects);
        let _admitted = compile::admit(dxil);
        let made = timed(&host);
        if let Err((hr, why)) = &made {
            STATS.late_refused.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            failed_each(*hr, site, why, || format!("{what}: {why}; each draw and dispatch that binds the pipeline is dropped"));
        }
        made
    }))
}

/// Which pixel input row each of the vertex or mesh program's parameters feeds (`translate::link`): none without a
/// pixel program.
fn linked_parameters(natives: &[(Stage, &Shader<'_>, &NativeProgram)]) -> Result<Vec<(u8, u8)>, Refusal> {
    let of = |want: Stage| natives.iter().find(|(s, ..)| *s == want);
    let (Some((stage, vs, vs_native)), Some((_, ps, ps_native))) = (of(Stage::Vertex).or_else(|| of(Stage::Mesh)), of(Stage::Pixel)) else {
        return Ok(Vec::new());
    };
    let outputs = match &vs_native.io {
        StageIo::Vs { outputs, .. } => outputs,
        StageIo::Ms(io) => &io.outputs,
        _ => return Ok(Vec::new()),
    };
    let StageIo::Ps { inputs, .. } = &ps_native.io else { return Ok(Vec::new()) };
    translate::link(&vs.outputs, outputs, &ps.inputs, inputs)
        .map_err(|why| (E_NOTIMPL, format!("the {} and pixel shaders don't link: {why}", stage.name())))
}

/// What the vertex program's fetch loads for each of its inputs, from `g`'s input layout; none for a vertex program
/// without inputs.
///
/// # Safety
/// `g.input_layout` names readable `D3D12_INPUT_ELEMENT_DESC`s whose semantic names are readable C strings.
unsafe fn fetched_attributes(g: &Graphics, natives: &[(Stage, &Shader<'_>, &NativeProgram)]) -> Result<Vec<translate::Attribute>, Refusal> {
    let Some((_, shader, native)) = natives.iter().find(|(s, ..)| *s == Stage::Vertex) else { return Ok(Vec::new()) };
    let StageIo::Vs { inputs, .. } = &native.io else { return Ok(Vec::new()) };
    if inputs.is_empty() {
        return Ok(Vec::new());
    }
    let (at, count) = g.input_layout;
    if at == 0 && count != 0 {
        return Err((E_INVALIDARG, "the input layout has elements at a null address".to_string()));
    }
    let layout = (0..count as usize)
        .map(|k| {
            // SAFETY: the caller's contract.
            let e = unsafe { (at as *const D3D12_INPUT_ELEMENT_DESC).add(k).read_unaligned() };
            let name = match e.SemanticName.is_null() {
                true => String::new(),
                // SAFETY: as above.
                false => unsafe { std::ffi::CStr::from_ptr(e.SemanticName.0.cast()) }.to_string_lossy().into_owned(),
            };
            translate::LayoutElement {
                name,
                index: e.SemanticIndex,
                format: e.Format.0 as u32,
                slot: e.InputSlot,
                offset: e.AlignedByteOffset,
                per_instance: e.InputSlotClass == D3D12_INPUT_CLASSIFICATION_PER_INSTANCE_DATA,
                step_rate: e.InstanceDataStepRate,
            }
        })
        .collect::<Vec<_>>();
    translate::attributes(&shader.inputs, inputs, &layout).map_err(|why| (E_NOTIMPL, format!("the vertex shader's input layout: {why}")))
}

/// A container's own hash (the 16 bytes after `DXBC`), naming its program in a failure's description.
fn container_id(container: &[u8]) -> String {
    container.get(4..20).map_or_else(|| "without a hash".to_owned(), |h| h.iter().map(|b| format!("{b:02x}")).collect())
}

/// The title's IID, for a failure's description.
pub(super) fn iid_of(iid: *const Guid) -> Option<Guid> {
    // SAFETY: the title's IID, or null; read only to describe a failure.
    (!iid.is_null()).then(|| unsafe { iid.read_unaligned() })
}

/// The title's description, for a failure's description.
fn read<T: Copy>(desc: *const T) -> Option<T> {
    // SAFETY: as above.
    (!desc.is_null()).then(|| unsafe { desc.read_unaligned() })
}

/// `CreateComputePipelineState(desc, iid, out)`.
pub unsafe extern "system" fn create_compute(
    p: *mut Com<Device>,
    desc: *const ComputeDesc,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> Hresult {
    let made = match read(desc) {
        // SAFETY: the title's description and out pointer.
        Some(d) => unsafe { create(p, d.root_signature, d.cs, d.cs_bytes, iid, out) },
        None => Err((E_INVALIDARG, String::new())),
    };
    outcome(made, "ID3D12Device::CreateComputePipelineState", |why| {
        format!("p = {:?}, desc = {:?}, iid = {:?}, out = {:?}: {why}", p, read(desc), iid_of(iid), out)
    })
}

/// `CreateComputePipelineStateX(desc, extension count, extensions, iid, out)`: as `CreateComputePipelineState`.
/// The extensions tune the console's compiler and scheduling, which the host's driver does its own way.
pub unsafe extern "system" fn create_compute_x(
    p: *mut Com<Device>,
    desc: *const ComputeDesc,
    extensions: u32,
    extension: *const c_void,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> Hresult {
    let made = match read(desc) {
        // SAFETY: the title's description and out pointer.
        Some(d) => unsafe { create(p, d.root_signature, d.cs, d.cs_bytes, iid, out) },
        None => Err((E_INVALIDARG, String::new())),
    };
    outcome(made, "ID3D12Device::CreateComputePipelineStateX", |why| {
        format!(
            "p = {:?}, desc = {:?}, extensions = {extensions}, extension = {:?}, iid = {:?}, out = {:?}: {why}",
            p,
            read(desc),
            extension,
            iid_of(iid),
            out
        )
    })
}

/// The title's graphics description, read.
fn graphics_desc(desc: *const c_void) -> Result<Graphics, compute::Refused> {
    if desc.is_null() {
        return Err(compute::Refused { hr: E_INVALIDARG, why: "no description".into() });
    }
    // SAFETY: the title's description, which has the PC's size.
    graphics::desc(unsafe { std::slice::from_raw_parts(desc.cast::<u8>(), graphics::DESC_BYTES) })
}

/// `CreateGraphicsPipelineState(desc, iid, out)`.
pub unsafe extern "system" fn create_graphics(
    p: *mut Com<Device>,
    desc: *const c_void,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> Hresult {
    // SAFETY: the title's description and out pointer.
    let made = unsafe { create_graphics_from(p, graphics_desc(desc), iid, out) };
    outcome(made, "ID3D12Device::CreateGraphicsPipelineState", |why| {
        format!("p = {:?}, desc = {:?}, iid = {:?}, out = {:?}: {why}", p, graphics_desc(desc).ok(), iid_of(iid), out)
    })
}

/// `CreateGraphicsPipelineStateX(desc, extension count, extensions, iid, out)`: as `CreateGraphicsPipelineState`, the
/// extensions (the console compiler's and scheduler's tuning) left to the host's driver.
pub unsafe extern "system" fn create_graphics_x(
    p: *mut Com<Device>,
    desc: *const c_void,
    extensions: u32,
    extension: *const c_void,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> Hresult {
    // SAFETY: the title's description and out pointer.
    let made = unsafe { create_graphics_from(p, graphics_desc(desc), iid, out) };
    outcome(made, "ID3D12Device::CreateGraphicsPipelineStateX", |why| {
        format!(
            "p = {:?}, desc = {:?}, extensions = {extensions}, extension = {:?}, iid = {:?}, out = {:?}: {why}",
            p,
            graphics_desc(desc).ok(),
            extension,
            iid_of(iid),
            out
        )
    })
}

/// `CreatePipelineState(stream desc, iid, out)`: a compute pipeline when the stream has a compute shader, else a
/// graphics one.
pub unsafe extern "system" fn create_from_stream(
    p: *mut Com<Device>,
    desc: *const StreamDesc,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> Hresult {
    let made = match read(desc) {
        Some(d) if !d.stream.is_null() => {
            // SAFETY: the title's stream of `bytes` bytes.
            let stream = unsafe { std::slice::from_raw_parts(d.stream.cast::<u8>(), d.bytes) };
            let compute = graphics::subobjects(stream).any(|s| matches!(s, Ok((compute::subobject::CS, _))));
            if compute {
                match compute::compute_stream(stream) {
                    // SAFETY: the stream's pointers, which the title vouches for as it would for a description.
                    Ok(ComputeStream { root_signature, cs, cs_bytes }) => unsafe {
                        create(p, root_signature as *mut c_void, cs as *const c_void, cs_bytes as usize, iid, out)
                    },
                    Err(r) => Err(refused(r)),
                }
            } else {
                // SAFETY: as above.
                unsafe { create_graphics_from(p, graphics::stream(stream), iid, out) }
            }
        }
        _ => Err((E_INVALIDARG, String::new())),
    };
    outcome(made, "ID3D12Device::CreatePipelineState", |why| {
        format!("p = {:?}, desc = {:?}, iid = {:?}, out = {:?}: {why}", p, read(desc), iid_of(iid), out)
    })
}

/// `DeserializeGraphicsPipelineStateX(desc, iid, out)`: a graphics pipeline from the console driver's serialized form
/// (`serialized.rs`).
pub unsafe extern "system" fn deserialize_graphics_x(
    p: *mut Com<Device>,
    desc: *const c_void,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> Hresult {
    let desc = desc.cast::<serialized::GraphicsDesc>();
    // SAFETY: the title's description and out pointer.
    let made = unsafe { deserialize_graphics(p, desc, iid, out) };
    if made.is_err() && !out.is_null() {
        // SAFETY: the title's out pointer.
        unsafe { *out = std::ptr::null_mut() };
    }
    outcome(made, "ID3D12Device::DeserializeGraphicsPipelineStateX", |why| {
        format!("p = {:?}, desc = {:x?}, iid = {:?}, out = {:?}: {why}", p, read(desc), iid_of(iid), out)
    })
}

/// Largest block of a serialized pipeline the Core reads.
const SERIALIZED_BLOCK: u64 = 1 << 20;

/// A block of a serialized pipeline's description, named `what` for a refusal.
///
/// # Safety
/// A block the title names reads `bytes` bytes at `at`.
unsafe fn serialized_block<'a>(b: serialized::Block, what: &str) -> Result<&'a [u8], Refusal> {
    if b.at == 0 || b.bytes == 0 || b.bytes > SERIALIZED_BLOCK {
        return Err((E_INVALIDARG, format!("the serialized pipeline's {what} are {:#x} bytes at {:#x}", b.bytes, b.at)));
    }
    // SAFETY: the caller's contract.
    Ok(unsafe { std::slice::from_raw_parts(b.at as *const u8, b.bytes as usize) })
}

/// Captures a serialized graphics pipeline's blocks as the title gave them, every stage's, the ones the Core doesn't
/// build included, under `gpu.capture_shaders`; a block with no address or no bytes is empty, and a pipeline with a
/// block over [`SERIALIZED_BLOCK`] isn't captured.
///
/// # Safety
/// A block the title names reads `bytes` bytes at `at`.
unsafe fn capture_graphics(d: &serialized::GraphicsDesc) {
    let block = |b: serialized::Block| -> Option<&[u8]> {
        if b.at == 0 || b.bytes == 0 {
            Some(&[])
        } else if b.bytes > SERIALIZED_BLOCK {
            None
        } else {
            // SAFETY: the caller's contract.
            Some(unsafe { std::slice::from_raw_parts(b.at as *const u8, b.bytes as usize) })
        }
    };
    let stage = |s: serialized::StageBlocks| Some(capture::stage(block(s.code)?, block(s.metadata)?));
    let read = || {
        let [gs, es, hs, ls, fetch] = d.others.map(stage);
        Some(capture::Pipeline::Graphics {
            registers: block(d.registers)?,
            pipeline: block(d.pipeline)?,
            vertex: stage(d.vertex)?.unwrap_or_default(),
            pixel: stage(d.pixel)?,
            others: [gs?, es?, hs?, ls?, fetch?],
        })
    };
    if let Some(pipeline) = read() {
        capture::capture_pipeline(&pipeline);
    }
}

/// Makes a compute pipeline from a serialized one: its program translated as a container's would be.
///
/// # Safety
/// `desc` is null or the title's description, whose blocks are readable; `iid` and `out` are as for [`hand_out`].
unsafe fn deserialize_compute(
    p: *mut Com<Device>,
    desc: *const serialized::ComputeDesc,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> Result<Hresult, Refusal> {
    let _scope = owner_scope(Owner::GpuObjects);
    let call = pipeline_stats::Call::start();
    let d = read(desc).ok_or((E_INVALIDARG, String::new()))?;
    // SAFETY (each block): the caller's contract.
    let (registers, metadata, code) = unsafe {
        (serialized_block(d.registers, "registers")?, serialized_block(d.metadata, "metadata")?, serialized_block(d.code, "code")?)
    };
    capture::capture_pipeline(&capture::Pipeline::Compute { registers, metadata, code });
    let native = pipeline_stats::time(&STATS.deserializes, || serialized::compute(registers, metadata, code))
        .map_err(|why| (E_NOTIMPL, format!("the serialized pipeline: {why}")))?;
    // SAFETY: the caller's contract.
    let root_signature = unsafe { title_root(d.root_signature as *mut c_void) }?;
    let device = device_of(p)?;
    let StageIo::Cs(io) = &native.io else { unreachable!("a serialized compute program has dispatch settings") };
    let threads = io.threads;
    let program = StageRecipe::new(fitted(&native, &root_signature), None, Vec::new(), "the serialized compute program".into());
    if pipeline_stats::time(&STATS.origins, || super::entry::from_bvh_builder(code.as_ptr() as u64)) {
        let _ = program.rays.set(true);
    }
    let program = Arc::new(program);
    // SAFETY: the caller's contract.
    unsafe { make(device, root_signature, Recipe::Compute { program, threads }, Expanded::None, iid, out, call) }
}

/// Makes a graphics pipeline from a serialized one: both programs translated as containers' would be, and the state
/// its blocks give. A refusal names every reason found: each program's and the state's.
///
/// # Safety
/// `desc` is null or the title's description, whose blocks are readable; `iid` and `out` are as for [`hand_out`].
unsafe fn deserialize_graphics(
    p: *mut Com<Device>,
    desc: *const serialized::GraphicsDesc,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> Result<Hresult, Refusal> {
    let _scope = owner_scope(Owner::GpuObjects);
    let call = pipeline_stats::Call::start();
    let d = read(desc).ok_or((E_INVALIDARG, String::new()))?;
    if capture::enabled() {
        // SAFETY: the caller's contract.
        unsafe { capture_graphics(&d) };
    }
    if let Some(what) = d.unbuilt() {
        return Err((E_NOTIMPL, format!("the serialized pipeline has {what}, which the Core doesn't build yet")));
    }
    let mesh = d.mesh();
    // SAFETY (each block): the caller's contract.
    let s = unsafe {
        let pixel = if d.pixel == serialized::StageBlocks::default() {
            None
        } else {
            Some((serialized_block(d.pixel.code, "pixel code")?, serialized_block(d.pixel.metadata, "pixel metadata")?))
        };
        let primitive = match mesh {
            Some(m) => serialized::Primitive::Mesh(serialized_block(m.code, "mesh code")?, serialized_block(m.metadata, "mesh metadata")?),
            None => serialized::Primitive::Vertex(
                serialized_block(d.vertex.code, "vertex code")?,
                serialized_block(d.vertex.metadata, "vertex metadata")?,
            ),
        };
        let (registers, words) = (serialized_block(d.registers, "registers")?, serialized_block(d.pipeline, "pipeline words")?);
        pipeline_stats::time(&STATS.deserializes, || serialized::graphics(registers, words, primitive, pixel))
    }
    .map_err(|why| (E_NOTIMPL, format!("the serialized pipeline: {why}")))?;
    // SAFETY: the caller's contract.
    let root_signature = unsafe { title_root(d.root_signature as *mut c_void) }?;
    let device = device_of(p)?;
    let code = |b: serialized::Block| graphics::Bytecode { at: b.at, bytes: b.bytes };
    let state = match mesh {
        Some(m) => graphics::Graphics { mesh: code(m.code), ps: code(d.pixel.code), ..s.state },
        None => graphics::Graphics { vs: code(d.vertex.code), ps: code(d.pixel.code), ..s.state },
    };
    let g = graphics::check(state).map_err(refused)?;
    static ASSUMED: std::sync::Once = std::sync::Once::new();
    ASSUMED.call_once(|| {
        eprintln!(
            "xsemu-core: d3d12_xs: serialized graphics pipelines are built with every colour channel written and no \
             depth bias: their registers aren't located yet"
        )
    });
    let recipe = |stage: Stage, native, params| {
        (stage, StageRecipe::new(fitted(&native, &root_signature), params, Vec::new(), format!("the serialized {} program", stage.name())))
    };
    let primitive = if mesh.is_some() { Stage::Mesh } else { Stage::Vertex };
    let mut stages = vec![recipe(primitive, s.primitive, Some(s.params))];
    stages.extend(s.pixel.map(|native| recipe(Stage::Pixel, native, None)));
    let recipe = Recipe::Graphics(Arc::new(GraphicsRecipe { g: kept(g), stages: Stages::new(stages, true) }));
    // SAFETY: the caller's contract.
    unsafe { make(device, root_signature, recipe, g.expanded(), iid, out, call) }
}

/// `DeserializeComputePipelineStateX(desc, iid, out)`: a compute pipeline from the console driver's serialized form
/// (`serialized.rs`).
pub unsafe extern "system" fn deserialize_compute_x(
    p: *mut Com<Device>,
    desc: *const c_void,
    iid: *const Guid,
    out: *mut *mut c_void,
) -> Hresult {
    let desc = desc.cast::<serialized::ComputeDesc>();
    // SAFETY: the title's description and out pointer.
    let made = unsafe { deserialize_compute(p, desc, iid, out) };
    if made.is_err() && !out.is_null() {
        // SAFETY: the title's out pointer.
        unsafe { *out = std::ptr::null_mut() };
    }
    outcome(made, "ID3D12Device::DeserializeComputePipelineStateX", |why| {
        format!("p = {:?}, desc = {:x?}, iid = {:?}, out = {:?}: {why}", p, read(desc), iid_of(iid), out)
    })
}

/// `GetCachedBlob(out)`: the host's blob would mean nothing to the console's deserializer, so there is none.
unsafe extern "system" fn get_cached_blob(p: *mut Com<PipelineState>, out: *mut *mut c_void) -> Hresult {
    if !out.is_null() {
        // SAFETY: the title's out pointer.
        unsafe { *out = std::ptr::null_mut() };
    }
    failed(E_NOTIMPL, "ID3D12PipelineState::GetCachedBlob", || format!("p = {:?}, out = {:?}", p, out))
}

type List = *mut Com<GraphicsList>;

/// `SetPipelineState(pipeline)`: the pipeline the list's dispatches run.
unsafe extern "system" fn set_pipeline_state(p: List, pipeline: *mut c_void) {
    let _cpu = crate::cpu_times::time(crate::cpu_times::Call::Pipeline);
    // SAFETY: the title's pipeline pointer.
    match unsafe { ComPtr::<PipelineState>::from_title(pipeline) } {
        // SAFETY: the table only reaches these functions through our graphics lists.
        Some(ps) => unsafe { (*p).inner.rec.set_pipeline(ps) },
        None => {
            failed(E_INVALIDARG, "command list::SetPipelineState", || {
                format!("p = {:?}, pipeline = {:?}: not a pipeline the Core made", p, pipeline)
            });
        }
    }
}

fn dispatch_with(p: List, site: &'static str, groups: impl FnOnce([u32; 3]) -> [u32; 3]) {
    let _cpu = crate::cpu_times::time(crate::cpu_times::Call::Dispatch);
    let issue = |l: &ID3D12GraphicsCommandList, threads| {
        let [x, y, z] = groups(threads);
        // SAFETY: a recording host list.
        unsafe { l.Dispatch(x, y, z) };
        super::call_times::Shape::Groups([x, y, z])
    };
    // SAFETY: the table only reaches these functions through our graphics lists.
    match unsafe { (*p).inner.rec.dispatch(issue) } {
        Ok(()) => super::activity::add(super::activity::Count::Dispatch, 1),
        Err((compile::COMPILING, _)) => {}
        Err((compile::RAYS_OFF, _)) => {
            STATS.rays_skipped.fetch_add(1, Ordering::Relaxed);
        }
        Err((hr, why)) => {
            super::activity::add(super::activity::Count::DispatchDropped, 1);
            failed(hr, site, || format!("p = {p:?}: {why}; the dispatch is dropped"));
        }
    }
}

unsafe extern "system" fn dispatch(p: List, x: u32, y: u32, z: u32) {
    dispatch_with(p, "command list::Dispatch", |_| [x, y, z]);
}

/// `DispatchX(x, y, z, flags)`: with `DISPATCH_THREADS` the counts are threads, rounded up to whole groups.
unsafe extern "system" fn dispatch_x(p: List, x: u32, y: u32, z: u32, flags: u32) {
    dispatch_with(p, "command list::DispatchX", |threads| dispatch_groups([x, y, z], flags, threads));
}

/// The graphics list's pipeline and dispatch methods.
pub fn graphics() -> Vec<(&'static str, usize)> {
    vec![
        ("SetPipelineState", set_pipeline_state as *const () as usize),
        ("Dispatch", dispatch as *const () as usize),
        ("DispatchX", dispatch_x as *const () as usize),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_build_says_what_it_reads_its_buffers_as() {
        assert_eq!(built_for(&[]), "any buffer, read as it runs");
        let none = Known::default();
        assert_eq!(built_for(&[none.clone(), Known { images_apart: true, ..none }]), "0 V# words bound, its images apart");
    }
}
