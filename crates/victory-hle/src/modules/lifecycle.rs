//! The title's life cycle. A console title is never told it is closing:
//! quitting it or launching a new game first constrains it (its
//! constrained-change routines run), then suspends it (its suspend routines
//! run, and it has a second to save) and then ends the process. Closing the
//! title's window does the same here; a new launch then starts `victory`
//! again, which waits for this process to be gone.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]
#![allow(clippy::too_many_arguments)]

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::thread::ThreadId;
use std::time::Duration;

use windows_sys::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
use windows_sys::Win32::UI::WindowsAndMessaging::{self as wm, HMENU};
use windows_sys::core::{PCSTR, PCWSTR, w};

use crate::{HleModule, hle_export};

/// A suspend routine (`quiesced`) or a constrained-change routine
/// (`constrained`): both take a flag and the title's context.
type Routine = extern "system" fn(flag: u8, context: *mut c_void);

/// Registration id, routine and context.
type Registration = (usize, Routine, usize);

/// Registered routines and the invocations currently running outside the lock.
struct NotificationState {
    entries: Vec<Registration>,
    running: Vec<(usize, ThreadId)>,
}

/// A notification list whose unregistration waits for any in-flight invocation
/// of that registration on another thread to return, matching Windows PSM.
struct Notifications {
    state: Mutex<NotificationState>,
    done: Condvar,
}

impl Notifications {
    const fn new() -> Self {
        Self {
            state: Mutex::new(NotificationState {
                entries: Vec::new(),
                running: Vec::new(),
            }),
            done: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, NotificationState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn len(&self) -> usize {
        self.lock().entries.len()
    }

    /// Adds `routine` and writes its registration id before publishing it.
    fn register(
        &self,
        routine: Option<Routine>,
        context: *mut c_void,
        registration: *mut usize,
    ) -> u32 {
        let Some(routine) = routine else {
            return ERROR_INVALID_PARAMETER;
        };
        if registration.is_null() {
            return ERROR_INVALID_PARAMETER;
        }
        static NEXT: AtomicUsize = AtomicUsize::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let mut state = self.lock();
        // SAFETY: checked non-null; the title passes room for its registration.
        unsafe { registration.write(id) };
        state.entries.push((id, routine, context as usize));
        0
    }

    /// Removes `registration` and waits for any in-flight invocation on
    /// another thread to finish before returning.
    fn unregister(&self, registration: usize) {
        let me = std::thread::current().id();
        let mut state = self.lock();
        state.entries.retain(|&(id, ..)| id != registration);
        while state
            .running
            .iter()
            .any(|&(id, thread)| id == registration && thread != me)
        {
            state = self.done.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Invokes each registered routine with `flag`, re-checking registration
    /// before each call so routines unregistered mid-dispatch are skipped.
    fn notify(&self, flag: u8) {
        let ids: Vec<usize> = self.lock().entries.iter().map(|&(id, ..)| id).collect();
        let me = std::thread::current().id();
        for id in ids {
            let target = {
                let mut state = self.lock();
                let found = state
                    .entries
                    .iter()
                    .find(|&&(entry_id, ..)| entry_id == id)
                    .map(|&(_, routine, context)| (routine, context));
                if found.is_some() {
                    state.running.push((id, me));
                }
                found
            };
            let Some((routine, context)) = target else {
                continue;
            };
            let _active = Active {
                notifications: self,
                id,
                thread: me,
            };
            routine(flag, context as *mut c_void);
        }
    }
}

/// RAII guard marking an in-flight callback finished even on unwind.
struct Active<'a> {
    notifications: &'a Notifications,
    id: usize,
    thread: ThreadId,
}

impl Drop for Active<'_> {
    fn drop(&mut self) {
        let mut state = self.notifications.lock();
        if let Some(pos) = state
            .running
            .iter()
            .rposition(|&(id, thread)| id == self.id && thread == self.thread)
        {
            state.running.swap_remove(pos);
        }
        drop(state);
        self.notifications.done.notify_all();
    }
}

/// Each suspend routine.
static ROUTINES: Notifications = Notifications::new();

/// Each constrained-change routine.
static CONSTRAINED: Notifications = Notifications::new();

/// How long the console lets suspend routines run before it ends the title.
const SUSPEND_DEADLINE: Duration = Duration::from_secs(1);

const ERROR_INVALID_PARAMETER: u32 = 87;

pub extern "system" fn RegisterAppStateChangeNotification(
    routine: Option<Routine>,
    context: *mut c_void,
    registration: *mut usize,
) -> u32 {
    ROUTINES.register(routine, context, registration)
}

pub extern "system" fn UnregisterAppStateChangeNotification(registration: usize) {
    ROUTINES.unregister(registration);
}

/// The host's own version never calls the routine (a desktop app is never
/// constrained), so a title waiting for it would never suspend.
pub extern "system" fn RegisterAppConstrainedChangeNotification(
    routine: Option<Routine>,
    context: *mut c_void,
    registration: *mut usize,
) -> u32 {
    CONSTRAINED.register(routine, context, registration)
}

pub extern "system" fn UnregisterAppConstrainedChangeNotification(registration: usize) {
    CONSTRAINED.unregister(registration);
}

/// The window procedure a title window had before ours.
const TITLE_PROC: PCWSTR = w!("victory.wndproc");

pub extern "system" fn CreateWindowExW(
    ex_style: u32,
    class: PCWSTR,
    name: PCWSTR,
    style: u32,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    parent: HWND,
    menu: HMENU,
    instance: HINSTANCE,
    param: *const c_void,
) -> HWND {
    let (x, y, width, height) = fit(parent, x, y, width, height);
    // SAFETY: the title's own arguments, forwarded (the size fitted).
    let hwnd = unsafe {
        wm::CreateWindowExW(
            ex_style, class, name, style, x, y, width, height, parent, menu, instance, param,
        )
    };
    hook(hwnd);
    hwnd
}

/// See [`CreateWindowExW`].
pub extern "system" fn CreateWindowExA(
    ex_style: u32,
    class: PCSTR,
    name: PCSTR,
    style: u32,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    parent: HWND,
    menu: HMENU,
    instance: HINSTANCE,
    param: *const c_void,
) -> HWND {
    let (x, y, width, height) = fit(parent, x, y, width, height);
    // SAFETY: the title's own arguments, forwarded (the size fitted).
    let hwnd = unsafe {
        wm::CreateWindowExA(
            ex_style, class, name, style, x, y, width, height, parent, menu, instance, param,
        )
    };
    hook(hwnd);
    hwnd
}

/// A console title sizes its window to its render target (
/// the title: 3840x2160 on a Series X), which can exceed the host's screen.
/// A top-level window larger than the work area is shrunk to fit, keeping
/// its proportions, and centred; what it shows is scaled to it (the swap
/// chain stretches). `VICTORY_WINDOW_MAX=WIDTHxHEIGHT` applies a smaller
/// limit without changing the title's render targets.
fn fit(parent: HWND, x: i32, y: i32, width: i32, height: i32) -> (i32, i32, i32, i32) {
    let mut area = RECT::default();
    // SAFETY: `area` receives the primary monitor's work area.
    let known =
        unsafe { wm::SystemParametersInfoW(wm::SPI_GETWORKAREA, 0, (&raw mut area).cast(), 0) };
    let limit = window_limit();
    let fitted = fit_with_limit(&area, width, height, limit);
    if !parent.is_null() || known == 0 || fitted == (width, height) {
        return (x, y, width, height);
    }
    tracing::info!(width, height, to = ?fitted, ?limit, "title window fitted to the screen");
    let (w, h) = fitted;
    let left = area.left + (area.right - area.left - w) / 2;
    let top = area.top + (area.bottom - area.top - h) / 2;
    (left, top, w, h)
}

fn parse_window_limit(value: &str) -> Option<(i32, i32)> {
    let (width, height) = value.trim().split_once(['x', 'X'])?;
    let (width, height) = (width.trim().parse().ok()?, height.trim().parse().ok()?);
    (width > 0 && height > 0).then_some((width, height))
}

fn window_limit() -> Option<(i32, i32)> {
    static LIMIT: std::sync::OnceLock<Option<(i32, i32)>> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(|| {
        let value = std::env::var_os("VICTORY_WINDOW_MAX")?;
        let parsed = value.to_str().and_then(parse_window_limit);
        if parsed.is_none() {
            tracing::warn!(
                ?value,
                "ignoring invalid VICTORY_WINDOW_MAX; expected positive WIDTHxHEIGHT"
            );
        }
        parsed
    })
}

fn fit_with_limit(
    area: &RECT,
    width: i32,
    height: i32,
    limit: Option<(i32, i32)>,
) -> (i32, i32) {
    let Some((max_width, max_height)) = limit else {
        return fit_into(area, width, height);
    };
    let bounded = RECT {
        left: 0,
        top: 0,
        right: (area.right - area.left).min(max_width),
        bottom: (area.bottom - area.top).min(max_height),
    };
    fit_into(&bounded, width, height)
}

/// `width` x `height` scaled down to fit `area`, or unchanged if it fits
/// (or is `CW_USEDEFAULT`).
fn fit_into(area: &RECT, width: i32, height: i32) -> (i32, i32) {
    let (aw, ah) = (area.right - area.left, area.bottom - area.top);
    if width <= 0 || height <= 0 || aw <= 0 || ah <= 0 || (width <= aw && height <= ah) {
        return (width, height);
    }
    let scale = f64::min(
        f64::from(aw) / f64::from(width),
        f64::from(ah) / f64::from(height),
    );
    (
        (f64::from(width) * scale) as i32,
        (f64::from(height) * scale) as i32,
    )
}

/// Active borderless/fullscreen display mode applied by `VICTORY_DISPLAY`:
/// `0` = none/windowed, `1` = borderless, `2` = fullscreen.
static DISPLAY_MODE: AtomicUsize = AtomicUsize::new(0);
/// Window handle `apply_display` configured for borderless/fullscreen.
static DISPLAY_HWND: AtomicUsize = AtomicUsize::new(0);

/// Puts our procedure in front of the title's.
fn hook(hwnd: HWND) {
    if hwnd.is_null() {
        return;
    }
    victory_gpu::on_window_gone(window_gone);
    super::kernel::save_pipelines_on_console_close();
    keep_awake();
    crate::modules::theme::apply(hwnd);
    detach_ime(hwnd);
    if crate::modules::gameinput::mouse_look_active() {
        crate::mousehook::ensure_raw_input_thread();
    }
    // SAFETY: a window this thread just created. The title's procedure is
    // stored before ours can run.
    unsafe {
        let title = wm::GetWindowLongPtrW(hwnd, wm::GWLP_WNDPROC);
        wm::SetPropW(hwnd, TITLE_PROC, title as *mut c_void);
        wm::SetWindowLongPtrW(hwnd, wm::GWLP_WNDPROC, window_proc as *const () as isize);
    }
}

/// Detaches the Windows IME from `hwnd` so CJK input methods (MS Pinyin,
/// Sogou, etc.) never pop up candidate boxes or intercept WASD/Shift keys
/// during gameplay. Opt out with `VICTORY_IME_DETACH=0` (ported from LarpCity,
/// GPL-3.0-or-later, dynamically resolving `imm32.dll!ImmAssociateContextEx`).
fn detach_ime(hwnd: HWND) {
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryA};

    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let enabled = *ENABLED.get_or_init(|| {
        victory_core::switch::asked("VICTORY_IME_DETACH").unwrap_or(true)
    });
    if !enabled || hwnd.is_null() {
        return;
    }
    type ImmAssociateContextExFn = unsafe extern "system" fn(HWND, *mut c_void, u32) -> i32;
    static IMM_ASSOC: std::sync::OnceLock<Option<ImmAssociateContextExFn>> =
        std::sync::OnceLock::new();
    let func = *IMM_ASSOC.get_or_init(|| {
        // SAFETY: loading system `imm32.dll` and resolving `ImmAssociateContextEx`.
        unsafe {
            let imm32 = LoadLibraryA(c"imm32.dll".as_ptr().cast());
            if imm32.is_null() {
                return None;
            }
            let proc = GetProcAddress(imm32, c"ImmAssociateContextEx".as_ptr().cast())?;
            Some(std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                ImmAssociateContextExFn,
            >(proc))
        }
    });
    if let Some(imm_associate) = func {
        // SAFETY: `hwnd` is a valid window handle on this thread; passing a null
        // HIMC with flags=0 detaches the IME only from this window.
        unsafe {
            let _ = imm_associate(hwnd, std::ptr::null_mut(), 0);
        }
    }
}

/// The console does not sleep while a title runs; Windows does, and a
/// gamepad alone does not reset its idle timer (the keyboard and mouse do),
/// so a pad-only session slept mid-game. Keep the system and the display
/// awake on the title's own thread, which lives as long as the title does;
/// the process's end clears it (`VICTORY_KEEP_AWAKE=0`: as before).
fn keep_awake() {
    use windows_sys::Win32::System::Power::{
        ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
    };
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_KEEP_AWAKE").is_none_or(|v| v != "0")) {
        return;
    }
    // SAFETY: a plain power request on the calling thread.
    unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED) };
}

