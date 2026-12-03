//! The title's windows. A console title makes a window (`RegisterClassEx`, `CreateWindowEx`,
//! `ShowWindow`) and pumps its messages, but on a console that window is the screen: it never sits
//! beside other windows, and nothing it does moves it, sizes it or takes focus from anyone. The Core
//! draws the title's frames in its own window (the launcher's child, or a window of its own for a
//! direct `run`), so every top-level window a title makes is virtualised here:
//!
//! - It is a real window of the host's, made on the title's thread, so its messages pump and anything
//!   that takes its handle works, but it is never shown: no frame, kept off the taskbar and Alt+Tab,
//!   never activated, at the console's output size ([`OUTPUT`]) so its client area is the screen's.
//! - Showing it is the Core's: `ShowWindow`, `SetWindowPos` and `IsWindowVisible` keep a
//!   visibility of their own for it, and the title gets `WM_SHOWWINDOW` when it changes. Moving,
//!   sizing, raising and focusing it change nothing, as on a console; its DPI is 96.
//! - Keys typed into the Core's window reach it as `WM_KEYDOWN`, `WM_KEYUP` and `WM_CHAR`
//!   (`forward_key`, `forward_char`); the characters are the Core's window's, so the title's own
//!   `TranslateMessage` makes none from the forwarded keys, and every key it was told is down is
//!   released when the Core's window loses focus (`release_keys`).
//!
//! A child window or a message-only window is the title's own business and passes to the host
//! untouched. The rules are plain values here, tested on every host; the functions are Windows'.

use std::sync::Mutex;

/// The console's output, the size a title's window has: the 1080p mode the GPU module's
/// `IDXGIOutput` reports.
pub const OUTPUT: (i32, i32) = (1920, 1080);
/// The DPI a title's window reports.
pub const DPI: u32 = 96;

pub const WS_POPUP: u32 = 0x8000_0000;
pub const WS_CHILD: u32 = 0x4000_0000;
pub const WS_MINIMIZE: u32 = 0x2000_0000;
pub const WS_VISIBLE: u32 = 0x1000_0000;
pub const WS_MAXIMIZE: u32 = 0x0100_0000;
/// The caption, border, sizing frame, system menu and its boxes: everything that makes a frame.
pub const WS_FRAME: u32 = 0x00c0_0000 | 0x0004_0000 | 0x0008_0000 | 0x0002_0000 | 0x0001_0000;
pub const WS_EX_DLGMODALFRAME: u32 = 0x0000_0001;
pub const WS_EX_TOPMOST: u32 = 0x0000_0008;
pub const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
pub const WS_EX_WINDOWEDGE: u32 = 0x0000_0100;
pub const WS_EX_CLIENTEDGE: u32 = 0x0000_0200;
pub const WS_EX_STATICEDGE: u32 = 0x0002_0000;
pub const WS_EX_APPWINDOW: u32 = 0x0004_0000;
pub const WS_EX_NOACTIVATE: u32 = 0x0800_0000;
/// The parent that makes a message-only window.
pub const HWND_MESSAGE: isize = -3;
pub const GWL_STYLE: i32 = -16;
pub const GWL_EXSTYLE: i32 = -20;
pub const SWP_NOSIZE: u32 = 0x0001;
pub const SWP_NOMOVE: u32 = 0x0002;
pub const SWP_NOZORDER: u32 = 0x0004;
pub const SWP_NOACTIVATE: u32 = 0x0010;
pub const SWP_SHOWWINDOW: u32 = 0x0040;
pub const SWP_HIDEWINDOW: u32 = 0x0080;
pub const SWP_NOOWNERZORDER: u32 = 0x0200;
pub const SW_HIDE: i32 = 0;

/// Whether a window made with `style` under `parent` (0 for none) would be top-level, and so is
/// virtualised: not a child, not message-only. An owned window (a parent without `WS_CHILD`) is
/// top-level too.
pub fn is_top_level(style: u32, parent: isize) -> bool {
    style & WS_CHILD == 0 && parent != HWND_MESSAGE
}

/// A virtualised window's style: the title's, with no frame, never visible, minimized or maximized.
pub fn hidden_style(style: u32) -> u32 {
    (style & !(WS_FRAME | WS_VISIBLE | WS_MINIMIZE | WS_MAXIMIZE)) | WS_POPUP
}

/// A virtualised window's extended style: no edges, never topmost or on the taskbar, never activated.
pub fn hidden_ex_style(ex_style: u32) -> u32 {
    (ex_style & !(WS_EX_DLGMODALFRAME | WS_EX_WINDOWEDGE | WS_EX_CLIENTEDGE | WS_EX_STATICEDGE | WS_EX_TOPMOST | WS_EX_APPWINDOW))
        | WS_EX_TOOLWINDOW
        | WS_EX_NOACTIVATE
}

