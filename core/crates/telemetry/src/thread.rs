//! Every host thread the Core starts has a name and a role. Spawning through [`spawn`] sets the OS
//! thread description (std does that on Windows), so debuggers, PIX and the overlay agree.

use std::sync::Mutex;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Role {
    Main,
    Title,
    GpuRecord,
    GpuSubmit,
    GpuComplete,
    Present,
    ShaderCompile,
    Audio,
    Io,
    Window,
    Telemetry,
    Harness,
    /// A thread the Core didn't start: the driver's, the runtime's, a thread pool's.
    Other,
}

impl Role {
    pub fn label(self) -> &'static str {
        match self {
            Role::Main => "main",
            Role::Title => "title",
            Role::GpuRecord => "gpu.record",
            Role::GpuSubmit => "gpu.submit",
            Role::GpuComplete => "gpu.complete",
            Role::Present => "present",
            Role::ShaderCompile => "shader.compile",
            Role::Audio => "audio",
            Role::Io => "io",
            Role::Window => "window",
            Role::Telemetry => "telemetry",
            Role::Harness => "harness",
            Role::Other => "other",
        }
    }

    /// The threads a frame waits on: the title's, and the Core's that record, submit and present its
    /// work. The rest (compiles, audio, storage, telemetry, the window, the host's) run beside the
    /// frames, so the verdict lists them apart.
    pub fn is_frame_path(self) -> bool {
        matches!(self, Role::Main | Role::Title | Role::Harness | Role::GpuRecord | Role::GpuSubmit | Role::GpuComplete | Role::Present)
    }

    /// Title threads (and the harness's stand-ins for them) against the Core's own: the verdict
    /// treats a busy title thread and a busy Core thread as different problems.
    pub fn is_title(self) -> bool {
        matches!(self, Role::Title | Role::Harness)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Named {
    pub tid: u64,
    pub name: String,
    pub role: Role,
    /// What the thread runs, where its OS start address is the Core's own (a title thread's
    /// routine); 0 otherwise.
    pub start: u64,
}

/// A registered thread and a handle to it with every access (Windows; 0 elsewhere), which its
/// registration owns.
struct Entry {
    named: Named,
    handle: u64,
}

static REGISTRY: Mutex<Vec<Entry>> = Mutex::new(Vec::new());

fn registry() -> std::sync::MutexGuard<'static, Vec<Entry>> {
    REGISTRY.lock().unwrap_or_else(|e| e.into_inner())
}

/// Registers the calling thread until the guard drops.
pub fn register_current(name: &str, role: Role) -> Registration {
    register_current_running(name, role, 0)
}

/// [`register_current`] for a thread whose OS start address is the Core's own: `start` is what it
/// runs (a title thread's routine), which names it while it has no name of its own.
pub fn register_current_running(name: &str, role: Role, start: u64) -> Registration {
    let tid = crate::sys::current_tid();
    let handle = crate::sys::current_thread();
    let mut r = registry();
    forget(&mut r, tid);
    r.push(Entry { named: Named { tid, name: name.to_owned(), role, start }, handle });
    Registration { tid, _not_send: std::marker::PhantomData }
}

/// Every thread of the process with a handle of its own to it, taken on the thread itself as it
/// starts (the platform's thread-start hook in `sys`), whoever started it: a confined process can't
/// open its threads by id, so this is how the sampler reads the title's and the PC runtime's.
#[cfg(windows)]
static STARTED: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());

#[cfg(windows)]
fn started() -> std::sync::MutexGuard<'static, Vec<(u64, u64)>> {
    STARTED.lock().unwrap_or_else(|e| e.into_inner())
}

/// The calling thread starts: keeps a handle to it until it ends.
#[cfg(windows)]
pub(crate) fn thread_started() {
    let tid = crate::sys::current_tid();
    let handle = crate::sys::current_thread();
    let mut s = started();
    drop_started(&mut s, tid);
    s.push((tid, handle));
}

/// The calling thread ends.
#[cfg(windows)]
pub(crate) fn thread_ended() {
    let tid = crate::sys::current_tid();
    drop_started(&mut started(), tid);
}

#[cfg(windows)]
fn drop_started(s: &mut Vec<(u64, u64)>, tid: u64) {
    s.retain(|&(t, handle)| {
        if t == tid {
            crate::sys::close_thread(handle);
        }
        t != tid
    });
}

/// The threads with a handle from their start or their registration: every thread of the process
/// that started after the executable loaded. Once the process is confined, a Toolhelp snapshot no
/// longer lists them.
#[cfg(windows)]
pub(crate) fn known_tids() -> Vec<u64> {
    let mut tids: Vec<u64> = started().iter().map(|s| s.0).collect();
    tids.extend(registry().iter().map(|e| e.named.tid));
    tids
}

/// A handle of the caller's own to the thread `tid`, with every access, from its registration or
/// from its start; 0 if neither has one.
#[cfg(windows)]
pub(crate) fn handle_of(tid: u64) -> u64 {
    if let Some(e) = registry().iter().find(|e| e.named.tid == tid && e.handle != 0) {
        return crate::sys::duplicate_thread(e.handle);
    }
    started().iter().find(|s| s.0 == tid).map_or(0, |s| crate::sys::duplicate_thread(s.1))
}