/// `VICTORY_DISPLAY` (the launcher's "Display"): `fullscreen`, a window
/// without a frame that fills its monitor; `borderless`, without a frame at
/// the picture's size (smaller where the monitor is), centred; anything else,
/// the window as the title made it. Applied to the title's first top-level
/// window it activates, 3 s after that and again at 10 s: the title gives it
/// its size in its first seconds.
fn display_later(hwnd: HWND) {
    static FIRST: AtomicBool = AtomicBool::new(true);
    let Ok(mode) = std::env::var("VICTORY_DISPLAY") else { return };
    if !matches!(mode.as_str(), "fullscreen" | "borderless")
        || !FIRST.swap(false, Ordering::Relaxed)
    {
        return;
    }
    let at = hwnd as usize;
    let _ = std::thread::Builder::new()
        .name("victory-display".into())
        .spawn(move || {
            for (wait, front) in [(3, true), (7, false)] {
                std::thread::sleep(Duration::from_secs(wait));
                // SAFETY: plain calls on the title's window; one that is gone
                // is left alone.
                unsafe { apply_display(at as HWND, mode == "fullscreen", front) };
            }
        });
}

/// Whether the 1px-short composed borderless mode is opted into
/// (`VICTORY_BORDERLESS_COMPOSED=1`). By default exact fullscreen borderless
/// fills the monitor at `HWND_TOP` so DXGI Independent Flip / DirectFlip stays
/// active.
fn borderless_composed() -> bool {
    static COMPOSED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *COMPOSED.get_or_init(|| victory_core::switch::on("VICTORY_BORDERLESS_COMPOSED"))
}

