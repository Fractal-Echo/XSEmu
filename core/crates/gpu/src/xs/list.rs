//! Command lists. The title records on its own threads, straight into host lists ([`Segment`]s),
//! translating as it goes. One [`Recorder`] serves both console list classes: the graphics list
//! (direct and compute) and the DMA list.
//!
//! A title may execute a list that is still open and keep recording (section 8 of the facts note):
//! the queue then takes the list's segments as a stream, holding its later work until the list
//! closes, and each kickoff sends the part recorded so far.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::ffi::c_void;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use windows::Win32::Graphics::Direct3D12::{
    D3D12_FEATURE_D3D12_OPTIONS6, D3D12_FEATURE_DATA_D3D12_OPTIONS6, D3D12_PREDICATION_OP, D3D12_PREDICATION_OP_EQUAL_ZERO,
    D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT, D3D12_RESOURCE_STATES, D3D12_SHADING_RATE, D3D12_SHADING_RATE_2X2,
    D3D12_SHADING_RATE_2X4, D3D12_SHADING_RATE_4X2, D3D12_SHADING_RATE_4X4, D3D12_SHADING_RATE_COMBINER,
    D3D12_VARIABLE_SHADING_RATE_TIER_1, D3D12_VARIABLE_SHADING_RATE_TIER_2, ID3D12Device, ID3D12Fence, ID3D12GraphicsCommandList,
    ID3D12GraphicsCommandList5, ID3D12QueryHeap, ID3D12Resource,
};
use windows::core::Interface;

use super::abi::{Edition, Iface};
use super::allocator::{Allocator, Kind, Segment};
use super::binder::{self, Roots, WordCheck};
use super::com::{Class, Com, ComPtr, E_FAIL, E_INVALIDARG, E_NOTIMPL, Hresult, S_OK, Unknown, downcast};
use super::device::Device;
use super::draw::DrawState;
use super::fill::Transition;
use super::graphics::Stage;
use super::heaps::KnownCheck;
use super::labels::Wait;
use super::pipeline::{
    BINDINGS_PARAM, GRAPHICS_BINDINGS_PARAM, PipelineState, Programs, USER_DATA_PARAM, graphics_root, host_root, user_data_param,
};
use super::resource::Chunk;
use super::rootsig::TableSpan;
use xsemu_shader::binding::{Bindings, CODE_ADDRESS_DWORD, ConstantTable, MAX_USER_SGPRS, UNRESOLVED};
use xsemu_shader::binding::{KNOWN_RUNS, KnownRun, TYPED_VIEWS, TypedView};
use xsemu_shader::container::native::{HwStage, RootParam};
use xsemu_shader::translate::{BufferPlace, ImagePair, Known};
use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

/// What a queue runs for one list in `ExecuteCommandLists`.
pub enum Batch {
    /// A closed list: its segments, which it keeps, so it can run again.
    Closed(Vec<Arc<Segment>>),
    /// A list still open: its segments as the title closes them, ending when it closes.
    Stream(Receiver<Arc<Segment>>),
}

#[derive(Default)]
struct Recording {
    allocator: Option<ComPtr<Allocator>>,
    current: Option<Segment>,
    closed: Vec<Arc<Segment>>,
    stream: Option<Sender<Arc<Segment>>>,
    roots: Roots,
    /// The pipeline draws and dispatches run.
    pipeline: Option<ComPtr<PipelineState>>,
    draw: DrawState,
    /// Transitions of textures filled from title memory, applied to their states at each submit.
    transitions: Vec<Transition>,
    /// The predicate set (`SetPredication`), carried to each segment after the first.
    predication: Option<(ID3D12Resource, u64, D3D12_PREDICATION_OP)>,
    /// The shading rate set (`RSSetShadingRate`), carried the same way.
    shading: Option<ShadingRate>,
    /// The segment's gather buffer for indirect arguments: its own, since states decay between segments.
    gather: Option<GatherRoom>,
    /// The host state each buffer the list's transitions named is left in, by its pointer and serial.
    buffer_states: HashMap<(u64, u64), D3D12_RESOURCE_STATES>,
    /// The known runs the list's draws and dispatches hold, checked at each submit.
    known: Vec<KnownCheck>,
    /// The V#s its binds read from volatile tables, and the pipeline built for each, checked at each submit.
    words: HashMap<(WordCheck, usize), ComPtr<PipelineState>>,
}

/// A gather buffer, the bytes of it the segment used, and the state its last use left it in.
#[derive(Clone)]
struct GatherRoom {
    buffer: ID3D12Resource,
    size: u64,
    used: u64,
    state: D3D12_RESOURCE_STATES,
}

/// Room for indirect arguments in a gather buffer ([`Recorder::gather`]): where, and the state the buffer is in before
/// the copies into it, which leave it in `INDIRECT_ARGUMENT`.
pub struct Gathered {
    pub buffer: ID3D12Resource,
    pub offset: u64,
    pub before: D3D12_RESOURCE_STATES,
}

/// Where each gathered range starts in a gather buffer.
const GATHER_ALIGNMENT: u64 = 256;

/// A base shading rate and its two combiners.
pub type ShadingRate = (D3D12_SHADING_RATE, [D3D12_SHADING_RATE_COMBINER; 2]);

pub struct Recorder {
    pub kind: Kind,
    device: ComPtr<Device>,
    state: Mutex<Recording>,
}

impl Recorder {
    pub fn new(device: ComPtr<Device>, kind: Kind) -> Recorder {
        let _scope = owner_scope(Owner::GpuObjects);
        Recorder { kind, device, state: Mutex::new(Recording::default()) }
    }

    fn lock(&self) -> MutexGuard<'_, Recording> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The draw state the list holds now.
    #[cfg(test)]
    pub fn draw_state_now(&self) -> DrawState {
        self.lock().draw.clone()
    }