/// Names addresses in title code, which no host module holds; the kernel installs it.
static PLACES: std::sync::OnceLock<fn(u64) -> Option<String>> = std::sync::OnceLock::new();

pub fn name_places(f: fn(u64) -> Option<String>) {
    let _ = PLACES.set(f);
}

/// Where the code at `at` is: `module+0xoffset` in a title image or a host module, else the
/// address.
pub(crate) fn place(at: u64) -> String {
    PLACES.get().and_then(|f| f(at)).or_else(|| crate::sys::module_at(at)).unwrap_or_else(|| format!("{at:#x}"))
}

pub struct Registration {
    tid: u64,
    _not_send: std::marker::PhantomData<*const ()>,
}

impl Drop for Registration {
    fn drop(&mut self) {
        forget(&mut registry(), self.tid);
    }
}

fn forget(r: &mut Vec<Entry>, tid: u64) {
    r.retain(|e| {
        if e.named.tid == tid {
            crate::sys::close_thread(e.handle);
        }
        e.named.tid != tid
    });
}

pub fn registered() -> Vec<Named> {
    registry().iter().map(|e| e.named.clone()).collect()
}

/// A registered thread with a handle of its own to it, open until this drops, so the thread can
/// be read even if it ends meanwhile.
pub struct Held {
    pub named: Named,
    handle: u64,
}

impl Held {
    /// A handle to the thread with every access (Windows; 0 elsewhere, or where duplicating it
    /// failed).
    pub fn handle(&self) -> u64 {
        self.handle
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        crate::sys::close_thread(self.handle);
    }
}

/// The registered threads with handles of their own, without waiting for the registry's lock
/// (the crash handler asks): `None` while it is held.
pub fn try_held() -> Option<Vec<Held>> {
    let r = REGISTRY.try_lock().ok()?;
    Some(r.iter().map(|e| Held { named: e.named.clone(), handle: crate::sys::duplicate_thread(e.handle) }).collect())
}

/// The calling thread's registered name, without waiting for the registry's lock: the crash
/// handler asks while the crashed thread may be holding it.
pub fn current_name() -> Option<String> {
    let tid = crate::sys::current_tid();
    let r = REGISTRY.try_lock().ok()?;
    r.iter().find(|e| e.named.tid == tid).map(|e| e.named.name.clone())
}

pub fn spawn<F, T>(name: &str, role: Role, f: F) -> std::io::Result<std::thread::JoinHandle<T>>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    spawn_with_stack(name, role, None, f)
}

/// [`spawn`] with a stack of `stack` bytes, as a title's main thread asks in its image.
pub fn spawn_with_stack<F, T>(name: &str, role: Role, stack: Option<usize>, f: F) -> std::io::Result<std::thread::JoinHandle<T>>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let owned = name.to_owned();
    let builder = std::thread::Builder::new().name(owned.clone());
    let builder = match stack {
        Some(bytes) => builder.stack_size(bytes),
        None => builder,
    };
    builder.spawn(move || {
        let _registration = register_current(&owned, role);
        f()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_current_thread_knows_its_registered_name() {
        let lookup = || {
            (0..10_000).find_map(|_| {
                let name = current_name();
                if name.is_none() {
                    std::thread::yield_now();
                }
                name
            })
        };
        let h = spawn("test/current-name", Role::Io, lookup).unwrap();
        assert_eq!(h.join().unwrap().as_deref(), Some("test/current-name"));
    }

    #[test]
    fn a_spawned_thread_is_registered_while_it_runs() {
        let (tx, rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let h = spawn("test/registry", Role::Io, move || {
            tx.send(crate::sys::current_tid()).unwrap();
            done_rx.recv().unwrap();
        })
        .unwrap();
        let tid = rx.recv().unwrap();
        let seen = registered().into_iter().find(|n| n.tid == tid).unwrap();
        assert_eq!(seen.name, "test/registry");
        assert_eq!(seen.role, Role::Io);
        done_tx.send(()).unwrap();
        h.join().unwrap();
        assert!(registered().iter().all(|n| n.tid != tid));
    }

    #[test]
    fn a_registered_thread_can_be_read_by_its_handle() {
        let (tx, rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let h = std::thread::spawn(move || {
            let _r = register_current_running("test/running", Role::Title, 0x1234);
            tx.send(crate::sys::current_tid()).unwrap();
            done_rx.recv().unwrap();
        });
        let tid = rx.recv().unwrap();
        let seen = registered().into_iter().find(|n| n.tid == tid).unwrap();
        assert_eq!((seen.role, seen.start), (Role::Title, 0x1234));
        #[cfg(windows)]
        {
            let handle = handle_of(tid);
            assert_ne!(handle, 0);
            crate::sys::close_thread(handle);
        }
        done_tx.send(()).unwrap();
        h.join().unwrap();
    }
}