unsafe fn apply_display(hwnd: HWND, fill: bool, front: bool) {
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
    };
    // Per-monitor DPI v2 awareness for this call so monitor and client rects
    // are measured in physical screen pixels on DPI-scaled Windows 10/11 desktops.
    let _dpi = victory_gpu::PerMonitorDpiAwareness::enter();
    // SAFETY: (the caller's) a window handle, checked first; out structures of
    // the sizes the calls take.
    unsafe {
        if wm::IsWindow(hwnd) == 0 {
            return;
        }
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut info) == 0 {
            return;
        }
        let m = info.rcMonitor;
        let (aw, ah) = (m.right - m.left, m.bottom - m.top);
        let composed = borderless_composed();
        let (w, h) = if fill {
            (aw, if composed { (ah - 1).max(1) } else { ah })
        } else {
            let mut c: RECT = std::mem::zeroed();
            wm::GetClientRect(hwnd, &mut c);
            let (cw, ch) = (f64::from(c.right.max(320)), f64::from(c.bottom.max(180)));
            let fit = (f64::from(aw) / cw).min(f64::from(ah) / ch).min(1.0);
            ((cw * fit) as i32, (ch * fit) as i32)
        };
        wm::SetWindowLongPtrW(
            hwnd,
            wm::GWL_STYLE,
            (wm::WS_POPUP | wm::WS_VISIBLE | wm::WS_CLIPSIBLINGS) as isize,
        );
        let active = front || wm::GetForegroundWindow() == hwnd;
        // Exact fullscreen borderless stays at `HWND_TOP` so DWM can engage
        // Independent Flip / DirectFlip; use `HWND_TOPMOST` only when
        // 1px-short composed mode (`VICTORY_BORDERLESS_COMPOSED=1`) or
        // smaller centered borderless is active.
        let insert_after = if fill && !composed {
            wm::HWND_TOP
        } else if active {
            wm::HWND_TOPMOST
        } else {
            wm::HWND_NOTOPMOST
        };
        wm::SetWindowPos(
            hwnd,
            insert_after,
            m.left + (aw - w) / 2,
            m.top + (ah - h) / 2,
            w,
            h,
            wm::SWP_FRAMECHANGED | wm::SWP_SHOWWINDOW | if active { 0 } else { wm::SWP_NOACTIVATE },
        );
        DISPLAY_HWND.store(hwnd as usize, Ordering::Release);
        DISPLAY_MODE.store(if fill { 2 } else { 1 }, Ordering::Release);
        if front {
            wm::SetForegroundWindow(hwnd);
        }
    }
}

/// Promotes a composed/centered borderless title window to `HWND_TOPMOST`
/// while active and demotes it to `HWND_NOTOPMOST` on focus loss so Alt+Tab
/// never traps other windows behind the game. Exact fullscreen borderless
/// stays non-topmost (`HWND_TOP`) so Independent Flip remains active.
fn sync_borderless_zorder(hwnd: HWND, active: bool) {
    let mode = DISPLAY_MODE.load(Ordering::Acquire);
    if DISPLAY_HWND.load(Ordering::Acquire) != hwnd as usize || mode == 0 {
        return;
    }
    if mode == 2 && !borderless_composed() {
        return;
    }
    let insert_after = if active { wm::HWND_TOPMOST } else { wm::HWND_NOTOPMOST };
    let z_only = wm::SWP_NOMOVE | wm::SWP_NOSIZE | wm::SWP_NOACTIVATE | wm::SWP_NOOWNERZORDER;
    // SAFETY: Z-order only update on our tracked top-level title window.
    unsafe {
        wm::SetWindowPos(hwnd, insert_after, 0, 0, 0, 0, z_only);
    }
}

/// The mouse's movement comes to the title's window that is in front as raw
/// input, for the stand-in pad's right stick (`gameinput::controls`); asked
/// again at every activation while mouse look is active. Skipped whenever the
/// dedicated raw-mouse thread owns `RIDEV_INPUTSINK` registration.
fn mouse_input(hwnd: HWND) {
    use windows_sys::Win32::UI::Input::{RAWINPUTDEVICE, RegisterRawInputDevices};
    if !crate::modules::gameinput::mouse_look_active() || crate::mousehook::raw_thread_active() {
        return;
    }
    let device = RAWINPUTDEVICE {
        usUsagePage: 1,
        usUsage: 2,
        dwFlags: 0,
        hwndTarget: hwnd,
    };
    // SAFETY: one device description of the size given.
    if unsafe { RegisterRawInputDevices(&device, 1, size_of::<RAWINPUTDEVICE>() as u32) } == 0 {
        tracing::warn!("raw mouse input could not be registered: no mouse look");
    }
}

/// Movement of the mouse from a `WM_INPUT` message (fallback when the
/// dedicated raw-mouse thread is disabled or unavailable).
fn raw_mouse(lparam: LPARAM) {
    use windows_sys::Win32::UI::Input::{
        GetRawInputData, HRAWINPUT, RAWINPUT, RAWINPUTHEADER, RID_INPUT, RIM_TYPEMOUSE,
    };
    // SAFETY: room for one input of the size given; the system fills it.
    unsafe {
        let mut input: RAWINPUT = std::mem::zeroed();
        let mut size = size_of::<RAWINPUT>() as u32;
        let got = GetRawInputData(
            lparam as HRAWINPUT,
            RID_INPUT,
            (&raw mut input).cast(),
            &mut size,
            size_of::<RAWINPUTHEADER>() as u32,
        );
        // (0x1: MOUSE_MOVE_ABSOLUTE, a tablet or a remote desktop: left alone.)
        if got != u32::MAX
            && input.header.dwType == RIM_TYPEMOUSE
            && input.data.mouse.usFlags & 0x1 == 0
        {
            let dx = input.data.mouse.lLastX;
            let dy = input.data.mouse.lLastY;
            crate::modules::gameinput::mouse_moved(dx, dy);
            crate::modules::gameinput::note_mouse_raw(dx, dy);
            // The direct 1:1 camera hook accumulates the same raw counts.
            crate::mousehook::add_motion(dx, dy);
            // `VICTORY_VEHICLE_AUTO_CENTER=auto` holds the vehicle camera free
            // for 1.5 s after motion.
            crate::vehicle::note_mouse_motion();
        }
    }
}

/// While the title is in front, mouse look is active, and the cursor is not
/// manually unlocked (`F6`): keep the cursor inside the window's client area;
/// release it otherwise.
fn keep_cursor(hwnd: HWND, active: bool) {
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
    // SAFETY: plain calls on our window; out structures of their sizes.
    unsafe {
        if !active
            || !crate::modules::gameinput::mouse_look_active()
            || crate::modules::gameinput::user_unlocked()
        {
            wm::ClipCursor(std::ptr::null());
            return;
        }
        let mut c: RECT = std::mem::zeroed();
        wm::GetClientRect(hwnd, &mut c);
        let (mut from, mut to) = (POINT { x: c.left, y: c.top }, POINT { x: c.right, y: c.bottom });
        ClientToScreen(hwnd, &mut from);
        ClientToScreen(hwnd, &mut to);
        let r = RECT {
            left: from.x,
            top: from.y,
            right: to.x,
            bottom: to.y,
        };
        wm::ClipCursor(&r);
    }
}