    /// Starts recording on `allocator`, with `pipeline` set when there is one. A list still open is closed and its
    /// work dropped first.
    pub fn reset(&self, allocator: ComPtr<Allocator>, pipeline: Option<ComPtr<PipelineState>>) -> Hresult {
        if allocator.inner.kind != self.kind || (pipeline.is_some() && self.kind == Kind::Dma) {
            return E_INVALIDARG;
        }
        let _scope = owner_scope(Owner::GpuObjects);
        let mut r = self.lock();
        if r.current.is_some() || r.stream.is_some() {
            eprintln!("xsemu-core: d3d12_xs: a {} list was reset while still open; its open work is dropped", self.kind.label());
        }
        *r = Recording::default();
        match Segment::open(&self.device, self.kind, &allocator.inner.host) {
            Ok(s) => {
                if super::probe::target().is_some() {
                    let gpu = &self.device.inner.gpu.device;
                    allocator.inner.probes.lock().unwrap_or_else(|e| e.into_inner()).read(gpu, s.list(), super::probe::What::Start);
                }
                r.current = Some(s);
                r.allocator = Some(allocator);
                r.pipeline = pipeline;
                S_OK
            }
            Err(e) => e.code().0,
        }
    }

    pub fn close(&self) -> Hresult {
        let mut r = self.lock();
        let Some(mut segment) = r.current.take() else { return E_FAIL };
        if let Err(e) = segment.close() {
            r.stream = None;
            return e.code().0;
        }
        match r.stream.take() {
            Some(tx) => {
                self.device.inner.sync_descriptors();
                let _ = tx.send(Arc::new(segment));
            }
            None => r.closed.push(Arc::new(segment)),
        }
        S_OK
    }

    /// Ends the segment being recorded and starts the next on the same allocator.
    fn cut(r: &mut Recording, device: &ComPtr<Device>, kind: Kind) -> windows::core::Result<Option<Segment>> {
        let (Some(mut segment), Some(allocator)) = (r.current.take(), r.allocator.as_ref()) else { return Ok(None) };
        segment.close()?;
        let next = Segment::open(device, kind, &allocator.inner.host)?;
        if let Some((buffer, offset, op)) = &r.predication {
            // SAFETY: a recording host list and a live buffer.
            unsafe { next.list().SetPredication(buffer, *offset, *op) };
        }
        if let Some(rate) = &r.shading {
            set_shading_rate(next.list(), rate);
        }
        r.current = Some(next);
        r.gather = None;
        r.draw.applied = false;
        Ok(Some(segment))
    }

    /// `Wait32BitValueX` and `Wait64BitValueX`: ends the segment being recorded, and the queue
    /// runs the next only once `wait` holds.
    pub fn wait(&self, wait: Wait) -> windows::core::Result<()> {
        self.boundary(|next| next.wait = Some(wait))
    }

    /// A title's GPU write to a fence's word: ends the segment being recorded, and the queue
    /// signals the fence after it.
    pub fn signal(&self, fence: ID3D12Fence, value: u64) -> windows::core::Result<()> {
        self.boundary(|next| next.signal = Some((fence, value)))
    }

    /// Ends the segment being recorded and marks the next with what the queue does between them.
    fn boundary(&self, mark: impl FnOnce(&mut Segment)) -> windows::core::Result<()> {
        let _scope = owner_scope(Owner::GpuObjects);
        let mut r = self.lock();
        let Some(done) = Self::cut(&mut r, &self.device, self.kind)? else { return Ok(()) };
        if let Some(next) = r.current.as_mut() {
            mark(next);
        }
        match r.stream.as_ref() {
            Some(tx) => {
                self.device.inner.sync_descriptors();
                let _ = tx.send(Arc::new(done));
            }
            None => r.closed.push(Arc::new(done)),
        }
        Ok(())
    }

    /// Records into the open host list, keeping `chunk` open until the list's allocator is reset.
    pub fn record_holding<R>(
        &self,
        chunks: impl IntoIterator<Item = Arc<Chunk>>,
        f: impl FnOnce(&ID3D12GraphicsCommandList) -> R,
    ) -> Option<R> {
        let r = self.lock();
        let (Some(segment), Some(allocator)) = (r.current.as_ref(), r.allocator.as_ref()) else { return None };
        for c in chunks {
            allocator.inner.hold(c);
        }
        Some(f(segment.list()))
    }

    /// `size` bytes at a multiple of `align` from the list's allocator ([`Allocator::allocate`]); `None` with no
    /// allocator.
    pub fn allocate(&self, size: u64, align: u64) -> Option<windows::core::Result<u64>> {
        let allocator = self.lock().allocator.clone()?;
        Some(allocator.inner.allocate(size, align))
    }

    /// `data` in upload memory of the list's allocator, for a copy to read; `None` on a closed list.
    pub fn staged(&self, data: &[u32]) -> Option<windows::core::Result<(ID3D12Resource, u64)>> {
        let r = self.lock();
        r.current.as_ref()?;
        Some(r.allocator.as_ref()?.inner.staged(data))
    }

    /// Room for each of `lens` bytes of indirect arguments in turn in the segment's gather buffer, from the list's
    /// allocator ([`super::allocator::Allocator::gather_chunk`]); all or none, and `None` on a closed list. The caller
    /// records the copies into each, in order, before asking for more room, leaving the buffer in `INDIRECT_ARGUMENT`.
    pub fn gather(&self, lens: &[u64]) -> Option<windows::core::Result<Vec<Gathered>>> {
        let mut r = self.lock();
        r.current.as_ref()?;
        let allocator = r.allocator.clone()?;
        let mut room = r.gather.clone();
        let mut out = Vec::with_capacity(lens.len());
        for &bytes in lens {
            let g = match room.take() {
                Some(g) if g.used.next_multiple_of(GATHER_ALIGNMENT) + bytes <= g.size => g,
                _ => match allocator.inner.gather_chunk(bytes) {
                    Ok((buffer, size)) => GatherRoom { buffer, size, used: 0, state: D3D12_RESOURCE_STATE_COMMON },
                    Err(e) => return Some(Err(e)),
                },
            };
            let offset = g.used.next_multiple_of(GATHER_ALIGNMENT);
            out.push(Gathered { buffer: g.buffer.clone(), offset, before: g.state });
            room = Some(GatherRoom { used: offset + bytes, state: D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT, ..g });
        }
        if room.is_some() {
            r.gather = room;
        }
        Some(Ok(out))
    }

    /// A timestamp query of the list's allocator; `None` on a closed list.
    pub fn stamp(&self) -> Option<windows::core::Result<(ID3D12QueryHeap, u32)>> {
        let r = self.lock();
        r.current.as_ref()?;
        Some(r.allocator.as_ref()?.inner.stamp())
    }

