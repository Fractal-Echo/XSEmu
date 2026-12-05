//! `xsemu-core warm-up`'s builds: each pipeline of a title's record ([`record::Pipeline`]) translated and compiled as
//! the run that recorded it built it, on a console device of the warm-up's own, outside the game. The record's static
//! samplers are placed where the run placed them before anything translates, so each program comes out as the run's
//! DXIL (from the translation cache where it holds it) and its host pipeline under the run's key in the pipeline
//! cache; a pipeline the cache holds already isn't compiled again. Nothing is placed for the GPU to run, and no
//! pipeline is kept past its compile.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

use xsemu_shader::translate::Known;

use super::{
    Device, Refusal, Stage, StageRecipe, compute_key, compute_pipeline, drawn_by, graphics_key, graphics_root, host_root, stream_pipeline,
    translated,
};
use crate::device::Gpu;
use crate::xs::abi::Edition;
use crate::xs::com::{ComPtr, Hresult};
use crate::xs::entry::CreateDeviceParams;
use crate::xs::record::{self, Digest, Record};
use crate::xs::{compile, pipeline_cache};

/// What building one recorded pipeline came to.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Built {
    /// The pipeline cache holds its compiled form already.
    Kept,
    /// Compiled and kept, its driver compile taking `ms`, of `dxil` bytes.
    Compiled { ms: f64, dxil: usize },
    /// Its programs trace rays, and `gpu.raytracing` is off.
    RaysOff,
    /// Not compiled: the warm-up was cancelled while it waited for memory.
    Cancelled,
}

/// A translated pipeline's compile.
type Compile = Box<dyn FnOnce(&Device) -> Result<(), Refusal> + Send>;

/// A pipeline translated, not yet compiled: its key in the pipeline cache and its DXIL bytes.
pub struct Translated {
    pub key: [u8; 16],
    pub dxil: usize,
    compile: Compile,
}

/// The warm-up's console device and the record's programs as builds take them.
pub struct Warmer {
    device: ComPtr<Device>,
    programs: HashMap<Digest, Arc<StageRecipe>>,
    /// The record's static samplers placed where it says.
    pub samplers_placed: usize,
}

// SAFETY: the device is free-threaded, as the title's is; the programs are shared read-only.
unsafe impl Send for Warmer {}
unsafe impl Sync for Warmer {}

impl Warmer {
    /// A console device on `gpu` with `record`'s static samplers placed, and its programs.
    pub fn new(gpu: Arc<Gpu>, raytracing: bool, record: &Record) -> Result<Warmer, Hresult> {
        let _scope = owner_scope(Owner::GpuObjects);
        let params = CreateDeviceParams { version: 0x0002_0004, ..Default::default() };
        let device = Device::new(gpu, params, raytracing, Edition::Marked)?;
        let samplers_placed = device.bindless.place_static_samplers(&record.samplers);
        let programs = record
            .programs
            .iter()
            .map(|(d, p)| {
                let recipe = StageRecipe::new(Arc::new(p.native.clone()), p.params.clone(), p.attributes.clone(), p.named.clone());
                let _ = recipe.rays.set(p.rays);
                (*d, Arc::new(recipe))
            })
            .collect();
        Ok(Warmer { device: ComPtr::new(device), programs, samplers_placed })
    }

    /// `p` translated as its run did, or `Built::RaysOff`, or why it can't be.
    pub fn translate(&self, p: &record::Pipeline) -> Result<Result<Translated, Built>, String> {
        let programs = p
            .programs()
            .iter()
            .map(|d| self.programs.get(d).cloned())
            .collect::<Option<Vec<_>>>()
            .ok_or("a program the record doesn't hold")?;
        let device = &self.device.inner;
        if !device.raytracing && programs.iter().any(|s| s.traces_rays()) {
            return Ok(Err(Built::RaysOff));
        }
        let known = |k: usize| p.shape.get(k).cloned().unwrap_or_else(Known::default);
        let why = |(hr, why): Refusal| format!("{why} ({hr:#010x})");
        match &p.of {
            record::Of::Compute { .. } => {
                let dxil = translated(device, &programs[0], &known(0)).map_err(why)?.dxil;
                let key = compute_key(&dxil);
                let dxil_bytes = dxil.len();
                let compile = Box::new(move |device: &Device| {
                    let root = host_root(device).map_err(|hr| (hr, "the host refused the compute root signature".to_string()))?;
                    compute_pipeline(&device.gpu.device, &root, &dxil)
                        .map(drop)
                        .map_err(|e| (e.code().0, "the host refused the pipeline".into()))
                });
                Ok(Ok(Translated { key, dxil: dxil_bytes, compile }))
            }
            record::Of::Graphics { g, stages, .. } => {
                let mut dxil: Vec<(Stage, Arc<Vec<u8>>)> = Vec::new();
                for (k, ((stage, _), s)) in stages.iter().zip(&programs).enumerate() {
                    dxil.push((*stage, translated(device, s, &known(k)).map_err(why)?.dxil));
                }
                let g = drawn_by(*g, programs.iter().map(|s| &*s.native));
                let shaders: Vec<(Stage, &[u8])> = dxil.iter().map(|(s, d)| (*s, &d[..])).collect();
                let (_, key) = graphics_key(&g, &shaders).map_err(why)?;
                let dxil_bytes = dxil.iter().map(|(_, d)| d.len()).sum();
                let compile = Box::new(move |device: &Device| {
                    let root = graphics_root(device).map_err(|hr| (hr, "the host refused the graphics root signature".to_string()))?;
                    let shaders: Vec<(Stage, &[u8])> = dxil.iter().map(|(s, d)| (*s, &d[..])).collect();
                    stream_pipeline(&device.gpu.device, &root, &g, &shaders).map(drop)
                });
                Ok(Ok(Translated { key, dxil: dxil_bytes, compile }))
            }
        }
    }

    /// Compiles `t` unless the pipeline cache holds its compiled form, starting once the compile memory gate
    /// ([`compile::admit`]) lets it, unless `cancelled` is set by then.
    pub fn compile(&self, t: Translated, cancelled: &AtomicBool) -> Result<Built, String> {
        if pipeline_cache::has(&t.key) {
            return Ok(Built::Kept);
        }
        let Some(_admitted) = compile::admit_unless(t.dxil, || cancelled.load(Ordering::Relaxed)) else {
            return Ok(Built::Cancelled);
        };
        if cancelled.load(Ordering::Relaxed) {
            return Ok(Built::Cancelled);
        }
        let started = Instant::now();
        (t.compile)(&self.device.inner).map_err(|(hr, why)| format!("{why} ({hr:#010x})"))?;
        Ok(Built::Compiled { ms: started.elapsed().as_secs_f64() * 1e3, dxil: t.dxil })
    }
}