/// The open world map's (`mapmouse`) or menu's (`gameinput::menumouse`) share
/// of the window's mouse: while either has the mouse the cursor is let go and
/// its messages go there; when UI closes, cursor capture comes back.
/// Returns `(ui has the mouse, ui consumed this message)`.
fn ui_mouse(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    focus_swallowed: bool,
) -> (bool, bool) {
    static HAD: AtomicBool = AtomicBool::new(false);
    if crate::mapmouse::has_mouse() {
        let route = crate::mapmouse::route(message);
        HAD.store(true, Ordering::Relaxed);
        // SAFETY: a plain call.
        unsafe { wm::ClipCursor(std::ptr::null()) };
        if !focus_swallowed && route.to_map {
            crate::mapmouse::on_message(hwnd, message, wparam, lparam);
        }
        return (true, route.to_map);
    }
    if crate::modules::gameinput::menumouse::has_mouse() {
        HAD.store(true, Ordering::Relaxed);
        // SAFETY: a plain call.
        unsafe { wm::ClipCursor(std::ptr::null()) };
        if !focus_swallowed {
            crate::modules::gameinput::menumouse::window_message(hwnd, message, wparam, lparam);
        }
        let consumed = matches!(
            message,
            wm::WM_MOUSEWHEEL
                | wm::WM_LBUTTONDOWN
                | wm::WM_LBUTTONUP
                | wm::WM_RBUTTONDOWN
                | wm::WM_RBUTTONUP
                | wm::WM_MBUTTONDOWN
                | wm::WM_MBUTTONUP
                | wm::WM_XBUTTONDOWN
                | wm::WM_XBUTTONUP
        );
        return (true, consumed);
    }
    if HAD.swap(false, Ordering::Relaxed) {
        // The map / menu closed: restore cursor capture and hiding unless F6 unlocked.
        // SAFETY: a plain query.
        let front = unsafe { wm::GetForegroundWindow() } == hwnd;
        keep_cursor(hwnd, front);
        if front
            && crate::modules::gameinput::mouse_look_active()
            && !crate::modules::gameinput::user_unlocked()
        {
            // SAFETY: a plain call.
            unsafe { wm::SetCursor(std::ptr::null_mut()) };
        }
    }
    (false, false)
}

extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // A close: the user's (close button, Alt+F4, window or taskbar menu),
    // or a WM_CLOSE sent to the window from outside (Task Manager's End
    // task, taskkill without /F, a tool). A console title never sees
    // either; passed on, a WM_CLOSE reaches the title's procedure, which
    // destroys the window under the swap chain and frame generation.
    if victory_gpu::closes_game_window(hwnd as usize, message, wparam) {
        end_title("window closed", Box::new(|| {}));
        return 0;
    }
    // Alt or F10 puts a window into menu mode: the system runs a modal menu
    // loop on the thread that owns the window, which is the title's. The
    // title then stops (no frames, no input) until a key ends the loop, and
    // nothing shows it, since the window has no menu bar;
    // the title aborts itself about half a minute later. A console has no window
    // menu. The mouse still opens it from the title bar.
    if message == wm::WM_SYSCOMMAND && wparam & 0xFFF0 == wm::SC_KEYMENU as usize {
        return 0;
    }
    // `VICTORY_HIDE_PAD_CURSOR=1`: stationary client-cursor hiding on pad use.
    if let Some(handled) =
        crate::modules::gameinput::handle_pad_cursor_message(hwnd, message, wparam, lparam)
    {
        return handled;
    }
    let focus_swallowed = crate::modules::gameinput::handle_focus_click(message, wparam, lparam);
    let (ui_has_mouse, ui_took) = ui_mouse(hwnd, message, wparam, lparam, focus_swallowed);
    let look_active = crate::modules::gameinput::mouse_look_active();
    let unlocked = crate::modules::gameinput::user_unlocked();
    if !focus_swallowed
        && matches!(
            message,
            wm::WM_LBUTTONDOWN
                | wm::WM_RBUTTONDOWN
                | wm::WM_MBUTTONDOWN
                | wm::WM_XBUTTONDOWN
                | wm::WM_MOUSEWHEEL
        )
    {
        crate::modules::gameinput::note_input(crate::modules::gameinput::LastInput::KeyboardMouse);
    }
    match message {
        wm::WM_INPUT
            if look_active && !ui_has_mouse && !crate::mousehook::raw_thread_active() =>
        {
            raw_mouse(lparam)
        }
        // (The low word: WA_INACTIVE is 0.)
        wm::WM_ACTIVATE => {
            let active = wparam & 0xFFFF != 0;
            sync_borderless_zorder(hwnd, active);
            if active {
                victory_gpu::streamline::notify_focus_gained();
                if look_active {
                    crate::mousehook::ensure_raw_input_thread();
                }
                mouse_input(hwnd);
                display_later(hwnd);
            } else {
                // No button-up messages are coming: clear latched / map / menu / motion state.
                crate::mapmouse::on_focus_lost();
                crate::modules::gameinput::on_focus_lost();
            }
            if look_active && !ui_has_mouse {
                keep_cursor(hwnd, active);
            }
        }
        wm::WM_SETFOCUS => {
            detach_ime(hwnd);
        }
        wm::WM_KILLFOCUS => {
            crate::mapmouse::on_focus_lost();
            crate::modules::gameinput::on_focus_lost();
        }
        wm::WM_DISPLAYCHANGE | wm::WM_DPICHANGED => {
            if DISPLAY_HWND.load(Ordering::Acquire) == hwnd as usize {
                let mode = DISPLAY_MODE.load(Ordering::Acquire);
                if mode != 0 {
                    // SAFETY: `hwnd` is our tracked top-level title window.
                    unsafe { apply_display(hwnd, mode == 2, false) };
                }
            }
            if look_active && !ui_has_mouse {
                // SAFETY: a plain query.
                let front = unsafe { wm::GetForegroundWindow() } == hwnd;
                keep_cursor(hwnd, front);
            }
        }
        wm::WM_SIZE | wm::WM_MOVE if look_active && !ui_has_mouse => {
            // SAFETY: a plain query.
            let front = unsafe { wm::GetForegroundWindow() } == hwnd;
            keep_cursor(hwnd, front);
        }
        // Cursor visibility over the client area: show arrow in UI/menus or when
        // unlocked (`F6`), hide while mouse look owns the camera.
        wm::WM_SETCURSOR if (lparam & 0xFFFF) as u32 == wm::HTCLIENT => {
            if ui_has_mouse || unlocked {
                // SAFETY: plain Win32 calls on the window thread; system arrow cursor.
                unsafe { wm::SetCursor(wm::LoadCursorW(std::ptr::null_mut(), wm::IDC_ARROW)) };
                return 1;
            }
            if look_active {
                // SAFETY: a plain call.
                unsafe { wm::SetCursor(std::ptr::null_mut()) };
                return 1;
            }
        }
        // The wheel feeds Layer 2 native weapon switching when enabled, else
        // steps the weapon / radio D-pad (open map and menus take it first).
        wm::WM_MOUSEWHEEL if look_active && !ui_took && !focus_swallowed => {
            let delta = i32::from(((wparam >> 16) as u16) as i16);
            if !crate::native_actions::note_wheel(delta) {
                crate::modules::gameinput::mouse_wheel(delta);
            }
        }
        // Live hotkeys (not key repeats).
        wm::WM_KEYDOWN if lparam & (1 << 30) == 0 => match wparam {
            // F5: toggle Force On-Foot mode (disables vehicle/aircraft remaps).
            0x74 => {
                crate::modules::gameinput::toggle_force_on_foot();
            }
            // F6: toggle manual cursor unlock.
            0x75 => {
                let now_unlocked = crate::modules::gameinput::toggle_cursor_unlock();
                if now_unlocked {
                    // SAFETY: plain Win32 calls on the window thread.
                    unsafe {
                        wm::ClipCursor(std::ptr::null());
                        wm::SetCursor(wm::LoadCursorW(std::ptr::null_mut(), wm::IDC_ARROW));
                    }
                } else if look_active && !ui_has_mouse {
                    // SAFETY: plain Win32 calls on the window thread.
                    let front = unsafe { wm::GetForegroundWindow() } == hwnd;
                    keep_cursor(hwnd, front);
                    if front {
                        // SAFETY: a plain call.
                        unsafe { wm::SetCursor(std::ptr::null_mut()) };
                    }
                }
            }
            // F7: toggle first-person view while its hook is in.
            0x76 => {
                crate::firstperson::toggle();
            }
            // F8: cycle vehicle camera auto-center while hooked.
            0x77 => {
                if crate::vehicle::auto_center_hook_active() {
                    crate::vehicle::cycle_auto_center();
                }
            }
            // `[` / `]`: adjust direct camera aim sensitivity by -/+ 15%.
            0xDB if crate::mousehook::active() && !ui_has_mouse && !unlocked => {
                let sens = crate::mousehook::adjust_sensitivity(1.0 / 1.15);
                tracing::info!(aim_sensitivity = sens, "aim sensitivity decreased ([)");
            }
            0xDD if crate::mousehook::active() && !ui_has_mouse && !unlocked => {
                let sens = crate::mousehook::adjust_sensitivity(1.15);
                tracing::info!(aim_sensitivity = sens, "aim sensitivity increased (])");
            }
            _ => {}
        },
        // The system dark/light theme changed: re-apply the title bar theme.
        wm::WM_SETTINGCHANGE => crate::modules::theme::apply_for_setting(hwnd, lparam),
        _ if !focus_swallowed && !ui_has_mouse => {
            crate::modules::gameinput::note_button(message, wparam);
        }
        _ => {}
    }
    // SAFETY: the procedure `hook` stored, called the way the system would.
    unsafe {
        let title = wm::GetPropW(hwnd, TITLE_PROC);
        if message == wm::WM_NCDESTROY {
            if DISPLAY_HWND.load(Ordering::Acquire) == hwnd as usize {
                DISPLAY_HWND.store(0, Ordering::Release);
                DISPLAY_MODE.store(0, Ordering::Release);
            }
            wm::RemovePropW(hwnd, TITLE_PROC);
        }
        let title = std::mem::transmute::<*mut c_void, wm::WNDPROC>(title);
        wm::CallWindowProcW(title, hwnd, message, wparam, lparam)
    }
}