    /// `RSSetShadingRate` on a list that's recording, where the host shades at variable rates: on
    /// the segment being recorded and every one after it.
    pub fn set_shading_rate(&self, rate: ShadingRate) {
        let mut r = self.lock();
        let Some(segment) = r.current.as_ref() else { return };
        if set_shading_rate(segment.list(), &rate) {
            r.shading = Some(rate);
        }
    }

    /// `SetPredication` on a list that's recording: on the segment being recorded and every one
    /// after it.
    pub fn set_predication(&self, predicate: Option<(ID3D12Resource, u64, D3D12_PREDICATION_OP)>) {
        let _scope = owner_scope(Owner::GpuObjects);
        let mut r = self.lock();
        let Some(segment) = r.current.as_ref() else { return };
        match &predicate {
            // SAFETY: a recording host list and a live buffer.
            Some((buffer, offset, op)) => unsafe { segment.list().SetPredication(buffer, *offset, *op) },
            // SAFETY: a recording host list.
            None => unsafe { segment.list().SetPredication(None, 0, D3D12_PREDICATION_OP_EQUAL_ZERO) },
        }
        r.predication = predicate;
    }

    /// What a queue's `ExecuteCommandLists` runs for this list.
    pub fn submit(&self) -> windows::core::Result<Batch> {
        let mut r = self.lock();
        for t in &r.transitions {
            t.apply();
        }
        if !r.known.is_empty() && !self.device.inner.unapplied_remaps.wait(super::labels::LIMIT) {
            super::failures::failed(
                E_FAIL,
                "ExecuteCommandLists (a queued page remap wasn't applied in time; known runs checked against the mapping before it)",
                || format!("{:?}", super::labels::LIMIT),
            );
        }
        self.device.inner.bindless.recheck(&mut r.known);
        let bindless = &self.device.inner.bindless;
        for ((check, _), pipeline) in &r.words {
            if !check.holds(|at| bindless.heap_word(at)) && !pipeline.inner.volatile_changed.swap(true, Ordering::Relaxed) {
                super::failures::failed(
                    E_NOTIMPL,
                    "ExecuteCommandLists (a V# in a volatile table changed after a draw or dispatch built for it was recorded; its pipeline reads volatile V#s as it runs from now on)",
                    || format!("{:#x}", check.at),
                );
            }
        }
        if r.current.is_none() {
            return Ok(Batch::Closed(r.closed.clone()));
        }
        if r.stream.is_some() {
            return Err(windows::core::Error::new(windows::core::HRESULT(E_FAIL), "an open list was executed twice"));
        }
        let (tx, rx) = channel();
        for s in r.closed.drain(..) {
            let _ = tx.send(s);
        }
        if let Some(s) = Self::cut(&mut r, &self.device, self.kind)? {
            let _ = tx.send(Arc::new(s));
        }
        r.stream = Some(tx);
        Ok(Batch::Stream(rx))
    }

    /// `KickoffX`: on a list executed while open, sends the part recorded so far.
    pub fn kickoff(&self) {
        let mut r = self.lock();
        if r.stream.is_none() {
            return;
        }
        match Self::cut(&mut r, &self.device, self.kind) {
            Ok(Some(s)) => {
                self.device.inner.sync_descriptors();
                let _ = r.stream.as_ref().expect("checked above").send(Arc::new(s));
            }
            Ok(None) => {}
            Err(e) => {
                r.stream = None;
                eprintln!("xsemu-core: d3d12_xs: kickoff of a {} list failed, its queue moves on without the rest: {e}", self.kind.label());
            }
        }
    }

    pub fn is_streaming(&self) -> bool {
        self.lock().stream.is_some()
    }

    /// Ends this list's stream to a queue that is going away: the work recorded after it ends
    /// stays with the list.
    pub fn abandon_stream(&self) {
        self.lock().stream = None;
    }

    /// Records into the open host list; `None` when the list is closed (the call is dropped, as a
    /// command on a closed list is on the console).
    pub fn record<R>(&self, f: impl FnOnce(&ID3D12GraphicsCommandList) -> R) -> Option<R> {
        self.lock().current.as_ref().map(|s| f(s.list()))
    }

    /// Under `gpu.probe`, records a read of the watched dword after `op`, which the list just recorded.
    pub fn probe(&self, op: &'static str) {
        if super::probe::target().is_none() {
            return;
        }
        let _scope = owner_scope(Owner::GpuObjects);
        let r = self.lock();
        let (Some(s), Some(a)) = (r.current.as_ref(), r.allocator.as_ref()) else { return };
        a.inner.probes.lock().unwrap_or_else(|e| e.into_inner()).read(&self.device.inner.gpu.device, s.list(), super::probe::What::Op(op));
    }

    /// Records the UAV clear `views` with `f`: its own descriptors and the resource they view, which the list's
    /// allocator then holds until its reset; with no recording list, gives the descriptors straight back. Whether it
    /// was recorded.
    pub fn record_clear(&self, views: &super::heaps::ClearViews, f: impl FnOnce(&ID3D12GraphicsCommandList)) -> bool {
        let r = self.lock();
        match (r.current.as_ref(), r.allocator.as_ref()) {
            (Some(s), Some(a)) => {
                f(s.list());
                a.inner.hold_clear(views.pair, views.resource.clone());
                true
            }
            _ => {
                self.device.inner.bindless.free_clears(vec![views.pair]);
                false
            }
        }
    }

    /// Notes transitions of filled textures: at once on a list already executed while open,
    /// otherwise when it's submitted.
    pub fn transitions(&self, t: Vec<Transition>) {
        if t.is_empty() {
            return;
        }
        let mut r = self.lock();
        if r.stream.is_some() {
            t.iter().for_each(Transition::apply);
        } else if r.current.is_some() {
            r.transitions.extend(t);
        }
    }

    /// Notes the host states the list's transitions leave buffers in ([`super::commands::buffer_states`]).
    pub fn note_buffer_states(&self, states: Vec<((u64, u64), D3D12_RESOURCE_STATES)>) {
        if states.is_empty() {
            return;
        }
        let mut r = self.lock();
        if r.current.is_some() {
            r.buffer_states.extend(states);
        }
    }

