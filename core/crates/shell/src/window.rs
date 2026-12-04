//! The Core's window. With a host HWND (the launcher's in-game view) it's a child of it,
//! letterboxed to 16:9 and following the host's size; without one, a top-level window for testing.
//! The window thread only pumps messages and forwards them as [`Event`]s.

use std::sync::mpsc::{Receiver, Sender, TryIter, channel};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::HBRUSH;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{SetFocus, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};
use xsemu_telemetry::thread::{self, Role};

use crate::letterbox;

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Resized { width: u32, height: u32 },
    Key { vk: u32, down: bool },
    Char(char),
    PointerMoved { x: f32, y: f32 },
    PointerLeft,
    Button { primary: bool, down: bool },
    Wheel { lines: f32 },
    FocusLost,
    Closed,
}

const WM_APP_FOCUS: u32 = WM_APP + 1;
const WM_MOUSELEAVE: u32 = 0x02a3;
const FOLLOW_TIMER: usize = 1;
const ASPECT: f64 = 16.0 / 9.0;
/// The size a window of its own is made with, frame included, and a child's host is taken to have
/// while it has none.
const SIZE: (i32, i32) = (1280, 720);

struct State {
    tx: Sender<Event>,
    parent: Option<HWND>,
    tracking: bool,
    placed: (i32, i32, i32, i32),
}

pub struct Window {
    hwnd: isize,
    events: Receiver<Event>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Window {
    /// A child of `parent`, the launcher's view, or a top-level window of its own, made maximized
    /// when `maximized` says so (a creation style only: nothing shows, raises or focuses it).
    pub fn open(parent: Option<isize>, title: &str, maximized: bool) -> std::io::Result<Window> {
        let (tx, events) = channel();
        let (hwnd_tx, hwnd_rx) = channel();
        let title = title.to_owned();
        let thread =
            thread::spawn("shell/window", Role::Window, move || run(parent.map(|p| HWND(p as *mut _)), &title, maximized, tx, hwnd_tx))?;
        let hwnd = hwnd_rx.recv().map_err(|_| std::io::Error::other("the window thread ended before making a window"))?;
        let hwnd = hwnd.ok_or_else(|| std::io::Error::other("CreateWindowExW failed"))?;
        Ok(Window { hwnd, events, thread: Some(thread) })
    }

    pub fn hwnd(&self) -> HWND {
        HWND(self.hwnd as *mut _)
    }

    pub fn raw(&self) -> isize {
        self.hwnd
    }

    pub fn events(&self) -> TryIter<'_, Event> {
        self.events.try_iter()
    }

    /// Its client area, or [`SIZE`] while it has none (started minimized); the window's first
    /// `Resized` corrects it.
    pub fn client_size(&self) -> (u32, u32) {
        let mut r = RECT::default();
        // SAFETY: GetClientRect may be called from any thread.
        let _ = unsafe { GetClientRect(self.hwnd(), &mut r) };
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        if w > 0 && h > 0 { (w as u32, h as u32) } else { (SIZE.0 as u32, SIZE.1 as u32) }
    }

