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
    /// A handle to the thread with every access while it is registered (Windows; 0 elsewhere),
    /// for the crash handler to read where the thread is.
    pub handle: u64,
}

static REGISTRY: Mutex<Vec<Named>> = Mutex::new(Vec::new());

fn registry() -> std::sync::MutexGuard<'static, Vec<Named>> {
    REGISTRY.lock().unwrap_or_else(|e| e.into_inner())
}

/// Registers the calling thread until the guard drops.
pub fn register_current(name: &str, role: Role) -> Registration {
    let tid = crate::sys::current_tid();
    let handle = crate::sys::current_thread();
    let mut r = registry();
    r.retain(|n| {
        if n.tid == tid {
            crate::sys::close_thread(n.handle);
        }
        n.tid != tid
    });
    r.push(Named { tid, name: name.to_owned(), role, handle });
    Registration { tid, _not_send: std::marker::PhantomData }
}

pub struct Registration {
    tid: u64,
    _not_send: std::marker::PhantomData<*const ()>,
}

impl Drop for Registration {
    fn drop(&mut self) {
        let tid = self.tid;
        registry().retain(|n| {
            if n.tid == tid {
                crate::sys::close_thread(n.handle);
            }
            n.tid != tid
        });
    }
}

pub fn registered() -> Vec<Named> {
    registry().clone()
}

/// The registered threads, without waiting for the registry's lock: `None` while it is held.
pub fn try_registered() -> Option<Vec<Named>> {
    REGISTRY.try_lock().ok().map(|r| r.clone())
}

/// The calling thread's registered name, without waiting for the registry's lock: the crash
/// handler asks while the crashed thread may be holding it.
pub fn current_name() -> Option<String> {
    let tid = crate::sys::current_tid();
    let r = REGISTRY.try_lock().ok()?;
    r.iter().find(|n| n.tid == tid).map(|n| n.name.clone())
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
}