    /// The host state the list's own transitions left the buffer `raw` with serial `serial` in, if any named it.
    pub fn buffer_state(&self, raw: u64, serial: u64) -> Option<D3D12_RESOURCE_STATES> {
        self.lock().buffer_states.get(&(raw, serial)).copied()
    }

    pub fn device(&self) -> &ComPtr<Device> {
        &self.device
    }

    /// Changes the draw state of a list that's recording; a closed list's stays as it was.
    pub fn draw_state(&self, f: impl FnOnce(&mut DrawState)) {
        let _scope = owner_scope(Owner::GpuObjects);
        let mut r = self.lock();
        if r.current.is_some() {
            f(&mut r.draw);
            r.draw.applied = false;
        }
    }

    /// Changes the root state of a list that's recording; a closed list's stays as it was.
    pub fn roots(&self, f: impl FnOnce(&mut Roots)) {
        let _scope = owner_scope(Owner::GpuObjects);
        let mut r = self.lock();
        if r.current.is_some() {
            f(&mut r.roots);
        }
    }

    /// What one translated program of `stage` gets bound now, from the compute or the graphics
    /// root arguments: `b0`'s user SGPRs and `b1`. A compute layout's dwords past the stage's
    /// registers go into a table of the list's allocator, whose address SGPRs 0 and 1 take, as the
    /// console's driver spills them ([`binder::SPILL_FROM`]). `Err` says why the layout can't be bound.
    pub fn bind(
        &self,
        compute: bool,
        layout: &[RootParam],
        stage: HwStage,
        heap_slots: &[u32],
        constant_tables: &[ConstantTable],
        spans: &[Option<TableSpan>],
    ) -> Result<([u32; MAX_USER_SGPRS as usize], Bindings), String> {
        let _scope = owner_scope(Owner::GpuObjects);
        let r = self.lock();
        let args = if compute { &r.roots.compute } else { &r.roots.graphics };
        let binder::UserData { sgprs: mut user, spilled } = binder::user_data(layout, stage, args, &r.roots)?;
        if !spilled.is_empty() {
            if !binder::spills() {
                return Err("the program's root layout reaches past user-data dword 15, which gpu.spill_user_data (off) would spill".into());
            }
            let allocator = r.allocator.as_ref().ok_or("no allocator to spill the root layout's user data into")?;
            let bytes = spilled.len() as u64 * 4;
            let at = allocator.inner.allocate(bytes, 16).map_err(|e| format!("no allocator memory for the spilled user data: {e}"))?;
            // SAFETY: `bytes` of the allocator's title memory at `at`, ours until the title resets it, after the GPU is done.
            unsafe { std::ptr::copy_nonoverlapping(spilled.as_ptr(), at as *mut u32, spilled.len()) };
            user[0] = at as u32;
            user[1] = (at >> 32) as u32;
        }
        let b = &self.device.inner.bindless;
        let mut bindings =
            binder::bindings(args, &r.roots, layout, constant_tables, &b.bindings(), |a| b.resolve(a), |a| b.resolve_sampler(a));
        if let Some(allocator) = &r.allocator {
            binder::bind_loose_tables(&mut bindings, args, heap_slots, spans, |start, span| allocator.inner.loose_table(start, span));
        }
        Ok((user, bindings))
    }

    /// What a draw (or with `compute`, a dispatch) binds for a program of root layout `layout` whose V#s are read at
    /// `places`: each V#'s word 3 where the root arguments set put its table, when the root signature (`static_tables`)
    /// says its descriptors are static while set and a shader-visible heap holds it (a loose table's V#s are read as the
    /// program runs). Under `gpu.specialize_volatile`, until a submit of `pso` found one changed, a volatile table's are
    /// read too, into `reads` for the list's submits to read again. A V# whose range one directory run covers takes the
    /// next of `runs`, the draw's `Bindings::known_runs`, while there is one. Its image `pairs` are apart where the root
    /// arguments put each pair's two descriptors at different places ([`binder::images_apart`]). Under `gpu.typed_views`,
    /// a V# a typed view can stand for over its run takes the next of `views`, the draw's `Bindings::typed_views`, while
    /// there is one, its view made in the list's allocator ([`Allocator::typed_view`]).
    #[allow(clippy::too_many_arguments)]
    fn known(
        &self,
        compute: bool,
        pso: &PipelineState,
        layout: &[RootParam],
        places: &[BufferPlace],
        pairs: &[ImagePair],
        runs: &RefCell<Vec<(KnownRun, u64, u64)>>,
        views: &RefCell<Vec<(TypedView, KnownRun, u64, u64)>>,
        reads: &RefCell<Vec<WordCheck>>,
    ) -> Known {
        let static_tables = pso.static_tables();
        let volatile = super::compile::specializes_volatile() && !pso.volatile_changed.load(Ordering::Relaxed);
        if places.is_empty() && pairs.is_empty() {
            return Known::default();
        }
        let r = self.lock();
        let args = if compute { &r.roots.compute } else { &r.roots.graphics };
        let bindless = &self.device.inner.bindless;
        let run = |base: u64, bytes: u64| {
            let mut runs = runs.borrow_mut();
            if runs.len() >= KNOWN_RUNS as usize {
                return None;
            }
            let (srv, uav, delta) = bindless.run_covering(base, bytes)?;
            runs.push((KnownRun { srv, uav, delta, reserved: 0 }, base, bytes));
            Some(runs.len() as u8 - 1)
        };
        let allocator = r.allocator.as_ref().filter(|_| super::compile::typed_views());
        let view = |words: [u32; 4]| {
            let mut views = views.borrow_mut();
            let (allocator, (base, bytes)) = (allocator?, TypedView::range(words)?);
            if views.len() >= TYPED_VIEWS as usize {
                return None;
            }
            let made = bindless.typed_view(words)?;
            let uav = allocator.inner.typed_view(&made)?;
            // SAFETY: a buffer view's description.
            let elements = unsafe { made.desc.Anonymous.Buffer }.NumElements;
            views.push((TypedView { uav, elements, reserved: [0; 2] }, made.run, base, bytes));
            Some(views.len() as u8 - 1)
        };
        let mut checks = reads.borrow_mut();
        let checks = volatile.then_some(&mut *checks);
        let mut known = binder::known(layout, args, static_tables, places, |at| bindless.heap_word(at), run, view, checks);
        if known.buffer_word3.len() < places.len() {
            let _scope = owner_scope(Owner::GpuObjects);
            for &place in places {
                if let Some(why) = binder::unread(layout, args, static_tables, volatile, place, |at| bindless.heap_word(at)) {
                    say_unread(why);
                }
            }
        }
        known.images_apart = !pairs.is_empty() && binder::images_apart(layout, args, &r.roots, pairs);
        known
    }