static ENDING: AtomicBool = AtomicBool::new(false);

/// Whether final shutdown has started, including the title's suspend callbacks.
pub fn title_ending() -> bool {
    ENDING.load(Ordering::Acquire)
}

/// The window the picture is shown in is gone (`victory_gpu::on_window_gone`:
/// destroyed under the swap chain): the title ends as on a close, with no
/// `std::process::exit`, whose DLL teardown would run under the frame
/// generation threads (ported from VODKA v0.7.0, GPL-3.0-or-later).
pub fn window_gone(_hwnd: usize) {
    end_title("window gone", Box::new(|| {}));
}

/// Stop accepting async saves and drain pending commits while the save
/// workers are still running. Call only when the title is ending.
pub fn drain_saves() {
    super::xgamesave::shutdown();
}

/// Hooks that run once when an orderly shutdown begins. `end` runs them
/// before `TerminateProcess`, which skips any cleanup that would otherwise
/// run after `run` returns.
static ORDERLY_SHUTDOWN: Mutex<Vec<Box<dyn FnOnce() + Send>>> = Mutex::new(Vec::new());
static ORDERLY_SHUTDOWN_RAN: AtomicBool = AtomicBool::new(false);

/// Registers `hook` to run once when an orderly shutdown begins, before the
/// process terminates. A hook runs on the thread that ends the title; keep
/// it quick and non-panicking. Register before the title can end: a hook
/// registered after the shutdown began never runs.
pub fn on_orderly_shutdown(hook: Box<dyn FnOnce() + Send>) {
    ORDERLY_SHUTDOWN
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(hook);
}

/// Runs the registered orderly-shutdown hooks, each exactly once, in
/// registration order. `end` and `kernel::exit`/`TerminateProcess` call this
/// before terminating the process; separate so tests can exercise it safely.
pub fn run_orderly_shutdown_hooks() {
    if ORDERLY_SHUTDOWN_RAN.swap(true, Ordering::SeqCst) {
        return;
    }
    let hooks = std::mem::take(
        &mut *ORDERLY_SHUTDOWN
            .lock()
            .unwrap_or_else(|e| e.into_inner()),
    );
    for hook in hooks {
        hook();
    }
}

/// Suspends the title as the console does when it ends it, runs `then`
/// (once), then ends the process. Returns at once; later calls do nothing.
pub(crate) fn end_title(why: &'static str, then: Box<dyn FnOnce() + Send>) {
    if ENDING.swap(true, Ordering::SeqCst) {
        return;
    }
    tracing::info!(
        constrained = CONSTRAINED.len(),
        routines = ROUTINES.len(),
        "{why}: suspending the title"
    );
    victory_gpu::log_defrag_counters();
    // Whoever comes first (the routines or the deadline) runs `then`; the
    // other waits for it, so the process never ends halfway through.
    let then = std::sync::Arc::new(Mutex::new(Some(then)));
    let finish = move |how: &str| {
        let mut then = then.lock().unwrap_or_else(|e| e.into_inner());
        tracing::info!("{how}; ending the title");
        if let Some(then) = then.take() {
            // Suspend routines can submit saves. Drain before relaunch or
            // termination even when the suspend deadline won the race.
            drain_saves();
            then();
        }
        end();
    };
    let late = finish.clone();
    // Not on the calling thread: titles hand the suspend to their window
    // thread and wait for it inside the routine.
    let _ = std::thread::Builder::new()
        .name("victory-suspend".into())
        .spawn(move || {
            crate::title_thread();
            constrain_then_suspend(&CONSTRAINED, &ROUTINES);
            finish("title suspended");
        });
    std::thread::spawn(move || {
        std::thread::sleep(SUSPEND_DEADLINE);
        late("title did not finish suspending in time");
    });
}

/// Runs the constrained-change routines (constrained), then the suspend
/// routines (quiesced), as the console does when it suspends a title.
fn constrain_then_suspend(constrain: &Notifications, suspend: &Notifications) {
    constrain.notify(1);
    suspend.notify(1);
}

/// Set in the environment of a relaunched `victory`: an inherited handle
/// of the process it replaces.
const RELAUNCHED_FROM: &str = "VICTORY_RELAUNCHED_FROM";

/// Starts `victory` again with `args` (after the title has suspended); the
/// new process waits until this one has ended.
pub(crate) fn relaunch(args: Vec<std::ffi::OsString>) {
    use windows_sys::Win32::Foundation::{
        CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE,
    };
    let mut me: HANDLE = std::ptr::null_mut();
    // SAFETY: an inheritable duplicate of our own process handle.
    let duplicated = unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            GetCurrentProcess(),
            GetCurrentProcess(),
            &mut me,
            0,
            1,
            DUPLICATE_SAME_ACCESS,
        )
    } != 0;
    let spawned = std::env::current_exe().and_then(|exe| {
        let mut command = std::process::Command::new(exe);
        command.args(&args);
        if duplicated {
            command.env(RELAUNCHED_FROM, (me as usize).to_string());
        }
        command.spawn()
    });
    match spawned {
        Ok(child) => tracing::info!(pid = child.id(), ?args, "relaunched"),
        Err(e) => tracing::warn!(%e, "relaunch failed; the title just ends"),
    }
    if duplicated && !me.is_null() {
        // SAFETY: our duplicate handle; the child already inherited its copy.
        unsafe { CloseHandle(me) };
    }
}