/// `SetWindowLong(Ptr)` on a virtualised window: the value the host gets for `index`.
pub fn kept_long(index: i32, value: isize) -> isize {
    match index {
        GWL_STYLE => hidden_style(value as u32) as isize,
        GWL_EXSTYLE => hidden_ex_style(value as u32) as isize,
        _ => value,
    }
}

/// `SetWindowPos` on a virtualised window: the flags the host gets (the window stays where and as
/// big as it is, in its place in the z-order, inactive and hidden), and the visibility asked for.
pub fn kept_in_place(flags: u32) -> (u32, Option<bool>) {
    let show = if flags & SWP_HIDEWINDOW != 0 {
        Some(false)
    } else if flags & SWP_SHOWWINDOW != 0 {
        Some(true)
    } else {
        None
    };
    let flags = (flags & !(SWP_SHOWWINDOW | SWP_HIDEWINDOW)) | SWP_NOSIZE | SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER;
    (flags, show)
}

/// Whether `ShowWindow(command)` leaves a window visible: every command but `SW_HIDE` does.
pub fn shows(command: i32) -> bool {
    command != SW_HIDE
}

/// The `lParam` of a forwarded `WM_KEYDOWN` or `WM_KEYUP`: one repeat, the key's scan code with
/// the extended-key bit for an `0xE0` prefix (`scan` as the layout's extended form gives it), the
/// previous-state bit for a release or an auto-repeat, and the transition bit for a release.
pub fn key_lparam(scan: u32, down: bool, repeat: bool) -> isize {
    let extended = if scan & 0xff00 == 0xe000 { 1u32 << 24 } else { 0 };
    let previous = if !down || repeat { 1u32 << 30 } else { 0 };
    let transition = if down { 0 } else { 1u32 << 31 };
    (1 | ((scan & 0xff) << 16) | extended | previous | transition) as isize
}

/// The keys the title has been told are down, so each gets its release even when the Core's
/// window loses focus or the overlay takes the keyboard first.
#[derive(Debug, Default)]
pub struct Held {
    keys: Vec<u32>,
}

impl Held {
    pub const fn new() -> Held {
        Held { keys: Vec::new() }
    }

    /// Marks `vk` down; true when it already was (an auto-repeat).
    pub fn press(&mut self, vk: u32) -> bool {
        if self.keys.contains(&vk) {
            return true;
        }
        self.keys.push(vk);
        false
    }

    /// Marks `vk` up; true when the title had it down, so it is owed the release.
    pub fn release(&mut self, vk: u32) -> bool {
        let held = self.keys.contains(&vk);
        self.keys.retain(|&k| k != vk);
        held
    }

    /// Every key still down, now up.
    pub fn take(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.keys)
    }
}

/// The title's top-level windows by handle, each with the visibility the Core keeps for it.
#[derive(Debug, Default)]
pub struct Windows {
    windows: Vec<(isize, bool)>,
}

impl Windows {
    pub const fn new() -> Windows {
        Windows { windows: Vec::new() }
    }

    pub fn add(&mut self, hwnd: isize) {
        self.remove(hwnd);
        self.windows.push((hwnd, false));
    }

    pub fn remove(&mut self, hwnd: isize) {
        self.windows.retain(|&(h, _)| h != hwnd);
    }

    pub fn contains(&self, hwnd: isize) -> bool {
        self.windows.iter().any(|&(h, _)| h == hwnd)
    }

    /// The visibility kept for `hwnd`, `None` for a window that isn't the title's.
    pub fn visible(&self, hwnd: isize) -> Option<bool> {
        self.windows.iter().find(|&&(h, _)| h == hwnd).map(|&(_, v)| v)
    }

    /// Sets the visibility kept for `hwnd` and returns what it was, `None` for a window that isn't
    /// the title's.
    pub fn set_visible(&mut self, hwnd: isize, visible: bool) -> Option<bool> {
        let entry = self.windows.iter_mut().find(|(h, _)| *h == hwnd)?;
        Some(std::mem::replace(&mut entry.1, visible))
    }

    /// The windows the title has shown, which typed keys go to.
    pub fn shown(&self) -> Vec<isize> {
        self.windows.iter().filter(|&&(_, v)| v).map(|&(h, _)| h).collect()
    }
}

static WINDOWS: Mutex<Windows> = Mutex::new(Windows::new());
#[cfg_attr(not(windows), allow(dead_code))]
static HELD: Mutex<Held> = Mutex::new(Held::new());

fn windows() -> std::sync::MutexGuard<'static, Windows> {
    WINDOWS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether `hwnd` is one of the title's virtualised windows.
pub fn is_title_window(hwnd: isize) -> bool {
    windows().contains(hwnd)
}

#[cfg(windows)]
pub use host::{exports, forward_char, forward_key, release_keys};

#[cfg(windows)]
mod host {
    use std::cell::Cell;
    use std::ffi::c_void;