    /// `SetPipelineState` on a list that's recording.
    pub fn set_pipeline(&self, pipeline: ComPtr<PipelineState>) {
        let _scope = owner_scope(Owner::GpuObjects);
        let mut r = self.lock();
        if r.current.is_some() {
            r.pipeline = Some(pipeline);
        }
    }

    /// Records a dispatch of the pipeline set, which `issue` records on the host list given the program's thread-group
    /// size, after the host pipeline and root signature, the bindless heaps, `b0` and `b1` from the compute root
    /// arguments by the program's root layout. A closed list drops it, as the console does; `Err` says why an open
    /// list couldn't record it.
    pub fn dispatch(
        &self,
        issue: impl FnOnce(&ID3D12GraphicsCommandList, [u32; 3]) -> super::call_times::Shape,
    ) -> Result<(), (Hresult, String)> {
        let r = self.dispatch_bound(issue);
        self.note_dropped(super::call_times::Kind::Dispatch, &r);
        r
    }

    /// Under `gpu.time_calls`, a draw or dispatch of the pipeline set that didn't record, by its programs and why.
    fn note_dropped(&self, kind: super::call_times::Kind, r: &Result<(), (Hresult, String)>) {
        let Err((_, why)) = r else { return };
        if !super::call_times::on() {
            return;
        }
        let _scope = owner_scope(Owner::GpuObjects);
        let Some(pipeline) = self.lock().pipeline.clone() else { return };
        super::call_times::dropped(super::call_times::Call::new(kind, pipeline.inner.programs_named().iter().copied()), why);
    }

    fn dispatch_bound(
        &self,
        issue: impl FnOnce(&ID3D12GraphicsCommandList, [u32; 3]) -> super::call_times::Shape,
    ) -> Result<(), (Hresult, String)> {
        let pipeline = {
            let r = self.lock();
            if r.current.is_none() {
                return Ok(());
            }
            r.pipeline.clone()
        };
        let Some(pipeline) = pipeline else { return Err((E_INVALIDARG, "no pipeline is set".into())) };
        let pso = &pipeline.inner;
        let (runs, views, reads) = (RefCell::new(Vec::new()), RefCell::new(Vec::new()), RefCell::new(Vec::new()));
        let (programs, host) = pso.bind(&|layout, places, pairs| self.known(true, pso, layout, places, pairs, &runs, &views, &reads))?;
        let Programs::Compute { program, threads } = programs else {
            return Err((E_INVALIDARG, "the pipeline set is a graphics pipeline".into()));
        };
        let (user, mut bindings) = self
            .bind(true, &program.layout, HwStage::Cs, &program.heap_slots, &program.constant_tables, pso.table_spans())
            .map_err(|why| (E_NOTIMPL, why))?;
        if let Some(k) = binder::unresolved_image_slot(&bindings, &program.heap_slots) {
            return Err((E_INVALIDARG, format!("the program reads images through root slot {k}, which names no shader-visible heap")));
        }
        let (runs, views) = (runs.into_inner(), views.into_inner());
        for (entry, (run, ..)) in bindings.known_runs.iter_mut().zip(&runs) {
            *entry = *run;
        }
        for (entry, (view, ..)) in bindings.typed_views.iter_mut().zip(&views) {
            *entry = *view;
        }
        let root = host_root(&self.device.inner).map_err(|hr| (hr, "the host has no binding contract root signature".to_string()))?;
        let _scope = owner_scope(Owner::GpuObjects);
        let mut r = self.lock();
        let Recording { current: Some(segment), allocator: Some(allocator), known, words: checked, .. } = &mut *r else { return Ok(()) };
        hold_words(checked, reads.into_inner(), &pipeline);
        let b0 = user_data(&user, program.code.address());
        let no_room = |e: windows::core::Error| (e.code().0, "no upload memory for the root constants".to_string());
        let [b0] = allocator.inner.constants([&b0]).map_err(no_room)?;
        let (b1, cpu) = allocator.inner.bindings(&bindings.dwords()).map_err(no_room)?;
        known.extend(checks(cpu, runs, views));
        let bindless = &self.device.inner.bindless;
        let l = segment.list();
        // SAFETY: a recording host list; every object it is given lives until the GPU is done with it (the device's,
        // the pipeline the title keeps, the constants until the allocator's reset).
        unsafe {
            l.SetDescriptorHeaps(&[Some(bindless.heap.clone()), Some(bindless.sampler_heap.clone())]);
            l.SetComputeRootSignature(&root);
            l.SetPipelineState(host);
            l.SetComputeRootConstantBufferView(USER_DATA_PARAM, b0);
            l.SetComputeRootConstantBufferView(BINDINGS_PARAM, b1);
        }
        let call = super::call_times::Call::new(super::call_times::Kind::Dispatch, [program.code.program]);
        let gpu = &self.device.inner.gpu.device;
        allocator.inner.calls.lock().unwrap_or_else(|e| e.into_inner()).around(gpu, l, call, || issue(l, *threads));
        allocator.inner.probes.lock().unwrap_or_else(|e| e.into_inner()).read(gpu, l, super::probe::What::Call(call));
        Ok(())
    }

    /// A draw of the graphics pipeline set, which `issue` records on the host list after each stage's `b0` from its
    /// program's layout and the graphics root arguments, `b1` with the draw's first instance `start_instance` and
    /// first vertex `first_vertex`, and the draw state the segment doesn't have yet. A `mesh` draw (a mesh dispatch)
    /// takes a pipeline with a mesh program, any other draw one without.
    pub fn draw(
        &self,
        start_instance: u32,
        first_vertex: i32,
        mesh: bool,
        issue: impl FnOnce(&ID3D12GraphicsCommandList),
    ) -> Result<(), (Hresult, String)> {
        let r = self.draw_bound(start_instance, first_vertex, mesh, issue);
        self.note_dropped(if mesh { super::call_times::Kind::Mesh } else { super::call_times::Kind::Draw }, &r);
        r
    }