/// With `VICTORY_DPI_AWARE=1` (off by default): this process is made per-monitor
/// DPI aware (v2) before it makes any window or asks about a monitor.
///
/// Without it Windows scales the whole process on a desktop scaled above 100 %:
/// the title's window, its swap chain and every size the process is told are
/// in scaled ("logical") pixels, and Windows stretches the finished picture to
/// the screen. With it, sizes are the screen's own pixels.
///
/// Asked through `GetProcAddress`: Windows 10 before 1703 has no such call,
/// and then nothing changes.
pub fn dpi_aware() {
    if std::env::var_os("VICTORY_DPI_AWARE").is_none_or(|v| v != "1") {
        return;
    }
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryA};
    /// `DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2`.
    const PER_MONITOR_V2: isize = -4;
    // SAFETY: user32 is loaded in every GUI process; the function, if it is
    // there, takes one handle-sized value and returns a BOOL.
    let done = unsafe {
        let user32 = LoadLibraryA(c"user32.dll".as_ptr().cast());
        if user32.is_null() {
            false
        } else {
            match GetProcAddress(user32, c"SetProcessDpiAwarenessContext".as_ptr().cast()) {
                Some(f) => {
                    let set: unsafe extern "system" fn(isize) -> i32 = std::mem::transmute(f);
                    set(PER_MONITOR_V2) != 0
                }
                None => false,
            }
        }
    };
    if done {
        tracing::info!(
            "the process is per-monitor DPI aware (VICTORY_DPI_AWARE=1): sizes are the screen's own pixels"
        );
    } else {
        tracing::warn!(
            "VICTORY_DPI_AWARE=1: Windows did not make the process DPI aware (too old, or already set); sizes stay scaled"
        );
    }
}

/// In a relaunched `victory`: waits (30 s at most) for the process it
/// replaces to be gone, so the two never share the title's files.
pub fn wait_for_previous() {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::Threading::WaitForSingleObject;
    let Some(handle) = std::env::var(RELAUNCHED_FROM)
        .ok()
        .and_then(|h| h.parse::<usize>().ok())
    else {
        return;
    };
    // SAFETY: removing our own variable before any other thread reads it.
    unsafe { std::env::remove_var(RELAUNCHED_FROM) };
    let handle = handle as HANDLE;
    // SAFETY: the inherited process handle the previous process gave us.
    unsafe {
        WaitForSingleObject(handle, 30_000);
        CloseHandle(handle);
    }
}

fn end() {
    // Ensure pending saves are drained, orderly shutdown hooks (such as
    // safe-mode marker cleanup) run, and playtime is checkpointed before
    // `TerminateProcess` skips normal process teardown.
    drain_saves();
    run_orderly_shutdown_hooks();
    crate::playtime::checkpoint();
    // Release any stiff DualSense adaptive triggers, stop pad rumble, and stop USB haptics.
    super::gameinput::shutdown();
    // Compiled host pipelines kept for the next run.
    #[cfg(windows)]
    victory_gpu::pipeline::save_pipeline_cache();
    // SAFETY: ends this process, as the console ends a suspended title.
    unsafe { TerminateProcess(GetCurrentProcess(), 0) };
}