    /// Asks the window thread to take keyboard focus (the launcher's `focus` command).
    pub fn focus(&self) {
        // SAFETY: posting to our own window is thread-safe.
        let _ = unsafe { PostMessageW(Some(self.hwnd()), WM_APP_FOCUS, WPARAM(0), LPARAM(0)) };
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: posting to our own window is thread-safe.
        let _ = unsafe { PostMessageW(Some(self.hwnd()), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run(parent: Option<HWND>, title: &str, maximized: bool, tx: Sender<Event>, hwnd_tx: Sender<Option<isize>>) {
    // SAFETY: registering a class and creating a window on this thread, then pumping its messages.
    unsafe {
        let instance = GetModuleHandleW(None).unwrap_or_default();
        let class = w!("XSEmuCoreWindow");
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(proc_),
            hInstance: instance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: HBRUSH::default(),
            lpszClassName: class,
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let state = Box::into_raw(Box::new(State { tx, parent, tracking: false, placed: (0, 0, 0, 0) }));
        let title: Vec<u16> = title.encode_utf16().chain(Some(0)).collect();
        let (style, x, y, w, h) = match parent {
            Some(p) => {
                let mut r = RECT::default();
                let _ = GetClientRect(p, &mut r);
                let (pw, ph) = if r.right > r.left && r.bottom > r.top { (r.right - r.left, r.bottom - r.top) } else { SIZE };
                let (x, y, w, h) = letterbox(pw, ph, ASPECT);
                (WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS | WS_CLIPCHILDREN, x, y, w.max(1), h.max(1))
            }
            None => {
                let style = WS_OVERLAPPEDWINDOW | WS_VISIBLE | if maximized { WS_MAXIMIZE } else { WINDOW_STYLE(0) };
                (style, CW_USEDEFAULT, CW_USEDEFAULT, SIZE.0, SIZE.1)
            }
        };
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            PCWSTR(title.as_ptr()),
            style,
            x,
            y,
            w,
            h,
            parent,
            None,
            Some(instance.into()),
            Some(state.cast()),
        );
        let Ok(hwnd) = hwnd else {
            drop(Box::from_raw(state));
            let _ = hwnd_tx.send(None);
            return;
        };
        if parent.is_some() {
            SetTimer(Some(hwnd), FOLLOW_TIMER, 33, None);
        }
        let _ = hwnd_tx.send(Some(hwnd.0 as isize));
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        drop(Box::from_raw(state));
    }
}

fn low(l: LPARAM) -> i32 {
    i32::from((l.0 & 0xffff) as u16 as i16)
}

fn high(l: LPARAM) -> i32 {
    i32::from(((l.0 >> 16) & 0xffff) as u16 as i16)
}

unsafe extern "system" fn proc_(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: Win32 window procedure contract; the state pointer is set at WM_NCCREATE from the
    // creation parameter and lives until the message loop ends.
    unsafe {
        if msg == WM_NCCREATE {
            let cs = &*(lparam.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }
        let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State;
        let Some(s) = state.as_mut() else { return DefWindowProcW(hwnd, msg, wparam, lparam) };
        let send = |e: Event| {
            let _ = s.tx.send(e);
        };
        match msg {
            // Minimized, the window keeps the size it had, so the title keeps drawing (and grabs
            // keep taking) whole frames.
            WM_SIZE if wparam.0 as u32 != SIZE_MINIMIZED && low(lparam) > 0 && high(lparam) > 0 => {
                send(Event::Resized { width: low(lparam) as u32, height: high(lparam) as u32 })
            }
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                send(Event::Key { vk: wparam.0 as u32, down: true });
                return LRESULT(0);
            }
            WM_KEYUP | WM_SYSKEYUP => {
                send(Event::Key { vk: wparam.0 as u32, down: false });
                return LRESULT(0);
            }
            WM_CHAR => {
                if let Some(c) = char::from_u32(wparam.0 as u32) {
                    send(Event::Char(c));
                }
            }
            WM_MOUSEMOVE => {
                if !s.tracking {
                    let mut t = TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    s.tracking = TrackMouseEvent(&mut t).is_ok();
                }
                send(Event::PointerMoved { x: low(lparam) as f32, y: high(lparam) as f32 });
            }
            WM_MOUSELEAVE => {
                s.tracking = false;
                send(Event::PointerLeft);
            }
            WM_LBUTTONDOWN | WM_RBUTTONDOWN => {
                let _ = SetFocus(Some(hwnd));
                send(Event::Button { primary: msg == WM_LBUTTONDOWN, down: true });
            }
            WM_LBUTTONUP | WM_RBUTTONUP => send(Event::Button { primary: msg == WM_LBUTTONUP, down: false }),
            WM_MOUSEWHEEL => send(Event::Wheel { lines: f32::from(((wparam.0 >> 16) & 0xffff) as u16 as i16) / 120.0 }),
            WM_KILLFOCUS => send(Event::FocusLost),
            WM_APP_FOCUS => {
                let _ = SetFocus(Some(hwnd));
            }
            WM_TIMER if wparam.0 == FOLLOW_TIMER => follow(hwnd, s),
            WM_ERASEBKGND => return LRESULT(1),
            WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
                return LRESULT(0);
            }
            // Also how a child hears its host went: the host's destruction destroys it, with no
            // WM_CLOSE first.
            WM_DESTROY => {
                send(Event::Closed);
                PostQuitMessage(0);
                return LRESULT(0);
            }
            _ => {}
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

/// Keeps the child at the largest centred 16:9 rectangle of the host, and ends when the host goes.
fn follow(hwnd: HWND, s: &mut State) {
    let Some(parent) = s.parent else { return };
    // SAFETY: plain queries and moves of our own child window.
    unsafe {
        if !IsWindow(Some(parent)).as_bool() {
            let _ = s.tx.send(Event::Closed);
            let _ = DestroyWindow(hwnd);
            return;
        }
        let mut r = RECT::default();
        let _ = GetClientRect(parent, &mut r);
        if r.right <= r.left || r.bottom <= r.top {
            // A host with no client area (collapsed to nothing) leaves the window where it is.
            return;
        }
        let placed = letterbox(r.right - r.left, r.bottom - r.top, ASPECT);
        if placed != s.placed {
            s.placed = placed;
            let (x, y, w, h) = placed;
            let _ = SetWindowPos(hwnd, None, x, y, w.max(1), h.max(1), SWP_NOZORDER | SWP_NOACTIVATE);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use windows::Win32::System::Threading::GetCurrentThreadId;

    use super::*;

    /// A host window on a thread of its own that pumps its messages, as the launcher's view does:
    /// its handle, and the thread to end with `end`.
    fn host() -> (isize, u32, std::thread::JoinHandle<()>) {
        let (tx, rx) = channel();
        let pump = std::thread::spawn(move || {
            // SAFETY: a hidden window of a system class on this thread, then its message loop.
            unsafe {
                let h = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("STATIC"),
                    w!("host"),
                    WS_OVERLAPPEDWINDOW,
                    0,
                    0,
                    800,
                    450,
                    None,
                    None,
                    None,
                    None,
                )
                .expect("a host window");
                let _ = tx.send((h.0 as isize, GetCurrentThreadId()));
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    DispatchMessageW(&msg);
                }
            }
        });
        let (h, thread) = rx.recv().unwrap();
        (h, thread, pump)
    }

    fn end(thread: u32, pump: std::thread::JoinHandle<()>) {
        // SAFETY: ends the host's message loop.
        let _ = unsafe { PostThreadMessageW(thread, WM_QUIT, WPARAM(0), LPARAM(0)) };
        pump.join().unwrap();
    }

    #[test]
    fn with_a_host_the_window_is_its_child_and_never_top_level() {
        let (parent, thread, pump) = host();
        let window = Window::open(Some(parent), "XSEmu Core", true).unwrap();
        // SAFETY: queries of the windows just made.
        unsafe {
            assert_eq!(GetParent(window.hwnd()).map(|p| p.0 as isize), Ok(parent));
            assert_eq!(GetAncestor(window.hwnd(), GA_ROOT).0 as isize, parent, "its top-level window is the host's");
            assert_ne!(GetWindowLongPtrW(window.hwnd(), GWL_STYLE) as u32 & WS_CHILD.0, 0);
        }
        drop(window);
        end(thread, pump);
    }

    #[test]
    fn the_window_closes_when_its_host_goes() {
        let (parent, thread, pump) = host();
        let window = Window::open(Some(parent), "XSEmu Core", true).unwrap();
        // SAFETY: asks the host's thread to close it; a static control's default handling destroys it.
        let _ = unsafe { PostMessageW(Some(HWND(parent as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut closed = false;
        while !closed && Instant::now() < deadline {
            closed = window.events().any(|e| e == Event::Closed);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(closed, "the Core stops when the launcher's view is gone");
        drop(window);
        end(thread, pump);
    }

    #[test]
    fn without_a_host_the_window_is_top_level() {
        let window = Window::open(None, "XSEmu Core", false).unwrap();
        // SAFETY: queries of the window just made.
        unsafe {
            assert!(GetParent(window.hwnd()).is_err());
            assert_eq!(GetAncestor(window.hwnd(), GA_ROOT), window.hwnd());
            assert!(!IsZoomed(window.hwnd()).as_bool());
        }
    }

    #[test]
    fn a_top_level_window_can_be_made_maximized() {
        let window = Window::open(None, "XSEmu Core", true).unwrap();
        // SAFETY: a query of the window just made.
        assert!(unsafe { IsZoomed(window.hwnd()) }.as_bool(), "made with WS_MAXIMIZE");
    }
}
