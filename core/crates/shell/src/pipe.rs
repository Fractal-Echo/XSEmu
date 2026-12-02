//! The client end of the launcher's control pipe (`\\.\pipe\<name>`). Overlapped I/O, so the
//! reader thread's pending read never blocks a write from the present thread.

use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};

use windows::Win32::Foundation::{CloseHandle, ERROR_IO_PENDING, ERROR_PIPE_BUSY, GENERIC_READ, GENERIC_WRITE, HANDLE};
use windows::Win32::Storage::FileSystem::{CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_NONE, OPEN_EXISTING, ReadFile, WriteFile};
use windows::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::WaitNamedPipeW;
use windows::Win32::System::Threading::CreateEventW;
use windows::core::HSTRING;
use xsemu_telemetry::thread::{self, Role};

struct Handle(HANDLE);

// SAFETY: a pipe handle may be used from any thread; overlapped operations each have their own
// OVERLAPPED and event.
unsafe impl Send for Handle {}
// SAFETY: as above.
unsafe impl Sync for Handle {}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: owned handle, closed once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

pub struct Pipe {
    handle: Arc<Handle>,
    write: Mutex<Handle>,
    lines: Receiver<String>,
}

impl Pipe {
    /// Connects, waiting up to 5 s while the server is busy, and starts the reader thread.
    pub fn connect(name: &str) -> windows::core::Result<Pipe> {
        let path = HSTRING::from(format!(r"\\.\pipe\{name}"));
        let handle = loop {
            // SAFETY: plain open of a named pipe by path.
            match unsafe {
                CreateFileW(&path, (GENERIC_READ | GENERIC_WRITE).0, FILE_SHARE_NONE, None, OPEN_EXISTING, FILE_FLAG_OVERLAPPED, None)
            } {
                Ok(h) => break h,
                Err(e) if e.code() == ERROR_PIPE_BUSY.to_hresult() => {
                    // SAFETY: plain wait on a pipe name.
                    unsafe { WaitNamedPipeW(&path, 5000) }.ok()?;
                }
                Err(e) => return Err(e),
            }
        };
        let handle = Arc::new(Handle(handle));
        // SAFETY: an auto-reset event for writes.
        let write = Handle(unsafe { CreateEventW(None, true, false, None)? });
        let (tx, lines) = channel();
        let reader = handle.clone();
        thread::spawn("shell/pipe", Role::Io, move || read_lines(&reader, &tx))
            .map_err(|_| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
        Ok(Pipe { handle, write: Mutex::new(write), lines })
    }

    pub(crate) fn raw(&self) -> HANDLE {
        self.handle.0
    }

    /// The lines received since the last call, or `None` once the launcher closed the pipe.
    pub fn received(&self) -> Option<Vec<String>> {
        let mut out = Vec::new();
        loop {
            match self.lines.try_recv() {
                Ok(l) => out.push(l),
                Err(std::sync::mpsc::TryRecvError::Empty) => return Some(out),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => return if out.is_empty() { None } else { Some(out) },
            }
        }
    }

    /// Writes one line (it already ends in \n). A failed write means the launcher is gone; the
    /// reader notices too, so the error is only reported.
    pub fn send(&self, line: &str) -> bool {
        let event = self.write.lock().unwrap_or_else(|e| e.into_inner());
        let mut ov = OVERLAPPED { hEvent: event.0, ..Default::default() };
        let mut written = 0u32;
        // SAFETY: the buffer and OVERLAPPED outlive the operation, which is waited for below.
        unsafe {
            match WriteFile(self.handle.0, Some(line.as_bytes()), None, Some(&mut ov)) {
                Ok(()) => {}
                Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {}
                Err(_) => return false,
            }
            GetOverlappedResult(self.handle.0, &ov, &mut written, true).is_ok() && written as usize == line.len()
        }
    }
}

fn read_lines(pipe: &Handle, tx: &Sender<String>) {
    // SAFETY: a manual-reset event owned by this thread.
    let Ok(event) = (unsafe { CreateEventW(None, true, false, None) }) else { return };
    let event = Handle(event);
    let mut buf = vec![0u8; 4096];
    let mut pending: Vec<u8> = Vec::new();
    loop {
        let mut ov = OVERLAPPED { hEvent: event.0, ..Default::default() };
        let mut read = 0u32;
        // SAFETY: the buffer and OVERLAPPED outlive the operation, which is waited for below.
        let ok = unsafe {
            match ReadFile(pipe.0, Some(&mut buf), None, Some(&mut ov)) {
                Ok(()) => true,
                Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => true,
                Err(_) => false,
            }
        } && unsafe { GetOverlappedResult(pipe.0, &ov, &mut read, true) }.is_ok();
        if !ok || read == 0 {
            return;
        }
        pending.extend_from_slice(&buf[..read as usize]);
        while let Some(end) = pending.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = pending.drain(..=end).collect();
            let text = String::from_utf8_lossy(&line).trim().to_owned();
            if !text.is_empty() && tx.send(text).is_err() {
                return;
            }
        }
    }
}