pub(crate) fn module() -> HleModule {
    victory_gpu::on_window_gone(window_gone);
    HleModule {
        name: "lifecycle",
        dlls: &[
            "api-ms-win-core-psm-appnotify-*",
            "ext-ms-win-rtcore-ntuser-window-*",
        ],
        exports: vec![
            hle_export!(RegisterAppStateChangeNotification),
            hle_export!(UnregisterAppStateChangeNotification),
            hle_export!(RegisterAppConstrainedChangeNotification),
            hle_export!(UnregisterAppConstrainedChangeNotification),
            hle_export!(CreateWindowExW),
            hle_export!(CreateWindowExA),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    extern "system" fn noop(_: u8, _: *mut c_void) {}

    #[test]
    fn registrations_come_and_go() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (mut a, mut b) = (0, 0);
        assert_eq!(
            RegisterAppStateChangeNotification(Some(noop), std::ptr::null_mut(), &mut a),
            0
        );
        assert_eq!(
            RegisterAppStateChangeNotification(Some(noop), std::ptr::null_mut(), &mut b),
            0
        );
        UnregisterAppStateChangeNotification(a);
        let left: Vec<_> = ROUTINES.lock().entries.iter().map(|r| r.0).collect();
        assert_eq!(left, [b]);
        UnregisterAppStateChangeNotification(b);
    }

    #[test]
    fn constrained_registrations_come_and_go() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (mut a, mut b) = (0, 0);
        assert_eq!(
            RegisterAppConstrainedChangeNotification(Some(noop), std::ptr::null_mut(), &mut a),
            0
        );
        assert_eq!(
            RegisterAppConstrainedChangeNotification(Some(noop), std::ptr::null_mut(), &mut b),
            0
        );
        assert_eq!(
            RegisterAppConstrainedChangeNotification(None, std::ptr::null_mut(), &mut a),
            ERROR_INVALID_PARAMETER
        );
        UnregisterAppConstrainedChangeNotification(a);
        let left: Vec<_> = CONSTRAINED.lock().entries.iter().map(|r| r.0).collect();
        assert_eq!(left, [b]);
        UnregisterAppConstrainedChangeNotification(b);
    }

    /// What `recording_routine` saw: (context, flag) per call, in order.
    static CALLS: Mutex<Vec<(usize, u8)>> = Mutex::new(Vec::new());

    extern "system" fn recording_routine(flag: u8, context: *mut c_void) {
        CALLS.lock().unwrap().push((context as usize, flag));
    }

    #[test]
    fn constrained_routines_run_before_suspend_routines() {
        let constrain = Notifications::new();
        let suspend = Notifications::new();
        let mut id = 0;
        for ctx in [10usize, 11] {
            assert_eq!(
                constrain.register(Some(recording_routine), ctx as *mut c_void, &mut id),
                0
            );
        }
        for ctx in [20usize, 21] {
            assert_eq!(
                suspend.register(Some(recording_routine), ctx as *mut c_void, &mut id),
                0
            );
        }
        constrain_then_suspend(&constrain, &suspend);
        assert_eq!(*CALLS.lock().unwrap(), [(10, 1), (11, 1), (20, 1), (21, 1)]);
    }

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn unregister_waits_for_in_flight_lifecycle_callbacks() {
        use std::sync::mpsc;

        struct Context {
            entered: mpsc::Sender<()>,
            release: Mutex<mpsc::Receiver<()>>,
            destroyed: AtomicBool,
            saw_destroyed: AtomicBool,
        }

        extern "system" fn slow_routine(_: u8, ctx: *mut c_void) {
            // SAFETY: points to `Context` kept alive until the test joins both threads.
            let ctx = unsafe { &*ctx.cast::<Context>() };
            let _ = ctx.entered.send(());
            let _ = ctx.release.lock().unwrap().recv();
            if ctx.destroyed.load(Ordering::Acquire) {
                ctx.saw_destroyed.store(true, Ordering::Release);
            }
        }

        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for is_constrained in [false, true] {
            let (entered_tx, entered_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let ctx = std::sync::Arc::new(Context {
                entered: entered_tx,
                release: Mutex::new(release_rx),
                destroyed: AtomicBool::new(false),
                saw_destroyed: AtomicBool::new(false),
            });
            let mut reg = 0usize;
            let raw = std::sync::Arc::as_ptr(&ctx) as *mut c_void;
            let rc = if is_constrained {
                RegisterAppConstrainedChangeNotification(Some(slow_routine), raw, &mut reg)
            } else {
                RegisterAppStateChangeNotification(Some(slow_routine), raw, &mut reg)
            };
            assert_eq!(rc, 0);

            let dispatch = std::thread::spawn(|| {
                constrain_then_suspend(&CONSTRAINED, &ROUTINES);
            });

            entered_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("callback entered");

            let (unreg_tx, unreg_rx) = mpsc::channel();
            let ctx_unreg = ctx.clone();
            let unreg = std::thread::spawn(move || {
                if is_constrained {
                    UnregisterAppConstrainedChangeNotification(reg);
                } else {
                    UnregisterAppStateChangeNotification(reg);
                }
                ctx_unreg.destroyed.store(true, Ordering::Release);
                let _ = unreg_tx.send(());
            });

            let returned_early = unreg_rx.recv_timeout(Duration::from_millis(50)).is_ok();
            let _ = release_tx.send(());
            if !returned_early {
                unreg_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("unregister completed after callback returned");
            }
            dispatch.join().unwrap();
            unreg.join().unwrap();
            assert!(
                !returned_early && !ctx.saw_destroyed.load(Ordering::Acquire),
                "unregister returned while callback was still running (constrained={is_constrained}, returned_early={returned_early}, saw_destroyed={})",
                ctx.saw_destroyed.load(Ordering::Acquire),
            );
        }
    }

    #[test]
    fn unregister_skips_unstarted_sibling_and_suspend_callbacks() {
        struct UnregOther {
            called: AtomicBool,
            targets: [(bool, AtomicUsize); 2],
        }
        struct Flag(AtomicBool);

        extern "system" fn unreg_siblings(_: u8, ctx: *mut c_void) {
            // SAFETY: points to `UnregOther` live for the duration of the test.
            let ctx = unsafe { &*ctx.cast::<UnregOther>() };
            ctx.called.store(true, Ordering::SeqCst);
            for (is_constrained, target) in &ctx.targets {
                let id = target.load(Ordering::Acquire);
                if id != 0 {
                    if *is_constrained {
                        UnregisterAppConstrainedChangeNotification(id);
                    } else {
                        UnregisterAppStateChangeNotification(id);
                    }
                }
            }
        }
        extern "system" fn mark_called(_: u8, ctx: *mut c_void) {
            // SAFETY: points to `Flag` live for the duration of the test.
            let flag = unsafe { &*ctx.cast::<Flag>() };
            flag.0.store(true, Ordering::SeqCst);
        }

        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let c1_ctx = UnregOther {
            called: AtomicBool::new(false),
            targets: [(true, AtomicUsize::new(0)), (false, AtomicUsize::new(0))],
        };
        let c2_ctx = Flag(AtomicBool::new(false));
        let s1_ctx = Flag(AtomicBool::new(false));
        let s2_ctx = UnregOther {
            called: AtomicBool::new(false),
            targets: [(false, AtomicUsize::new(0)), (false, AtomicUsize::new(0))],
        };
        let s3_ctx = Flag(AtomicBool::new(false));

        let (mut c1, mut c2, mut s1, mut s2, mut s3) = (0, 0, 0, 0, 0);
        assert_eq!(
            RegisterAppConstrainedChangeNotification(
                Some(unreg_siblings),
                (&raw const c1_ctx) as *mut c_void,
                &mut c1
            ),
            0
        );
        assert_eq!(
            RegisterAppConstrainedChangeNotification(
                Some(mark_called),
                (&raw const c2_ctx) as *mut c_void,
                &mut c2
            ),
            0
        );
        assert_eq!(
            RegisterAppStateChangeNotification(
                Some(mark_called),
                (&raw const s1_ctx) as *mut c_void,
                &mut s1
            ),
            0
        );
        assert_eq!(
            RegisterAppStateChangeNotification(
                Some(unreg_siblings),
                (&raw const s2_ctx) as *mut c_void,
                &mut s2
            ),
            0
        );
        assert_eq!(
            RegisterAppStateChangeNotification(
                Some(mark_called),
                (&raw const s3_ctx) as *mut c_void,
                &mut s3
            ),
            0
        );
        c1_ctx.targets[0].1.store(c2, Ordering::Release);
        c1_ctx.targets[1].1.store(s1, Ordering::Release);
        s2_ctx.targets[0].1.store(s3, Ordering::Release);

        constrain_then_suspend(&CONSTRAINED, &ROUTINES);

        UnregisterAppConstrainedChangeNotification(c1);
        UnregisterAppConstrainedChangeNotification(c2);
        UnregisterAppStateChangeNotification(s1);
        UnregisterAppStateChangeNotification(s2);
        UnregisterAppStateChangeNotification(s3);

        assert!(c1_ctx.called.load(Ordering::SeqCst));
        assert!(s2_ctx.called.load(Ordering::SeqCst));
        assert!(
            !c2_ctx.0.load(Ordering::SeqCst),
            "unregistered sibling constrained callback must not run"
        );
        assert!(
            !s1_ctx.0.load(Ordering::SeqCst),
            "suspend callback unregistered during constrained phase must not run"
        );
        assert!(
            !s3_ctx.0.load(Ordering::SeqCst),
            "unregistered sibling suspend callback must not run"
        );
    }

    #[test]
    fn self_unregister_does_not_deadlock_while_other_thread_waits_and_unrelated_returns() {
        use std::sync::mpsc;

        struct Context {
            is_constrained: bool,
            reg: AtomicUsize,
            self_unregistered: mpsc::Sender<()>,
            release: Mutex<mpsc::Receiver<()>>,
            destroyed: AtomicBool,
            saw_destroyed: AtomicBool,
        }

        extern "system" fn self_unreg_routine(_: u8, ctx: *mut c_void) {
            // SAFETY: points to `Context` kept alive until all threads join.
            let ctx = unsafe { &*ctx.cast::<Context>() };
            let reg = ctx.reg.load(Ordering::Acquire);
            if ctx.is_constrained {
                UnregisterAppConstrainedChangeNotification(reg);
            } else {
                UnregisterAppStateChangeNotification(reg);
            }
            let _ = ctx.self_unregistered.send(());
            let _ = ctx.release.lock().unwrap().recv();
            if ctx.destroyed.load(Ordering::Acquire) {
                ctx.saw_destroyed.store(true, Ordering::Release);
            }
        }

        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for is_constrained in [false, true] {
            let (self_tx, self_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let ctx = std::sync::Arc::new(Context {
                is_constrained,
                reg: AtomicUsize::new(0),
                self_unregistered: self_tx,
                release: Mutex::new(release_rx),
                destroyed: AtomicBool::new(false),
                saw_destroyed: AtomicBool::new(false),
            });
            let mut reg = 0usize;
            let raw = std::sync::Arc::as_ptr(&ctx) as *mut c_void;
            let rc = if is_constrained {
                RegisterAppConstrainedChangeNotification(Some(self_unreg_routine), raw, &mut reg)
            } else {
                RegisterAppStateChangeNotification(Some(self_unreg_routine), raw, &mut reg)
            };
            assert_eq!(rc, 0);
            ctx.reg.store(reg, Ordering::Release);

            let dispatch = std::thread::spawn(|| {
                constrain_then_suspend(&CONSTRAINED, &ROUTINES);
            });

            self_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("callback self-unregistered without deadlocking");

            UnregisterAppStateChangeNotification(0);
            UnregisterAppConstrainedChangeNotification(0);
            UnregisterAppStateChangeNotification(usize::MAX);
            UnregisterAppConstrainedChangeNotification(usize::MAX);

            let (other_tx, other_rx) = mpsc::channel();
            let ctx_other = ctx.clone();
            let other = std::thread::spawn(move || {
                if is_constrained {
                    UnregisterAppConstrainedChangeNotification(reg);
                } else {
                    UnregisterAppStateChangeNotification(reg);
                }
                ctx_other.destroyed.store(true, Ordering::Release);
                let _ = other_tx.send(());
            });

            let returned_early = other_rx.recv_timeout(Duration::from_millis(50)).is_ok();
            let _ = release_tx.send(());
            if !returned_early {
                other_rx
                    .recv_timeout(Duration::from_secs(5))
                    .expect("other thread's unregister finished after callback returned");
            }
            dispatch.join().unwrap();
            other.join().unwrap();
            assert!(
                !returned_early && !ctx.saw_destroyed.load(Ordering::Acquire),
                "other thread's unregister returned while self-unregistered callback was still running (constrained={is_constrained})",
            );
        }
    }

    #[test]
    fn oversized_windows_shrink_to_the_screen() {
        let area = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        assert_eq!(fit_into(&area, 3840, 2160), (1848, 1040));
        assert_eq!(fit_into(&area, 1280, 720), (1280, 720));
        assert_eq!(
            fit_into(&area, wm::CW_USEDEFAULT, 0),
            (wm::CW_USEDEFAULT, 0)
        );
    }

    #[test]
    fn configured_window_limit_fits_4k_into_1080p() {
        let area = RECT {
            left: 100,
            top: 50,
            right: 2660,
            bottom: 1490,
        };
        assert_eq!(fit_with_limit(&area, 3840, 2160, Some((1920, 1080))), (1920, 1080));
        assert_eq!(fit_with_limit(&area, 640, 480, Some((1920, 1080))), (640, 480));
        assert_eq!(fit_with_limit(&area, 3840, 2160, None), (2560, 1440));
    }

    #[test]
    fn configured_window_limit_still_respects_the_work_area() {
        let area = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        assert_eq!(fit_with_limit(&area, 3840, 2160, Some((2560, 1440))), (1848, 1040));
        assert_eq!(
            fit_with_limit(&area, wm::CW_USEDEFAULT, 0, Some((1920, 1080))),
            (wm::CW_USEDEFAULT, 0)
        );
    }

    #[test]
    fn configured_window_limit_preserves_non_widescreen_proportions() {
        let area = RECT {
            left: 0,
            top: 0,
            right: 2560,
            bottom: 1440,
        };
        assert_eq!(fit_with_limit(&area, 1600, 1200, Some((1920, 1080))), (1440, 1080));
    }

    #[test]
    fn window_limit_requires_two_positive_dimensions() {
        assert_eq!(parse_window_limit("1920x1080"), Some((1920, 1080)));
        assert_eq!(parse_window_limit(" 1920 X 1080 "), Some((1920, 1080)));
        for bad in [
            "",
            "1920",
            "0x1080",
            "1920x0",
            "-1x1080",
            "1920x-1",
            "1920x1080x2",
            "2147483648x1080",
        ] {
            assert_eq!(parse_window_limit(bad), None, "{bad}");
        }
    }

    #[test]
    fn hooked_windows_still_reach_the_title_procedure() {
        let null = std::ptr::null_mut();
        let hwnd = CreateWindowExW(
            0,
            w!("STATIC"),
            w!("before"),
            0,
            0,
            0,
            10,
            10,
            null,
            null,
            null,
            std::ptr::null(),
        );
        assert!(!hwnd.is_null());
        let mut text = [0u16; 16];
        // SAFETY: our window; the buffer holds 16 characters.
        unsafe {
            wm::SetWindowTextW(hwnd, w!("after"));
            let n = wm::GetWindowTextW(hwnd, text.as_mut_ptr(), 16);
            assert_eq!(String::from_utf16_lossy(&text[..n as usize]), "after");
            assert!(!wm::GetPropW(hwnd, TITLE_PROC).is_null());
            wm::DestroyWindow(hwnd);
        }
    }

    thread_local! {
        /// The system commands `recording` received, low four bits cleared.
        static COMMANDS: std::cell::RefCell<Vec<usize>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    /// Stands in for a title's procedure: notes system commands and acts
    /// on none of them (no menu loop, no minimising).
    extern "system" fn recording(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if message == wm::WM_SYSCOMMAND {
            COMMANDS.with(|c| c.borrow_mut().push(wparam & 0xFFF0));
            return 0;
        }
        // SAFETY: the system's default procedure, called as the system would.
        unsafe { wm::DefWindowProcW(hwnd, message, wparam, lparam) }
    }

    #[test]
    fn the_keyboard_menu_never_reaches_the_title() {
        let null = std::ptr::null_mut();
        let hwnd = CreateWindowExW(
            0,
            w!("STATIC"),
            w!("menu"),
            0,
            0,
            0,
            10,
            10,
            null,
            null,
            null,
            std::ptr::null(),
        );
        assert!(!hwnd.is_null());
        // SAFETY: our window, owned by this thread, so each message is
        // handled before SendMessageW returns. `recording` stands in for the
        // title's procedure and the original is put back before the window
        // is destroyed.
        unsafe {
            let title = wm::GetPropW(hwnd, TITLE_PROC);
            wm::SetPropW(hwnd, TITLE_PROC, recording as *const () as *mut c_void);
            let command = |c: u32, key: u8| {
                wm::SendMessageW(hwnd, wm::WM_SYSCOMMAND, c as usize, LPARAM::from(key))
            };
            command(wm::SC_KEYMENU, 0); // Alt or F10
            command(wm::SC_KEYMENU, b' '); // Alt+Space
            command(wm::SC_KEYMENU | 1, 0); // the low bits are the system's
            command(wm::SC_MINIMIZE, 0);
            wm::SetPropW(hwnd, TITLE_PROC, title);
            wm::DestroyWindow(hwnd);
        }
        let seen = COMMANDS.with(|c| c.borrow().clone());
        assert_eq!(seen, [wm::SC_MINIMIZE as usize]);
    }

    #[test]
    fn orderly_shutdown_hooks_run_in_order_and_only_once() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let order = std::sync::Arc::new(Mutex::new(Vec::<u32>::new()));
        let o1 = order.clone();
        on_orderly_shutdown(Box::new(move || o1.lock().unwrap().push(1)));
        let o2 = order.clone();
        on_orderly_shutdown(Box::new(move || o2.lock().unwrap().push(2)));
        run_orderly_shutdown_hooks();
        let o3 = order.clone();
        on_orderly_shutdown(Box::new(move || o3.lock().unwrap().push(3)));
        run_orderly_shutdown_hooks();
        assert_eq!(*order.lock().unwrap(), [1, 2]);
    }
}