    fn draw_bound(
        &self,
        start_instance: u32,
        first_vertex: i32,
        mesh: bool,
        issue: impl FnOnce(&ID3D12GraphicsCommandList),
    ) -> Result<(), (Hresult, String)> {
        let pipeline = {
            let r = self.lock();
            if r.current.is_none() {
                return Ok(());
            }
            r.pipeline.clone()
        };
        let Some(pipeline) = pipeline else { return Err((E_INVALIDARG, "no pipeline is set".into())) };
        let _scope = owner_scope(Owner::GpuObjects);
        let (runs, views, reads) = (RefCell::new(Vec::new()), RefCell::new(Vec::new()), RefCell::new(Vec::new()));
        let (programs, host) = pipeline
            .inner
            .bind(&|layout, places, pairs| self.known(false, &pipeline.inner, layout, places, pairs, &runs, &views, &reads))?;
        let Programs::Graphics(stages) = programs else {
            return Err((E_INVALIDARG, "the pipeline set is a compute pipeline".into()));
        };
        if stages.iter().any(|(stage, _)| *stage == Stage::Mesh) != mesh {
            let why = if mesh { "the pipeline set has no mesh program" } else { "the pipeline set is a mesh pipeline" };
            return Err((E_INVALIDARG, why.into()));
        }
        let mut b0s = Vec::with_capacity(stages.len());
        let mut shared: Option<Bindings> = None;
        for (stage, program) in stages.iter() {
            let (user, bindings) = self
                .bind(false, &program.layout, hardware(*stage), &program.heap_slots, &program.constant_tables, pipeline.inner.table_spans())
                .map_err(|why| (E_NOTIMPL, format!("the {} program: {why}", stage.name())))?;
            if let Some(k) = binder::unresolved_image_slot(&bindings, &program.heap_slots) {
                let name = stage.name();
                return Err((
                    E_INVALIDARG,
                    format!("the {name} program reads images through root slot {k}, which names no shader-visible heap"),
                ));
            }
            b0s.push((*stage, user_data(&user, program.code.address())));
            let merged = shared.get_or_insert(bindings);
            for (k, (m, t)) in merged.tables.iter_mut().zip(bindings.tables).enumerate() {
                if *m == UNRESOLVED {
                    *m = t;
                } else if t != *m && program.constant_tables.iter().any(|c| c.entry as usize == k) {
                    let name = stage.name();
                    return Err((
                        E_NOTIMPL,
                        format!("the {name} program reads table entry {k} from other root constants than another stage does"),
                    ));
                }
            }
        }
        let Some(mut bindings) = shared else { return Err((E_INVALIDARG, "the pipeline has no stages".into())) };
        bindings.start_instance = start_instance;
        bindings.first_vertex = first_vertex;
        let (runs, views) = (runs.into_inner(), views.into_inner());
        for (entry, (run, ..)) in bindings.known_runs.iter_mut().zip(&runs) {
            *entry = *run;
        }
        for (entry, (view, ..)) in bindings.typed_views.iter_mut().zip(&views) {
            *entry = *view;
        }
        let root =
            graphics_root(&self.device.inner).map_err(|hr| (hr, "the host has no binding contract graphics root signature".to_string()))?;
        let mut r = self.lock();
        let Recording { current: Some(segment), allocator: Some(allocator), draw: state, known, words: checked, .. } = &mut *r else {
            return Ok(());
        };
        hold_words(checked, reads.into_inner(), &pipeline);
        bindings.vertex_buffers = state.vertex_buffers;
        let mut at = Vec::with_capacity(b0s.len());
        for (stage, b0) in &b0s {
            let [a] = allocator.inner.constants([b0]).map_err(|e| (e.code().0, "no upload memory for the root constants".to_string()))?;
            at.push((*stage, a));
        }
        let (b1, cpu) = allocator
            .inner
            .bindings(&bindings.dwords())
            .map_err(|e| (e.code().0, "no upload memory for the root constants".to_string()))?;
        known.extend(checks(cpu, runs, views));
        let bindless = &self.device.inner.bindless;
        let l = segment.list();
        let expanded = pipeline.inner.expanded;
        if !state.applied || state.applied_expansion != expanded {
            state.apply(l, expanded);
        }
        // SAFETY: a recording host list; every object it is given lives until the GPU is done with it (the device's,
        // the pipeline the title keeps, the constants until the allocator's reset).
        unsafe {
            l.SetDescriptorHeaps(&[Some(bindless.heap.clone()), Some(bindless.sampler_heap.clone())]);
            l.SetGraphicsRootSignature(&root);
            l.SetPipelineState(host);
            for (stage, a) in at {
                l.SetGraphicsRootConstantBufferView(user_data_param(stage), a);
            }
            l.SetGraphicsRootConstantBufferView(GRAPHICS_BINDINGS_PARAM, b1);
        }
        let kind = if mesh { super::call_times::Kind::Mesh } else { super::call_times::Kind::Draw };
        let call = super::call_times::Call::new(kind, stages.iter().map(|(_, p)| p.code.program));
        let gpu = &self.device.inner.gpu.device;
        allocator.inner.calls.lock().unwrap_or_else(|e| e.into_inner()).around(gpu, l, call, || {
            issue(l);
            super::call_times::Shape::Draw
        });
        allocator.inner.probes.lock().unwrap_or_else(|e| e.into_inner()).read(gpu, l, super::probe::What::Call(call));
        Ok(())
    }
}

/// The submit checks of the known runs `runs` and the typed views `views` a `b1` at CPU address `cpu` holds.
fn checks(cpu: usize, runs: Vec<(KnownRun, u64, u64)>, views: Vec<(TypedView, KnownRun, u64, u64)>) -> impl Iterator<Item = KnownCheck> {
    let runs = runs.into_iter().enumerate().map(move |(k, (run, base, bytes))| KnownCheck {
        at: cpu + 4 * (Bindings::KNOWN_RUNS_DWORD as usize + 4 * k),
        base,
        bytes,
        run,
        view: false,
    });
    let views = views.into_iter().enumerate().map(move |(k, (_, run, base, bytes))| KnownCheck {
        at: cpu + 4 * (Bindings::TYPED_VIEWS_DWORD as usize + 4 * k),
        base,
        bytes,
        run,
        view: true,
    });
    runs.chain(views)
}