    use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, RECT, WPARAM};
    use windows::Win32::System::Threading::{GetCurrentProcessId, GetCurrentThreadId};
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetActiveWindow, GetFocus, MAPVK_VK_TO_VSC_EX, MapVirtualKeyW, SetActiveWindow, SetFocus,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, CreateWindowExA, CreateWindowExW, DestroyWindow, GetClientRect, GetWindowRect, HMENU, IsWindowVisible,
        MoveWindow, PostMessageW, SET_WINDOW_POS_FLAGS, SHOW_WINDOW_CMD, SendMessageW, SendNotifyMessageW, SetForegroundWindow,
        SetWindowLongA, SetWindowLongPtrA, SetWindowLongPtrW, SetWindowLongW, SetWindowPos, ShowWindow, ShowWindowAsync, WINDOW_EX_STYLE,
        WINDOW_LONG_PTR_INDEX, WINDOW_STYLE, WM_CHAR, WM_KEYDOWN, WM_KEYUP, WM_SHOWWINDOW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GA_ROOT, GetAncestor, GetWindowLongPtrW, GetWindowThreadProcessId, IsWindow, MSG, TranslateMessage, WM_ACTIVATEAPP, WM_SYSKEYDOWN,
    };
    use windows::core::{PCSTR, PCWSTR};

    use super::*;
    use crate::Export;

    /// The families and names these functions take over: user32's, by every API set that carries them.
    pub fn exports() -> Vec<Export> {
        let functions: [(&'static str, u64); 21] = [
            ("CreateWindowExA", create_window_ex_a as *const () as u64),
            ("CreateWindowExW", create_window_ex_w as *const () as u64),
            ("ShowWindow", show_window as *const () as u64),
            ("ShowWindowAsync", show_window_async as *const () as u64),
            ("SetWindowPos", set_window_pos as *const () as u64),
            ("MoveWindow", move_window as *const () as u64),
            ("SetWindowLongA", set_window_long_a as *const () as u64),
            ("SetWindowLongW", set_window_long_w as *const () as u64),
            ("SetWindowLongPtrA", set_window_long_ptr_a as *const () as u64),
            ("SetWindowLongPtrW", set_window_long_ptr_w as *const () as u64),
            ("SetForegroundWindow", set_foreground_window as *const () as u64),
            ("BringWindowToTop", bring_window_to_top as *const () as u64),
            ("SetActiveWindow", set_active_window as *const () as u64),
            ("SetFocus", set_focus as *const () as u64),
            ("IsWindowVisible", is_window_visible as *const () as u64),
            ("GetDpiForWindow", get_dpi_for_window as *const () as u64),
            ("DestroyWindow", destroy_window as *const () as u64),
            ("GetWindowDpiAwarenessContext", get_window_dpi_awareness_context as *const () as u64),
            ("GetClientRect", get_client_rect as *const () as u64),
            ("GetWindowRect", get_window_rect as *const () as u64),
            ("TranslateMessage", translate_message as *const () as u64),
        ];
        let families = [
            "user32",
            "ext-ms-win-rtcore-ntuser-window",
            "ext-ms-win-rtcore-ntuser-window-ansi",
            "ext-ms-win-ntuser-window",
            "ext-ms-win-ntuser-window-ansi",
            "ext-ms-win-ntuser-keyboard",
            "ext-ms-win-rtcore-ntuser-keyboard",
            "ext-ms-win-ntuser-dpi",
            "ext-ms-win-rtcore-ntuser-message",
            "ext-ms-win-ntuser-message",
            "ext-ms-win-rtcore-ntuser-dpi",
        ];
        families.iter().flat_map(|&family| functions.iter().map(move |&(name, address)| Export { family, name, address })).collect()
    }

    thread_local! {
        /// How many top-level windows this thread is making, whose handles aren't known yet.
        static CREATING: Cell<u32> = const { Cell::new(0) };
    }

    /// Whether `h` is one of the title's top-level windows. One being made on this thread is
    /// recognised by its styles before `CreateWindowEx` returns, so a title that shows, moves or
    /// focuses its window from `WM_CREATE` gets the same answers.
    fn known(h: isize) -> bool {
        if is_title_window(h) {
            if alive(h) {
                return true;
            }
            windows().remove(h);
            return false;
        }
        if h == 0 || CREATING.with(Cell::get) == 0 {
            return false;
        }
        // SAFETY: queries of a window's thread and styles.
        let ours = unsafe {
            GetWindowThreadProcessId(hwnd(h), None) == GetCurrentThreadId()
                && GetWindowLongPtrW(hwnd(h), GWL_STYLE_INDEX) as u32 & (WS_CHILD | WS_POPUP) == WS_POPUP
                && GetWindowLongPtrW(hwnd(h), GWL_EXSTYLE_INDEX) as u32 & (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE)
                    == WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE
        };
        if ours {
            windows().add(h);
        }
        ours
    }

    /// Whether `h` is still a window of this process: one destroyed inside user32 (by `WM_CLOSE`,
    /// its thread's end or its owner's) never passes `DestroyWindow` here, and its handle may come
    /// back as someone else's.
    fn alive(h: isize) -> bool {
        let mut pid = 0u32;
        // SAFETY: queries of any window.
        unsafe {
            IsWindow(Some(hwnd(h))).as_bool() && GetWindowThreadProcessId(hwnd(h), Some(&mut pid)) != 0 && pid == GetCurrentProcessId()
        }
    }

    /// The title's shown windows that are still alive; the gone ones are forgotten.
    fn shown_alive() -> Vec<isize> {
        let shown = windows().shown();
        let (live, gone): (Vec<isize>, Vec<isize>) = shown.into_iter().partition(|&h| alive(h));
        gone.into_iter().for_each(|h| windows().remove(h));
        live
    }

    /// The top-level window `h` belongs to (itself for a top-level one).
    fn root(h: isize) -> isize {
        // SAFETY: a query of any window.
        unsafe { GetAncestor(hwnd(h), GA_ROOT) }.0 as isize
    }

    const GWL_STYLE_INDEX: WINDOW_LONG_PTR_INDEX = WINDOW_LONG_PTR_INDEX(GWL_STYLE);
    const GWL_EXSTYLE_INDEX: WINDOW_LONG_PTR_INDEX = WINDOW_LONG_PTR_INDEX(GWL_EXSTYLE);

    fn hwnd(h: isize) -> HWND {
        HWND(h as *mut c_void)
    }

    fn opt(h: isize) -> Option<HWND> {
        (h != 0).then(|| hwnd(h))
    }

    /// The title's window has a visibility of the Core's; when it changes, the title hears of it as
    /// it would (`WM_SHOWWINDOW`), sent, or for an asynchronous show, sent without waiting.
    fn show(h: isize, visible: bool, wait: bool) -> Option<bool> {
        if !known(h) {
            return None;
        }
        let was = windows().set_visible(h, visible)?;
        if was != visible {
            let (w, l) = (WPARAM(usize::from(visible)), LPARAM(0));
            // Showing a real window activates it, and the title hears its app is active; DefWindowProc
            // does nothing with WM_ACTIVATEAPP, so nothing takes focus from anyone.
            let mut messages = vec![(WM_SHOWWINDOW, w)];
            if visible {
                messages.push((WM_ACTIVATEAPP, WPARAM(1)));
            }
            for (msg, w) in messages {
                // SAFETY: messages to the title's own window, which takes them from anyone.
                unsafe {
                    if wait {
                        SendMessageW(hwnd(h), msg, Some(w), Some(l));
                    } else {
                        let _ = SendNotifyMessageW(hwnd(h), msg, w, l);
                    }
                }
            }
        }
        Some(was)
    }

    /// Makes the window, hidden at the output size when it is top-level, and records it.
    fn create(
        style: u32,
        parent: isize,
        make: impl FnOnce(WINDOW_EX_STYLE, WINDOW_STYLE, (i32, i32, i32, i32)) -> isize,
        ex_style: u32,
        place: (i32, i32, i32, i32),
    ) -> isize {
        if !is_top_level(style, parent) {
            return make(WINDOW_EX_STYLE(ex_style), WINDOW_STYLE(style), place);
        }
        CREATING.with(|c| c.set(c.get() + 1));
        let h = make(WINDOW_EX_STYLE(hidden_ex_style(ex_style)), WINDOW_STYLE(hidden_style(style)), (0, 0, OUTPUT.0, OUTPUT.1));
        CREATING.with(|c| c.set(c.get() - 1));
        if h != 0 {
            if !windows().contains(h) {
                windows().add(h);
            }
            if style & WS_VISIBLE != 0 {
                show(h, true, true);
            }
        }
        h
    }

    #[allow(clippy::too_many_arguments)]
    extern "system" fn create_window_ex_a(
        ex_style: u32,
        class: PCSTR,
        name: PCSTR,
        style: u32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        parent: isize,
        menu: isize,
        instance: isize,
        param: *const c_void,
    ) -> isize {
        create(
            style,
            parent,
            |ex, st, (x, y, w, h)| {
                // SAFETY: the title's arguments, with its window's styles and place replaced.
                unsafe {
                    CreateWindowExA(
                        ex,
                        class,
                        name,
                        st,
                        x,
                        y,
                        w,
                        h,
                        opt(parent),
                        Some(HMENU(menu as *mut _)),
                        Some(HINSTANCE(instance as *mut _)),
                        Some(param),
                    )
                }
                .map_or(0, |h| h.0 as isize)
            },
            ex_style,
            (x, y, width, height),
        )
    }

    #[allow(clippy::too_many_arguments)]
    extern "system" fn create_window_ex_w(
        ex_style: u32,
        class: PCWSTR,
        name: PCWSTR,
        style: u32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        parent: isize,
        menu: isize,
        instance: isize,
        param: *const c_void,
    ) -> isize {
        create(
            style,
            parent,
            |ex, st, (x, y, w, h)| {
                // SAFETY: the title's arguments, with its window's styles and place replaced.
                unsafe {
                    CreateWindowExW(
                        ex,
                        class,
                        name,
                        st,
                        x,
                        y,
                        w,
                        h,
                        opt(parent),
                        Some(HMENU(menu as *mut _)),
                        Some(HINSTANCE(instance as *mut _)),
                        Some(param),
                    )
                }
                .map_or(0, |h| h.0 as isize)
            },
            ex_style,
            (x, y, width, height),
        )
    }

    /// `ShowWindow`: for the title's window, whether it was visible before, as Windows returns.
    extern "system" fn show_window(h: isize, command: i32) -> i32 {
        match show(h, shows(command), true) {
            Some(was) => i32::from(was),
            // SAFETY: the title's arguments, for a window that isn't one of its top-level ones.
            None => unsafe { ShowWindow(hwnd(h), SHOW_WINDOW_CMD(command)) }.0,
        }
    }

    /// `ShowWindowAsync`: as `ShowWindow`, without waiting for the window's thread; nonzero when
    /// the request was made.
    extern "system" fn show_window_async(h: isize, command: i32) -> i32 {
        match show(h, shows(command), false) {
            Some(_) => 1,
            // SAFETY: the title's arguments, for a window that isn't one of its top-level ones.
            None => unsafe { ShowWindowAsync(hwnd(h), SHOW_WINDOW_CMD(command)) }.0,
        }
    }

    #[allow(clippy::too_many_arguments)]
    extern "system" fn set_window_pos(h: isize, after: isize, x: i32, y: i32, cx: i32, cy: i32, flags: u32) -> i32 {
        if !known(h) {
            // SAFETY: the title's arguments, for a window that isn't one of its top-level ones.
            return i32::from(unsafe { SetWindowPos(hwnd(h), opt(after), x, y, cx, cy, SET_WINDOW_POS_FLAGS(flags)) }.is_ok());
        }
        let (kept, visible) = kept_in_place(flags);
        if let Some(v) = visible {
            show(h, v, true);
        }
        // Still made, for what else the flags ask (a changed frame, a redraw), in place.
        // SAFETY: the title's window, left where it is.
        i32::from(unsafe { SetWindowPos(hwnd(h), None, 0, 0, 0, 0, SET_WINDOW_POS_FLAGS(kept)) }.is_ok())
    }

    extern "system" fn move_window(h: isize, x: i32, y: i32, width: i32, height: i32, repaint: i32) -> i32 {
        if known(h) {
            return 1;
        }
        // SAFETY: the title's arguments, for a window that isn't one of its top-level ones.
        i32::from(unsafe { MoveWindow(hwnd(h), x, y, width, height, repaint != 0) }.is_ok())
    }

    fn kept(h: isize, index: i32, value: isize) -> isize {
        if known(h) { kept_long(index, value) } else { value }
    }

    extern "system" fn set_window_long_a(h: isize, index: i32, value: i32) -> i32 {
        // SAFETY: the title's arguments, its window's styles kept virtualised.
        unsafe { SetWindowLongA(hwnd(h), WINDOW_LONG_PTR_INDEX(index), kept(h, index, value as isize) as i32) }
    }

    extern "system" fn set_window_long_w(h: isize, index: i32, value: i32) -> i32 {
        // SAFETY: as above.
        unsafe { SetWindowLongW(hwnd(h), WINDOW_LONG_PTR_INDEX(index), kept(h, index, value as isize) as i32) }
    }

    extern "system" fn set_window_long_ptr_a(h: isize, index: i32, value: isize) -> isize {
        // SAFETY: as above.
        unsafe { SetWindowLongPtrA(hwnd(h), WINDOW_LONG_PTR_INDEX(index), kept(h, index, value)) }
    }

    extern "system" fn set_window_long_ptr_w(h: isize, index: i32, value: isize) -> isize {
        // SAFETY: as above.
        unsafe { SetWindowLongPtrW(hwnd(h), WINDOW_LONG_PTR_INDEX(index), kept(h, index, value)) }
    }

    /// Bringing the title's window forward changes nothing: it is the screen, and the PC's
    /// foreground stays where the person put it.
    extern "system" fn set_foreground_window(h: isize) -> i32 {
        if known(h) {
            return 1;
        }
        // SAFETY: the title's argument, for a window that isn't one of its top-level ones.
        unsafe { SetForegroundWindow(hwnd(h)) }.0
    }

    extern "system" fn bring_window_to_top(h: isize) -> i32 {
        if known(h) {
            return 1;
        }
        // SAFETY: as above.
        i32::from(unsafe { BringWindowToTop(hwnd(h)) }.is_ok())
    }

    /// Activating or focusing the title's window leaves activation and focus as they are, and
    /// returns the window that had them, as Windows does.
    extern "system" fn set_active_window(h: isize) -> isize {
        if known(root(h)) {
            // SAFETY: a query of this thread's active window.
            return unsafe { GetActiveWindow() }.0 as isize;
        }
        // SAFETY: the title's argument, for a window that isn't one of its top-level ones.
        unsafe { SetActiveWindow(hwnd(h)) }.map_or(0, |w| w.0 as isize)
    }

    extern "system" fn set_focus(h: isize) -> isize {
        if h != 0 && known(root(h)) {
            // SAFETY: a query of this thread's focus window.
            return unsafe { GetFocus() }.0 as isize;
        }
        // SAFETY: as above.
        unsafe { SetFocus(opt(h)) }.map_or(0, |w| w.0 as isize)
    }

    extern "system" fn is_window_visible(h: isize) -> i32 {
        match known(h).then(|| windows().visible(h)).flatten() {
            Some(v) => i32::from(v),
            // SAFETY: a query of any window.
            None => unsafe { IsWindowVisible(hwnd(h)) }.0,
        }
    }

    /// The title's window is the screen: its client area and its rectangle are the output, at 0, 0,
    /// whatever the PC's monitors would let a window of its own be.
    fn output_rect(h: isize, out: *mut RECT) -> Option<i32> {
        if !known(h) {
            return None;
        }
        if out.is_null() {
            return Some(0);
        }
        // SAFETY: the title's out pointer.
        unsafe { out.write(RECT { left: 0, top: 0, right: OUTPUT.0, bottom: OUTPUT.1 }) };
        Some(1)
    }

    extern "system" fn get_client_rect(h: isize, out: *mut RECT) -> i32 {
        // SAFETY: a query of any window into the title's out pointer.
        output_rect(h, out).unwrap_or_else(|| i32::from(unsafe { GetClientRect(hwnd(h), out) }.is_ok()))
    }

    extern "system" fn get_window_rect(h: isize, out: *mut RECT) -> i32 {
        // SAFETY: as above.
        output_rect(h, out).unwrap_or_else(|| i32::from(unsafe { GetWindowRect(hwnd(h), out) }.is_ok()))
    }

    extern "system" fn get_dpi_for_window(h: isize) -> u32 {
        if known(h) {
            return DPI;
        }
        // SAFETY: a query of any window.
        unsafe { GetDpiForWindow(hwnd(h)) }
    }

    /// `GetWindowDpiAwarenessContext`: the title's window is unaware (96 DPI, nothing scaled);
    /// other windows have the host's answer.
    extern "system" fn get_window_dpi_awareness_context(h: isize) -> isize {
        if known(h) {
            return -1;
        }
        // SAFETY: a query of any window.
        unsafe { windows::Win32::UI::HiDpi::GetWindowDpiAwarenessContext(hwnd(h)) }.0 as isize
    }

    extern "system" fn destroy_window(h: isize) -> i32 {
        // SAFETY: the title's argument.
        let done = unsafe { DestroyWindow(hwnd(h)) }.is_ok();
        if done {
            windows().remove(h);
        }
        i32::from(done)
    }

    /// `TranslateMessage`: the keys the Core forwards to the title's windows come with their
    /// characters already (`forward_char`), so none is made from them here; every other message is
    /// the host's to translate.
    extern "system" fn translate_message(msg: *const MSG) -> i32 {
        // SAFETY: the title's message, read when it gives one.
        if let Some(m) = unsafe { msg.as_ref() }
            && (m.message == WM_KEYDOWN || m.message == WM_SYSKEYDOWN)
            && known(m.hwnd.0 as isize)
        {
            return 0;
        }
        // SAFETY: the title's argument.
        unsafe { TranslateMessage(msg) }.0
    }

    fn post_key(vk: u32, down: bool, repeat: bool) {
        // SAFETY: a lookup in the keyboard layout.
        let scan = unsafe { MapVirtualKeyW(vk, MAPVK_VK_TO_VSC_EX) };
        let msg = if down { WM_KEYDOWN } else { WM_KEYUP };
        for h in shown_alive() {
            // SAFETY: posting to the title's window is thread-safe.
            let _ = unsafe { PostMessageW(Some(hwnd(h)), msg, WPARAM(vk as usize), LPARAM(key_lparam(scan, down, repeat))) };
        }
    }

    /// A key typed into the Core's window (`vk`, a Windows virtual-key code), posted to every window
    /// the title has shown. A release reaches the title only for a key it was told is down.
    pub fn forward_key(vk: u32, down: bool) {
        let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
        if down {
            let repeat = held.press(vk);
            post_key(vk, true, repeat);
        } else if held.release(vk) {
            post_key(vk, false, false);
        }
    }

    /// Releases every key the title was told is down: the Core's window lost focus, or the overlay
    /// took the keyboard.
    pub fn release_keys() {
        let keys = HELD.lock().unwrap_or_else(|e| e.into_inner()).take();
        for vk in keys {
            post_key(vk, false, false);
        }
    }

    /// A character typed into the Core's window, posted as `WM_CHAR` (UTF-16 units) to every window
    /// the title has shown.
    pub fn forward_char(c: char) {
        let shown = shown_alive();
        let mut units = [0u16; 2];
        for &unit in c.encode_utf16(&mut units).iter() {
            for &h in &shown {
                // SAFETY: posting to the title's window is thread-safe.
                let _ = unsafe { PostMessageW(Some(hwnd(h)), WM_CHAR, WPARAM(usize::from(unit)), LPARAM(1)) };
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use std::sync::atomic::{AtomicU32, Ordering};

        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::WindowsAndMessaging::{
            DefWindowProcW, GetForegroundWindow, GetParent, MSG, PM_REMOVE, PeekMessageW, RegisterClassW, WNDCLASSW,
        };
        use windows::core::w;

        use super::*;

        static SHOWN: AtomicU32 = AtomicU32::new(0);

        extern "system" fn proc_(h: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> windows::Win32::Foundation::LRESULT {
            if msg == WM_SHOWWINDOW {
                SHOWN.fetch_add(1, Ordering::SeqCst);
            }
            // SAFETY: the default handling of a message to the test's window.
            unsafe { DefWindowProcW(h, msg, wparam, lparam) }
        }

        fn host_visible(h: isize) -> bool {
            // SAFETY: a query of a window.
            unsafe { IsWindowVisible(hwnd(h)) }.as_bool()
        }

        #[test]
        fn a_window_made_the_way_a_title_does_is_never_shown_and_answers_as_the_screen() {
            const WS_OVERLAPPEDWINDOW: u32 = 0x00cf_0000;
            // SAFETY: registers the test's class with its window procedure.
            let instance = unsafe { GetModuleHandleW(None) }.unwrap_or_default();
            let class = WNDCLASSW {
                lpfnWndProc: Some(proc_),
                hInstance: instance.into(),
                lpszClassName: w!("XSEmuTitleWindowTest"),
                ..Default::default()
            };
            // SAFETY: as above.
            assert_ne!(unsafe { RegisterClassW(&class) }, 0);
            let h = create_window_ex_w(
                WS_EX_APPWINDOW,
                w!("XSEmuTitleWindowTest"),
                w!("title"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                100,
                100,
                640,
                480,
                0,
                0,
                instance.0 as isize,
                std::ptr::null(),
            );
            assert_ne!(h, 0);
            assert!(known(h));
            assert!(!host_visible(h), "never visible on the PC");
            assert_eq!(is_window_visible(h), 1, "visible to the title, made with WS_VISIBLE");
            assert_eq!(SHOWN.load(Ordering::SeqCst), 1, "and it heard WM_SHOWWINDOW");

            let mut r = RECT::default();
            assert_eq!(get_client_rect(h, &mut r), 1);
            assert_eq!((r.left, r.top, r.right, r.bottom), (0, 0, OUTPUT.0, OUTPUT.1));
            assert_eq!(get_window_rect(h, &mut r), 1);
            assert_eq!((r.right, r.bottom), OUTPUT);
            assert_eq!(get_dpi_for_window(h), DPI);

            assert_eq!(show_window(h, SW_HIDE), 1, "was visible");
            assert_eq!(is_window_visible(h), 0);
            assert_eq!(show_window(h, 5), 0, "was hidden");
            assert_eq!(SHOWN.load(Ordering::SeqCst), 3);
            assert_eq!(set_window_pos(h, 0, 50, 50, 300, 200, SWP_SHOWWINDOW), 1);
            assert_eq!(move_window(h, 10, 10, 20, 20, 1), 1);
            assert_eq!(set_foreground_window(h), 1);
            assert_eq!(bring_window_to_top(h), 1);
            set_window_long_ptr_w(h, GWL_STYLE, (WS_OVERLAPPEDWINDOW | WS_VISIBLE) as isize);
            assert!(!host_visible(h), "nothing the title does shows it");
            // SAFETY: a query of the foreground window.
            assert_ne!(unsafe { GetForegroundWindow() }.0 as isize, h, "nor makes it the foreground");

            const WS_OVERLAPPED_CHILD: u32 = WS_CHILD | WS_VISIBLE;
            let child = create_window_ex_w(
                0,
                w!("XSEmuTitleWindowTest"),
                w!(""),
                WS_OVERLAPPED_CHILD,
                0,
                0,
                10,
                10,
                h,
                1,
                instance.0 as isize,
                std::ptr::null(),
            );
            assert_ne!(child, 0);
            assert!(!is_title_window(child), "a child is the title's own business");
            // SAFETY: a query of a window's parent.
            assert_eq!(unsafe { GetParent(hwnd(child)) }.map(|p| p.0 as isize), Ok(h));

            forward_key(0x41, true);
            forward_char('a');
            release_keys();
            forward_key(0x41, false);
            let pump = || {
                let mut msg = MSG::default();
                let mut got = Vec::new();
                // SAFETY: reads this thread's queue for the title's window, translating as a title's loop does.
                while unsafe { PeekMessageW(&mut msg, Some(hwnd(h)), 0, 0, PM_REMOVE) }.as_bool() {
                    translate_message(&msg);
                    got.push((msg.message, msg.wParam.0));
                }
                got
            };
            let mut got = pump();
            got.extend(pump());
            assert_eq!(
                got,
                vec![(WM_KEYDOWN, 0x41), (WM_CHAR, usize::from(b'a')), (WM_KEYUP, 0x41)],
                "one character, the Core's, and one release"
            );

            assert_eq!(destroy_window(h), 1);
            assert!(!known(h));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn top_level_windows_are_virtualised_and_children_and_message_windows_are_not() {
        const WS_OVERLAPPEDWINDOW: u32 = 0x00cf_0000;
        assert!(is_top_level(WS_OVERLAPPEDWINDOW | WS_VISIBLE, 0));
        assert!(is_top_level(WS_POPUP, 0x1234), "an owned popup is top-level");
        assert!(!is_top_level(WS_CHILD | WS_VISIBLE, 0x1234));
        assert!(!is_top_level(0, HWND_MESSAGE));
    }

    #[test]
    fn a_virtualised_window_has_no_frame_and_is_never_visible_or_activated() {
        const WS_OVERLAPPEDWINDOW: u32 = 0x00cf_0000;
        const WS_CLIPCHILDREN: u32 = 0x0200_0000;
        let style = hidden_style(WS_OVERLAPPEDWINDOW | WS_VISIBLE | WS_MAXIMIZE | WS_CLIPCHILDREN);
        assert_eq!(style, WS_POPUP | WS_CLIPCHILDREN, "the title's other bits stay");
        let ex = hidden_ex_style(WS_EX_APPWINDOW | WS_EX_TOPMOST | WS_EX_WINDOWEDGE | 0x10);
        assert_eq!(ex, WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | 0x10);
        assert_eq!(kept_long(GWL_STYLE, (WS_OVERLAPPEDWINDOW | WS_VISIBLE) as isize), WS_POPUP as isize);
        assert_eq!(kept_long(GWL_EXSTYLE, WS_EX_APPWINDOW as isize), (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE) as isize);
        assert_eq!(kept_long(-21, 0x55), 0x55, "user data and the rest pass");
    }

    #[test]
    fn set_window_pos_keeps_the_window_in_place_and_hands_the_visibility_to_the_core() {
        let fixed = SWP_NOSIZE | SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER;
        assert_eq!(kept_in_place(SWP_SHOWWINDOW), (fixed, Some(true)));
        assert_eq!(kept_in_place(SWP_HIDEWINDOW | SWP_SHOWWINDOW), (fixed, Some(false)));
        const SWP_FRAMECHANGED: u32 = 0x0020;
        assert_eq!(kept_in_place(SWP_FRAMECHANGED), (fixed | SWP_FRAMECHANGED, None));
        assert!(shows(1) && shows(5) && shows(3) && !shows(SW_HIDE));
    }

    #[test]
    fn forwarded_keys_carry_a_scan_code_and_release_bits() {
        assert_eq!(key_lparam(0x1e, true, false), 0x001e_0001);
        assert_eq!(key_lparam(0x1e, true, true), 0x401e_0001, "an auto-repeat was down before");
        assert_eq!(key_lparam(0x1e, false, false) as u32, 0xc01e_0001);
        assert_eq!(key_lparam(0xe04b, true, false), 0x014b_0001, "an arrow is extended, not numpad 4");
    }

    #[test]
    fn every_key_the_title_was_told_is_down_is_released_once() {
        let mut held = Held::new();
        assert!(!held.press(0x41));
        assert!(held.press(0x41), "a repeat");
        assert!(!held.press(0x57));
        assert!(held.release(0x41));
        assert!(!held.release(0x41), "released once");
        assert!(!held.release(0x44), "never told it was down");
        assert_eq!(held.take(), vec![0x57]);
        assert!(held.take().is_empty());
    }

    #[test]
    fn the_core_keeps_each_windows_visibility() {
        let mut w = Windows::new();
        w.add(10);
        w.add(20);
        assert_eq!(w.visible(10), Some(false));
        assert_eq!(w.set_visible(10, true), Some(false));
        assert_eq!(w.set_visible(10, true), Some(true));
        assert_eq!(w.set_visible(30, true), None, "not the title's");
        assert_eq!(w.shown(), vec![10]);
        w.remove(10);
        assert!(!w.contains(10) && w.contains(20));
        assert!(w.shown().is_empty());
    }
}