/// The hardware stage whose user registers a graphics stage's program has.
fn hardware(stage: Stage) -> HwStage {
    match stage {
        Stage::Vertex => HwStage::Vs,
        Stage::Pixel => HwStage::Ps,
        Stage::Mesh => HwStage::Ms,
        Stage::Amplification => HwStage::Cs,
    }
}

/// `b0`: a program's user SGPRs, then its code's address.
fn user_data(user: &[u32; MAX_USER_SGPRS as usize], code: u64) -> [u32; CODE_ADDRESS_DWORD as usize + 2] {
    let mut b0 = [0; CODE_ADDRESS_DWORD as usize + 2];
    b0[..MAX_USER_SGPRS as usize].copy_from_slice(user);
    b0[CODE_ADDRESS_DWORD as usize..].copy_from_slice(&[code as u32, (code >> 32) as u32]);
    b0
}

/// The graphics list's fields the title's inlined code reads and writes, at +0x10 (the object is
/// 1384 bytes). The put buffer's limits stay zero, so every packet method comes to the table.
#[repr(C)]
pub struct ListFields {
    pub kind: u32,
    _pad: u32,
    pub put_current: u64,
    pub put_limit: u64,
    pub put_limit_draw: u64,
    pub put_limit_api: u64,
    pub put_unbiased_limit_api: u64,
    pub put_reserved: [u32; 64],
    pub cpu_state: u32,
    pub graphics_root_headers: [u32; 128],
    pub compute_root_headers: [u32; 128],
    pub pso_shadow: [u32; 8],
    _pad2: u32,
}

const _: () = {
    assert!(size_of::<ListFields>() == 1384 - 0x10);
    assert!(std::mem::offset_of!(ListFields, put_limit_draw) == 0x28 - 0x10);
    assert!(std::mem::offset_of!(ListFields, put_limit_api) == 0x30 - 0x10);
    assert!(std::mem::offset_of!(ListFields, cpu_state) == 0x140 - 0x10);
    assert!(std::mem::offset_of!(ListFields, compute_root_headers) == 0x344 - 0x10);
    assert!(std::mem::offset_of!(ListFields, pso_shadow) == 0x544 - 0x10);
};

impl ListFields {
    fn new(kind: Kind) -> ListFields {
        ListFields {
            kind: kind.console(),
            _pad: 0,
            put_current: 0,
            put_limit: 0,
            put_limit_draw: 0,
            put_limit_api: 0,
            put_unbiased_limit_api: 0,
            put_reserved: [0; 64],
            cpu_state: 0,
            graphics_root_headers: [0; 128],
            compute_root_headers: [0; 128],
            pso_shadow: [0; 8],
            _pad2: 0,
        }
    }
}

#[repr(C)]
pub struct GraphicsList {
    pub fields: ListFields,
    pub rec: Recorder,
}

/// The DMA list object is the header and its type (24 bytes); nothing is inlined against it.
#[repr(C)]
pub struct DmaList {
    pub kind: u32,
    _pad: u32,
    pub rec: Recorder,
}

impl GraphicsList {
    pub fn new(device: ComPtr<Device>, kind: Kind) -> GraphicsList {
        GraphicsList { fields: ListFields::new(kind), rec: Recorder::new(device, kind) }
    }
}

impl DmaList {
    pub fn new(device: ComPtr<Device>) -> DmaList {
        DmaList { kind: Kind::Dma.console(), _pad: 0, rec: Recorder::new(device, Kind::Dma) }
    }
}

/// The recorder behind a title's list pointer, of either class.
///
/// # Safety
/// `raw` is null or a live COM object.
pub unsafe fn recorder<'a>(raw: *mut c_void) -> Option<&'a Recorder> {
    // SAFETY: the caller's contract.
    unsafe { downcast::<GraphicsList>(raw).map(|l| &l.inner.rec).or_else(|| downcast::<DmaList>(raw).map(|l| &l.inner.rec)) }
}

/// What the methods both list classes share need from them.
pub trait List: Class {
    fn rec(&self) -> &Recorder;
}

impl List for GraphicsList {
    fn rec(&self) -> &Recorder {
        &self.rec
    }
}

impl List for DmaList {
    fn rec(&self) -> &Recorder {
        &self.rec
    }
}

fn rec<'a, T: List>(p: *mut Com<T>) -> &'a Recorder {
    // SAFETY: the table only reaches these functions through our lists of class `T`.
    unsafe { (*p).inner.rec() }
}

fn shared<T: List>() -> Vec<(&'static str, usize)> {
    vec![
        ("GetType", get_type::<T> as *const () as usize),
        ("Close", close::<T> as *const () as usize),
        ("Reset", reset::<T> as *const () as usize),
        ("KickoffX", kickoff::<T> as *const () as usize),
        ("SetMarker", set_marker::<T> as *const () as usize),
        ("BeginEvent", begin_event::<T> as *const () as usize),
        ("EndEvent", end_event::<T> as *const () as usize),
        ("InsertGpuMarker", insert_gpu_marker::<T> as *const () as usize),
        ("InsertTimingMarker", insert_timing_marker::<T> as *const () as usize),
    ]
}

impl Class for GraphicsList {
    const IFACE: Iface = Iface::GraphicsCommandList;

    fn edition(&self) -> Edition {
        self.rec.device.inner.edition
    }

    fn methods() -> Vec<(&'static str, usize)> {
        let mut m = shared::<GraphicsList>();
        m.push(("ResetX", reset_x as *const () as usize));
        m.extend(super::commands::graphics());
        m.extend(super::barrier::graphics());
        m.extend(super::arguments::graphics());
        m.extend(super::pipeline::graphics());
        m.extend(super::draw::graphics());
        m
    }

    fn parent(&self) -> Option<Unknown> {
        Some(self.rec.device.clone().into())
    }
}

impl Class for DmaList {
    const IFACE: Iface = Iface::DmaCommandList;

    fn edition(&self) -> Edition {
        self.rec.device.inner.edition
    }

    fn methods() -> Vec<(&'static str, usize)> {
        let mut m = shared::<DmaList>();
        m.extend(super::commands::dma());
        m
    }

    fn parent(&self) -> Option<Unknown> {
        Some(self.rec.device.clone().into())
    }
}

unsafe extern "system" fn get_type<T: List>(p: *mut Com<T>) -> u32 {
    rec(p).kind.console()
}

/// Sets `rate` on `l` when the host shades at variable rates (asked once per process); whether it
/// did. Without the additional rates, 2x4, 4x2 and 4x4 shade at 2x2; at tier 1 the combiners pass
/// the base rate through.
fn set_shading_rate(l: &ID3D12GraphicsCommandList, rate: &ShadingRate) -> bool {
    static CAPS: OnceLock<Option<D3D12_FEATURE_DATA_D3D12_OPTIONS6>> = OnceLock::new();
    let caps = CAPS.get_or_init(|| {
        let mut o = D3D12_FEATURE_DATA_D3D12_OPTIONS6::default();
        let mut device: Option<ID3D12Device> = None;
        // SAFETY: a valid list and out pointer.
        unsafe { l.GetDevice(&mut device) }.ok()?;
        // SAFETY: a valid device and the feature's own structure.
        unsafe { device?.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS6, (&raw mut o).cast(), size_of_val(&o) as u32) }.ok()?;
        (o.VariableShadingRateTier.0 >= D3D12_VARIABLE_SHADING_RATE_TIER_1.0).then_some(o)
    });
    let Some(caps) = caps else { return false };
    let Ok(l5) = l.cast::<ID3D12GraphicsCommandList5>() else { return false };
    let base = match rate.0 {
        D3D12_SHADING_RATE_2X4 | D3D12_SHADING_RATE_4X2 | D3D12_SHADING_RATE_4X4 if !caps.AdditionalShadingRatesSupported.as_bool() => {
            D3D12_SHADING_RATE_2X2
        }
        r => r,
    };
    let combiners = (caps.VariableShadingRateTier.0 >= D3D12_VARIABLE_SHADING_RATE_TIER_2.0).then_some(rate.1.as_ptr());
    // SAFETY: a recording host list and two combiners alive for the call.
    unsafe { l5.RSSetShadingRate(base, combiners) };
    true
}

unsafe extern "system" fn close<T: List>(p: *mut Com<T>) -> Hresult {
    #[allow(clippy::redundant_closure_call)]
    let hr: Hresult = (move || -> Hresult { rec(p).close() })();
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "command list::Close", || format!("p = {:?}", p))
}

/// `ResetX(allocator, initial pipeline, flags)`: `Reset`; the flags only spare syncs the console
/// would make on clears and copies.
unsafe extern "system" fn reset_x(p: *mut Com<GraphicsList>, allocator: *mut c_void, pipeline: *mut c_void, _flags: u32) -> Hresult {
    // SAFETY: Reset's arguments, passed on.
    unsafe { reset(p, allocator, pipeline) }
}

/// `Reset(allocator, initial pipeline)`; the pipeline, when there is one, must be the Core's.
unsafe extern "system" fn reset<T: List>(p: *mut Com<T>, allocator: *mut c_void, pipeline: *mut c_void) -> Hresult {
    #[allow(clippy::redundant_closure_call)]
    let hr: Hresult = (move || -> Hresult {
        // SAFETY: the title's pipeline pointer, or null.
        let Ok(pipeline) = (unsafe { initial_pipeline(pipeline) }) else { return E_INVALIDARG };
        // SAFETY: the title's allocator pointer.
        match unsafe { ComPtr::<Allocator>::from_title(allocator) } {
            Some(a) => rec(p).reset(a, pipeline),
            None => E_INVALIDARG,
        }
    })();
    // SAFETY: the title's inputs, read only to describe a failure.
    super::failures::failed(hr, "command list::Reset", || format!("p = {:?}, allocator = {:?}, pipeline = {:?}", p, allocator, pipeline))
}

/// A list's initial pipeline: none for null, `Err` for a pointer that isn't one of the Core's pipelines.
///
/// # Safety
/// `raw` is null or a live COM object.
pub unsafe fn initial_pipeline(raw: *mut c_void) -> Result<Option<ComPtr<PipelineState>>, ()> {
    if raw.is_null() {
        return Ok(None);
    }
    // SAFETY: the caller's contract.
    unsafe { ComPtr::<PipelineState>::from_title(raw) }.map(Some).ok_or(())
}

unsafe extern "system" fn kickoff<T: List>(p: *mut Com<T>) {
    rec(p).kickoff();
}

unsafe extern "system" fn set_marker<T: List>(p: *mut Com<T>, metadata: u32, data: *const c_void, size: u32) {
    // SAFETY: the title's PIX data of `size` bytes, passed on as is.
    rec(p).record(|l| unsafe { l.SetMarker(metadata, Some(data), size) });
}

unsafe extern "system" fn begin_event<T: List>(p: *mut Com<T>, metadata: u32, data: *const c_void, size: u32) {
    // SAFETY: as above.
    rec(p).record(|l| unsafe { l.BeginEvent(metadata, Some(data), size) });
}

unsafe extern "system" fn end_event<T: List>(p: *mut Com<T>) {
    // SAFETY: a recording host list.
    rec(p).record(|l| unsafe { l.EndEvent() });
}

/// The console's GPU and timing markers are for its own tools, never commands.
unsafe extern "system" fn insert_gpu_marker<T: List>(_: *mut Com<T>, _kind: u8, _data: *const c_void, _size: u32) {}

unsafe extern "system" fn insert_timing_marker<T: List>(_: *mut Com<T>, _kind: u8) {}

/// Says once per reason why a bind under `gpu.specialize_buffers` left a V#'s word 3 unread, so its program reads it
/// as it runs.
fn say_unread(why: String) {
    static SAID: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if said.len() < 16 && said.insert(why.clone()) {
        eprintln!("xsemu-core: d3d12_xs: gpu.specialize_buffers: a bind reads a V#'s word 3 as the program runs: {why}");
    }
}

/// Holds a bind's volatile-table reads `words` for the list's submits, with the pipeline built for them.
fn hold_words(held: &mut HashMap<(WordCheck, usize), ComPtr<PipelineState>>, words: Vec<WordCheck>, pipeline: &ComPtr<PipelineState>) {
    for check in words {
        held.entry((check, pipeline.as_raw() as usize)).or_insert_with(|| pipeline.clone());
    }
}
