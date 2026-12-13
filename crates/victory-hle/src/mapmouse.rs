//! The mouse on the title's world map, for build 1.0.2.1 only (RVAs from the
//! preferred base `0x140000000`; every hook and helper waits for its prologue
//! to match that build's bytes, so another build gets no hook).
//!
//! Opt-in: `VICTORY_MAP_MOUSE=full` (cursor, click, drag and wheel) or `wheel`
//! (the wheel alone). Unset, `0` or anything else leaves the map as it was.
//! Mouse-and-keyboard look must be on as well (`VICTORY_CONTROLS_FILE` with
//! `mouse` not `0`, or `VICTORY_MOUSE_LOOK=1`).
//!
//! Ported from Darner (`crates/darner-hle/src/mousehook.rs` and
//! `modules/gameinput.rs`, GPL-3.0, TrustNo1, git.gtahub.st/trustno1/Darner,
//! release v2026.12.04.01) via larp-main (`crates/larp-hle/src/mapmouse.rs`,
//! GPL-3.0-or-later): the map hooks, the map's share of the window's mouse
//! state, and its clicks as short pad pulses. Not ported: the virtual-HUD
//! hover-coordinate hook (no virtual stage of ours) and the touchpad pan and
//! pinch (no touchpad map gestures of ours).
//!
//! While the map is open and takes the mouse (`full`), `lifecycle` lets the
//! capture go (the cursor is unclipped and shown again) and takes it back when
//! the map closes, and:
//! - the map's own cursor follows the Windows cursor;
//! - a left click (no drag) presses A: a waypoint where the cursor is, or the
//!   blip under it;
//! - left or middle drag pans the map 1:1 under the cursor
//!   (`VICTORY_MAP_DRAG_SENS`, 2.5 by default);
//! - the wheel zooms around the cursor (`VICTORY_MAP_WHEEL_INVERT=1` turns it
//!   around); in an interior, wheel down leaves the interior view;
//! - a middle click presses X, a right click B (back), the side buttons LB and RB.
//!
//! `VICTORY_MAP_MOUSE=wheel` keeps only the wheel: the mouse is not let go, no
//! cursor shows, moving the mouse does nothing on the map, the map is moved
//! with the keys, and each wheel notch zooms as a trigger press does. The
//! buttons keep their pad buttons, as in play (LMB / RMB: the triggers).
//!
//! Hooks: `MapInputHandler` update / bind / unbind / destructor (which
//! handler is live), the call that fetches the handler's `MapCam` (where the
//! cursor, drag and zoom are applied, on the title's own map thread), and
//! the call that centres the map's cursor (kept where the mouse is).

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::Instant;

use victory_loader::callhook::{self, Regs};
use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::UI::WindowsAndMessaging as wm;

use crate::modules::gameinput;

/// What the map's clicks press on the pad in one poll (`gameinput` turns it into pad bits).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct MapPad {
    pub(crate) a: bool,
    pub(crate) b: bool,
    pub(crate) x: bool,
    pub(crate) left_shoulder: bool,
    pub(crate) right_shoulder: bool,
    pub(crate) left_trigger: bool,
    pub(crate) right_trigger: bool,
}

const PREFERRED: usize = 0x1_4000_0000;

const MAP_MGR: usize = 0x074f_c260;
const MAP_INPUT_HANDLER_VTABLE: usize = 0x061b_ae50;
const MAP_UPDATE_ENTRY: usize = 0x0232_2ea0;
const MAP_UPDATE_PROLOGUE: [u8; 8] = [0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54];
const MAP_BIND_INPUT: usize = 0x0232_3df0;
const MAP_BIND_PROLOGUE: [u8; 7] = [0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x40];
const MAP_UNBIND_INPUT: usize = 0x0232_2a20;
const MAP_UNBIND_PROLOGUE: [u8; 5] = [0x56, 0x48, 0x83, 0xec, 0x20];
const MAP_UNBIND_CHECK: [u8; 10] = [0x56, 0x48, 0x83, 0xec, 0x20, 0x48, 0x83, 0x79, 0x48, 0x00];
const MAP_DTOR_ENTRY: usize = 0x0232_2dc0;
const MAP_DTOR_PROLOGUE: [u8; 6] = [0x56, 0x57, 0x48, 0x83, 0xec, 0x28];
const MAP_GET_CAM_SITE: usize = 0x0232_2ec3;
const MAP_GET_CAM_TARGET: usize = 0x0232_4020;
const MAP_CENTER_CURSOR_SITE: usize = 0x0232_3392;
const MAP_ADD_TARGET_DELTA: usize = 0x022d_aac0;
const MAP_ADD_TARGET_DELTA_PROLOGUE: [u8; 5] = [0x56, 0x48, 0x83, 0xec, 0x60];
const MAP_ZOOM_STEP_PIVOT: usize = 0x022d_af20;
const MAP_ZOOM_STEP_PIVOT_PROLOGUE: [u8; 12] = [
    0x48, 0x83, 0xec, 0x28, 0x48, 0x83, 0xb9, 0xc0, 0x01, 0x00, 0x00, 0x00,
];
const MAP_SCREEN_NORM_TO_WORLD: usize = 0x022d_a8c0;
const MAP_SCREEN_NORM_TO_WORLD_PROLOGUE: [u8; 8] = [0x56, 0x48, 0x83, 0xec, 0x30, 0x48, 0x89, 0xce];
const MAP_SET_INTERIOR_MODE: usize = 0x022d_a980;
const MAP_SET_INTERIOR_MODE_PROLOGUE: [u8; 8] = [0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x20, 0x48];
const MAP_ON_DRAG_POST: usize = 0x022c_9be0;
const MAP_ON_DRAG_POST_PROLOGUE: [u8; 8] = [0x56, 0x48, 0x83, 0xec, 0x40, 0xc4, 0xe2, 0x79];
const MAP_SET_CURSOR_NORM: usize = 0x0232_46d0;
const MAP_SET_CURSOR_NORM_PROLOGUE: [u8; 8] = [0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x50, 0xc5];
const MAP_INIT_CURSOR: usize = 0x0232_4060;
const MAP_INIT_CURSOR_PROLOGUE: [u8; 8] = [0x56, 0x57, 0x48, 0x83, 0xec, 0x48, 0x48, 0x89];
const MAP_SET_CURSOR_ACTIVE: usize = 0x0232_40c0;
const MAP_SET_CURSOR_ACTIVE_PROLOGUE: [u8; 8] = [0x48, 0x81, 0xc1, 0x59, 0x01, 0x00, 0x00, 0x45];
const MAP_MARK_PANNED: usize = 0x0232_4120;
const MAP_MARK_PANNED_PROLOGUE: [u8; 8] = [0x38, 0x91, 0x5b, 0x01, 0x00, 0x00, 0x75, 0x01];
const MAP_MGR_RESET_IDLE: usize = 0x022d_dfc0;
const MAP_MGR_RESET_IDLE_PROLOGUE: [u8; 8] = [0xc7, 0x81, 0xb8, 0x04, 0x00, 0x00, 0x00, 0x00];
/// The map counts as open while its handler updated this recently.
const MAP_UPDATE_STALE_US: u64 = 250_000;

const DEFAULT_MAP_DRAG_SENS: f32 = 2.5;
const MIN_MAP_DRAG_SENS: f32 = 0.05;
const MAX_MAP_DRAG_SENS: f32 = 50.0;
/// A press moves this far (squared, client pixels) before it is a drag.
const MAP_DRAG_THRESHOLD_SQ: i32 = 16;
/// A pulsed button is held at least this long and for this many polls of the pad.
const PULSE_MIN_US: u64 = 60_000;
const PULSE_MIN_POLLS: u32 = 2;
const PULSE_MAX_US: u64 = 150_000;

/// The prologues each group of hooks needs, with their RVAs: nothing of a
/// group is placed unless every one of them is there.
const HANDLER_SITES: [(usize, &[u8]); 3] = [
    (MAP_UPDATE_ENTRY, &MAP_UPDATE_PROLOGUE),
    (MAP_BIND_INPUT, &MAP_BIND_PROLOGUE),
    (MAP_DTOR_ENTRY, &MAP_DTOR_PROLOGUE),
];
const PAN_SITES: [(usize, &[u8]); 1] = [(MAP_ADD_TARGET_DELTA, &MAP_ADD_TARGET_DELTA_PROLOGUE)];
const ZOOM_SITES: [(usize, &[u8]); 1] = [(MAP_ZOOM_STEP_PIVOT, &MAP_ZOOM_STEP_PIVOT_PROLOGUE)];
const RAYCAST_SITES: [(usize, &[u8]); 1] = [(
    MAP_SCREEN_NORM_TO_WORLD,
    &MAP_SCREEN_NORM_TO_WORLD_PROLOGUE,
)];
const HELPER_SITES: [(usize, &[u8]); 7] = [
    (MAP_SET_INTERIOR_MODE, &MAP_SET_INTERIOR_MODE_PROLOGUE),
    (MAP_ON_DRAG_POST, &MAP_ON_DRAG_POST_PROLOGUE),
    (MAP_SET_CURSOR_NORM, &MAP_SET_CURSOR_NORM_PROLOGUE),
    (MAP_INIT_CURSOR, &MAP_INIT_CURSOR_PROLOGUE),
    (MAP_SET_CURSOR_ACTIVE, &MAP_SET_CURSOR_ACTIVE_PROLOGUE),
    (MAP_MARK_PANNED, &MAP_MARK_PANNED_PROLOGUE),
    (MAP_MGR_RESET_IDLE, &MAP_MGR_RESET_IDLE_PROLOGUE),
];

/// What the mouse does on the world map (`VICTORY_MAP_MOUSE`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MapMouse {
    /// Unset, `0` or anything unknown: nothing; the map is left as it was.
    Off,
    /// `wheel`: only the wheel, which zooms as the triggers do. The mouse stays
    /// captured (no cursor), its buttons press what they press in play, and
    /// the map is moved with the keys.
    Wheel,
    /// `full`: cursor, click, drag and wheel; the capture is let go.
    Full,
}

/// Opt-in: `full|1|on|true` takes the whole mouse, `wheel` the wheel alone,
/// anything else (and no variable at all) leaves the map alone.
fn map_mouse(value: Option<&str>) -> MapMouse {
    match value.map(|v| v.trim().to_ascii_lowercase()) {
        Some(v) if v == "full" || v == "1" || v == "on" || v == "true" => MapMouse::Full,
        Some(v) if v == "wheel" => MapMouse::Wheel,
        _ => MapMouse::Off,
    }
}

/// The wheel's direction, turned around with `VICTORY_MAP_WHEEL_INVERT=1`.
fn wheel_invert(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.trim() == "1")
}

/// The drag's direction, turned around with `VICTORY_MAP_DRAG_INVERT=1`.
fn drag_invert(value: Option<&str>) -> bool {
    value.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "on" | "true" | "yes"
        )
    })
}

/// `VICTORY_MAP_DRAG_SENS`: client pixels to world units, 2.5 by default.
fn drag_sens(value: Option<&str>) -> f32 {
    value
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(DEFAULT_MAP_DRAG_SENS)
        .clamp(MIN_MAP_DRAG_SENS, MAX_MAP_DRAG_SENS)
}

static MODE: LazyLock<MapMouse> =
    LazyLock::new(|| map_mouse(std::env::var("VICTORY_MAP_MOUSE").ok().as_deref()));
/// Whether mouse cursor/clicks/drag/wheel drive the world map.
static ON: LazyLock<bool> = LazyLock::new(|| gameinput::mnk_enabled() && *MODE != MapMouse::Off);
/// Whether the `MapInputHandler` / `MapCam` hooks should be installed (mouse
/// on map, or PlayStation capacitive touchpad map pan/pinch-zoom).
static HOOKS_ON: LazyLock<bool> =
    LazyLock::new(|| *ON || gameinput::playstation_touchpad_map_enabled());
/// Virtual pixel scale used only when `RAYCAST_OK` is false for touchpad pan fallback.
const TOUCHPAD_MAP_PX: f32 = 1280.0;
static WHEEL_INVERT: LazyLock<bool> =
    LazyLock::new(|| wheel_invert(std::env::var("VICTORY_MAP_WHEEL_INVERT").ok().as_deref()));
static DRAG_INVERT: LazyLock<bool> =
    LazyLock::new(|| drag_invert(std::env::var("VICTORY_MAP_DRAG_INVERT").ok().as_deref()));
static DRAG_SENS: LazyLock<f32> =
    LazyLock::new(|| drag_sens(std::env::var("VICTORY_MAP_DRAG_SENS").ok().as_deref()));

/// The image, once the map hooks are in (0: not hooked).
static BASE: AtomicUsize = AtomicUsize::new(0);
static MAP_CAM_AFTER: AtomicUsize = AtomicUsize::new(0);
static LIVE_MAP_HANDLER: AtomicUsize = AtomicUsize::new(0);
static LIVE_MAP_CAM: AtomicUsize = AtomicUsize::new(0);
static LAST_MAP_UPDATE_US: AtomicU64 = AtomicU64::new(0);
static ZOOM_OK: AtomicBool = AtomicBool::new(false);
static HELPERS_OK: AtomicBool = AtomicBool::new(false);
static RAYCAST_OK: AtomicBool = AtomicBool::new(false);
static LOGGED_ACTIVE: AtomicBool = AtomicBool::new(false);
static LOGGED_DRAG: AtomicBool = AtomicBool::new(false);
static LOGGED_ZOOM: AtomicBool = AtomicBool::new(false);

/// The Windows cursor over the window, as a share of its client area.
static CURSOR_NX: AtomicU32 = AtomicU32::new(0x3f00_0000);
static CURSOR_NY: AtomicU32 = AtomicU32::new(0x3f00_0000);
/// The mouse has moved on the open map: the map's cursor follows it.
static CURSOR_ACTIVE: AtomicBool = AtomicBool::new(false);
static WHEEL_DELTA: AtomicI32 = AtomicI32::new(0);
static DRAG_STEP: Mutex<Option<DragStep>> = Mutex::new(None);
static UI: Mutex<Ui> = Mutex::new(Ui::new());

thread_local! {
    /// Calls of the `MapCam` getter under way on this thread: their real return.
    static MAP_CAM_CALLS: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn now_us() -> u64 {
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    START.elapsed().as_micros() as u64 + 1
}

fn ptr_ok(at: u64) -> bool {
    at >= 0x1_0000 && (at >> 47) == 0 && (at & 3) == 0
}

/// The mapped image's size, from its headers: `e_lfanew` at 0x3c, and the
/// 64-bit optional header's `SizeOfImage` at NT headers + 0x50.
fn image_size(base: usize) -> usize {
    // SAFETY: a mapped image keeps its headers.
    unsafe {
        let nt = base + ((base + 0x3c) as *const u32).read_unaligned() as usize;
        ((nt + 0x50) as *const u32).read_unaligned() as usize
    }
}

/// Whether an image of `size` bytes at `base` has `expected` at `rva`.
fn bytes_match_in(base: usize, size: usize, rva: usize, expected: &[u8]) -> bool {
    rva.checked_add(expected.len())
        .is_some_and(|end| end <= size)
        // SAFETY: inside the image of `size` bytes.
        && unsafe { std::slice::from_raw_parts((base + rva) as *const u8, expected.len()) } == expected
}

fn bytes_match(base: usize, rva: usize, expected: &[u8]) -> bool {
    bytes_match_in(base, image_size(base), rva, expected)
}

/// What an image's bytes allow: each group of hooks is placed only when every
/// prologue it needs is there. The two call sites are checked by
/// `callhook::redirect_call` itself, which refuses anything but that call.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Allowed {
    /// `MapInputHandler` update / bind / destructor (which handler is live).
    handler: bool,
    /// `MapCam::AddTargetDelta`: without it clicks alone work.
    pan: bool,
    /// `MapCam::ZoomStepPivot`: without it the wheel presses the triggers.
    zoom: bool,
    /// The map's screen-to-world: without it the drag falls back to pixels.
    raycast: bool,
    /// The cursor, interior, idle and "panned" helpers.
    helpers: bool,
}

fn allowed_in(base: usize, size: usize) -> Allowed {
    let ok = |sites: &[(usize, &[u8])]| {
        sites
            .iter()
            .all(|&(rva, expected)| bytes_match_in(base, size, rva, expected))
    };
    Allowed {
        handler: ok(&HANDLER_SITES),
        pan: ok(&PAN_SITES),
        zoom: ok(&ZOOM_SITES),
        raycast: ok(&RAYCAST_SITES),
        helpers: ok(&HELPER_SITES),
    }
}

#[repr(C, align(16))]
#[derive(Clone, Copy, Default)]
struct AlignedVec4([f32; 4]);

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct DragStep {
    prev_norm: [f32; 2],
    cur_norm: [f32; 2],
    dx_px: i32,
    dy_px: i32,
}

fn cursor_norm() -> [f32; 2] {
    [
        f32::from_bits(CURSOR_NX.load(Ordering::Relaxed)),
        f32::from_bits(CURSOR_NY.load(Ordering::Relaxed)),
    ]
}

// ---------------------------------------------------------------------------
// The title's map.
// ---------------------------------------------------------------------------

unsafe fn widget_from_holder(holder: u64) -> Option<u64> {
    if !ptr_ok(holder) {
        return None;
    }
    // SAFETY: a validated widget holder (`0x14530dc70` reads `+0x10`), guarded via `memcheck`.
    let w = unsafe { crate::memcheck::read::<u64>((holder + 0x10) as usize)? };
    ptr_ok(w).then_some(w)
}

unsafe fn is_widget_visible(w: u64) -> bool {
    if !ptr_ok(w) {
        return false;
    }
    // SAFETY: a validated `fwuiWidget*`: vtable pointer and visibility bytes,
    // guarded through `memcheck`.
    unsafe {
        let Some(vtbl) = crate::memcheck::read::<u64>(w as usize) else {
            return false;
        };
        if !ptr_ok(vtbl) {
            return false;
        }
        let Some(flags) = crate::memcheck::read::<u32>((w + 0x148) as usize) else {
            return false;
        };
        (flags & 0x400) == 0
            && crate::memcheck::read::<u8>((w + 0x153) as usize) == Some(1)
            && crate::memcheck::read::<u8>((w + 0x155) as usize) == Some(1)
    }
}

/// `handler` is the map's input handler, active and bound to input.
unsafe fn is_map_handler_bound(base: usize, handler: u64) -> bool {
    if base == 0 || !ptr_ok(handler) {
        return false;
    }
    // SAFETY: pointer-validated; vtable `0x1461bae50`, the root behaviour's
    // active byte (`+0x3c`) and live input binding (`+0x48`), guarded via `memcheck`.
    unsafe {
        if crate::memcheck::read::<u64>(handler as usize)
            != Some((base + MAP_INPUT_HANDLER_VTABLE) as u64)
        {
            return false;
        }
        if crate::memcheck::read::<u8>((handler + 0x3c) as usize).unwrap_or(0) == 0 {
            return false;
        }
        crate::memcheck::read::<u64>((handler + 0x48) as usize).is_some_and(ptr_ok)
    }
}

unsafe fn is_map_active_at(base: usize, handler: u64, map_cam_override: u64, recent_update: bool) -> bool {
    // SAFETY: the caller's base; pointers validated before each read.
    if !recent_update || !unsafe { is_map_handler_bound(base, handler) } {
        return false;
    }
    // SAFETY: `handler` was validated above, the `MapCam` is checked as a
    // visible widget with a viewport context at `+0x1c0`, guarded via `memcheck`.
    unsafe {
        let map_cam = if ptr_ok(map_cam_override) && (map_cam_override & 0x0f) == 0 {
            map_cam_override
        } else {
            let Some(holder) = crate::memcheck::read::<u64>((handler + 0x30) as usize) else {
                return false;
            };
            match widget_from_holder(holder) {
                Some(cam) => cam,
                None => return false,
            }
        };
        is_widget_visible(map_cam)
            && crate::memcheck::read::<u64>((map_cam + 0x1c0) as usize).is_some_and(ptr_ok)
    }
}

/// Whether the title's interactive world map is open and updating.
pub fn is_map_active() -> bool {
    let base = BASE.load(Ordering::Acquire);
    if base == 0 {
        return false;
    }
    let handler = LIVE_MAP_HANDLER.load(Ordering::Acquire) as u64;
    let map_cam = LIVE_MAP_CAM.load(Ordering::Acquire) as u64;
    let last = LAST_MAP_UPDATE_US.load(Ordering::Acquire);
    let recent = last != 0 && now_us().saturating_sub(last) <= MAP_UPDATE_STALE_US;
    // SAFETY: `BASE` is set only for the matching build.
    unsafe { is_map_active_at(base, handler, map_cam, recent) }
}

/// Whether the map mouse is on and its hooks are in.
pub(crate) fn active() -> bool {
    *ON && BASE.load(Ordering::Acquire) != 0
}

/// Whether the map takes only the wheel (`VICTORY_MAP_MOUSE=wheel`): the mouse
/// is not let go when the map opens.
pub(crate) fn wheel_only() -> bool {
    *ON && *MODE == MapMouse::Wheel
}

/// Whether the open map has the whole mouse now (`full`): the cursor is free,
/// raw motion is not the camera's and the mouse buttons are the map's clicks.
pub(crate) fn has_mouse() -> bool {
    active() && !wheel_only() && is_map_active()
}

/// Whether the open map takes the wheel now (both modes): the weapon wheel
/// must not step the D-pad meanwhile.
pub(crate) fn takes_wheel() -> bool {
    active() && is_map_active()
}

fn forget_map() {
    LIVE_MAP_HANDLER.store(0, Ordering::Release);
    LIVE_MAP_CAM.store(0, Ordering::Release);
    LAST_MAP_UPDATE_US.store(0, Ordering::Release);
    CURSOR_ACTIVE.store(false, Ordering::Relaxed);
}

unsafe extern "C" fn map_update_entered(regs: *mut Regs) {
    // SAFETY: `callhook`'s saved volatile registers.
    let handler = unsafe { (*regs).rcx };
    let _ = std::panic::catch_unwind(|| {
        let base = BASE.load(Ordering::Acquire);
        if base == 0 || !ptr_ok(handler) {
            return;
        }
        // SAFETY: pointer-validated; vtable checked through `memcheck` before the binding.
        unsafe {
            if crate::memcheck::read::<u64>(handler as usize)
                != Some((base + MAP_INPUT_HANDLER_VTABLE) as u64)
            {
                return;
            }
            if is_map_handler_bound(base, handler) {
                LIVE_MAP_HANDLER.store(handler as usize, Ordering::Release);
                LAST_MAP_UPDATE_US.store(now_us(), Ordering::Release);
            } else if LIVE_MAP_HANDLER.load(Ordering::Relaxed) == handler as usize {
                forget_map();
            }
        }
    });
}

unsafe extern "C" fn map_bind_entered(regs: *mut Regs) {
    // SAFETY: `callhook`'s saved volatile registers.
    let handler = unsafe { (*regs).rcx };
    let _ = std::panic::catch_unwind(|| {
        let base = BASE.load(Ordering::Acquire);
        if base == 0 || !ptr_ok(handler) {
            return;
        }
        // SAFETY: pointer-validated; vtable and live binding checked through `memcheck`.
        unsafe {
            if crate::memcheck::read::<u64>(handler as usize)
                != Some((base + MAP_INPUT_HANDLER_VTABLE) as u64)
                || !is_map_handler_bound(base, handler)
            {
                return;
            }
            LIVE_MAP_HANDLER.store(handler as usize, Ordering::Release);
            LAST_MAP_UPDATE_US.store(now_us(), Ordering::Release);
            if let Some(holder) = crate::memcheck::read::<u64>((handler + 0x30) as usize)
                && let Some(cam) = widget_from_holder(holder)
                && (cam & 0x0f) == 0
            {
                LIVE_MAP_CAM.store(cam as usize, Ordering::Release);
            }
        }
    });
}

unsafe extern "C" fn map_unbind_or_dtor_entered(regs: *mut Regs) {
    // SAFETY: `callhook`'s saved volatile registers.
    let handler = unsafe { (*regs).rcx as usize };
    if handler != 0 && LIVE_MAP_HANDLER.load(Ordering::Acquire) == handler {
        forget_map();
    }
}

/// Before the title centres the map's cursor: put it where the mouse is.
unsafe extern "C" fn map_center_cursor_before(regs: *mut Regs) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if !CURSOR_ACTIVE.load(Ordering::Relaxed) {
            return;
        }
        // SAFETY: `callhook`'s saved volatile registers at `call MAP_SET_CURSOR_NORM`.
        let regs = unsafe { &*regs };
        let base = BASE.load(Ordering::Acquire);
        if base == 0 || !ptr_ok(regs.rcx) || !ptr_ok(regs.rdx) {
            return;
        }
        let norm = cursor_norm();
        // SAFETY: `rdx` points to the call's `[f32; 4]` cursor buffer on the stack;
        // guarded through `memcheck`.
        unsafe {
            let _ = crate::memcheck::write::<[f32; 2]>(regs.rdx as usize, norm);
            if HELPERS_OK.load(Ordering::Relaxed)
                && crate::memcheck::read::<u8>((regs.rcx + 0x159) as usize) == Some(0)
            {
                type SetCursorActiveFn = unsafe extern "C" fn(u64, u8);
                let set_active: SetCursorActiveFn = std::mem::transmute(base + MAP_SET_CURSOR_ACTIVE);
                set_active(regs.rcx, 1);
            }
        }
    }));
}

unsafe extern "C" fn map_get_cam_before(regs: *mut Regs) {
    // SAFETY: `callhook`'s saved volatile registers and stack return slot.
    let regs = unsafe { &mut *regs };
    let after = MAP_CAM_AFTER.load(Ordering::Relaxed);
    if after == 0 {
        return;
    }
    // Only when the return was taken is the stub going to run: the stack
    // keeps its own otherwise.
    let taken = MAP_CAM_CALLS.with(|c| c.try_borrow_mut().map(|mut calls| calls.push(regs.ret)));
    if taken.is_ok() {
        regs.ret = after as u64;
    }
}

/// Client-pixel drag to a world delta for `MapCam::AddTargetDelta`, turned
/// by the map's heading and scaled by its zoom (`[MapCam + 0x314]`).
fn map_drag_world_delta(
    dx_px: i32,
    dy_px: i32,
    heading_deg: f32,
    zoom: f32,
    sens: f32,
    invert: bool,
) -> [f32; 2] {
    if dx_px == 0 && dy_px == 0 {
        return [0.0, 0.0];
    }
    let sign = if invert { -1.0 } else { 1.0 };
    let u = -(dx_px as f32) * sign;
    let v = (dy_px as f32) * sign;
    let safe_zoom = if zoom.is_finite() && zoom > 0.05 { zoom } else { 1.0 };
    let scale = sens / safe_zoom;
    let rad = if heading_deg.is_finite() {
        heading_deg.to_radians()
    } else {
        0.0
    };
    let (sin_h, cos_h) = rad.sin_cos();
    [(u * cos_h + v * sin_h) * scale, (v * cos_h - u * sin_h) * scale]
}

fn clamp_drag_ray_pair(prev_norm: [f32; 2], cur_norm: [f32; 2]) -> ([f32; 2], [f32; 2]) {
    let in_safe_viewport =
        |p: [f32; 2]| (0.02..=0.98).contains(&p[0]) && (0.12..=0.98).contains(&p[1]);
    if in_safe_viewport(prev_norm) && in_safe_viewport(cur_norm) {
        return (prev_norm, cur_norm);
    }
    let dnx = (cur_norm[0] - prev_norm[0]).clamp(-0.8, 0.8);
    let dny = (cur_norm[1] - prev_norm[1]).clamp(-0.7, 0.7);
    ([0.5 - 0.5 * dnx, 0.5 - 0.5 * dny], [0.5 + 0.5 * dnx, 0.5 + 0.5 * dny])
}

/// The world points under the drag's two cursor positions, through the
/// map's own screen-to-world call: the map moves exactly with the mouse.
unsafe fn raycast_map_drag_world_delta(
    base: usize,
    map_cam: u64,
    prev_norm: [f32; 2],
    cur_norm: [f32; 2],
    sens: f32,
    invert: bool,
) -> Option<[f32; 2]> {
    if !RAYCAST_OK.load(Ordering::Relaxed)
        || prev_norm == cur_norm
        || !prev_norm.iter().chain(cur_norm.iter()).all(|v| v.is_finite())
    {
        return None;
    }
    // SAFETY: `map_cam` is a live `MapCam*`; guarded through `memcheck`.
    unsafe {
        let vp_ctx = crate::memcheck::read::<u64>((map_cam + 0x1c0) as usize)?;
        if !ptr_ok(vp_ctx) {
            return None;
        }
        let z_plane = crate::memcheck::read::<f32>((map_cam + 0x308) as usize)?;
        if !z_plane.is_finite() {
            return None;
        }
        type NormToWorldFn = unsafe extern "C" fn(u64, *const [f32; 4], f32, *mut [f32; 4]) -> u8;
        let to_world: NormToWorldFn = std::mem::transmute(base + MAP_SCREEN_NORM_TO_WORLD);
        let (safe_prev, safe_cur) = clamp_drag_ray_pair(prev_norm, cur_norm);
        let a = AlignedVec4([safe_prev[0], safe_prev[1], 0.0, 0.0]);
        let b = AlignedVec4([safe_cur[0], safe_cur[1], 0.0, 0.0]);
        let mut wa = AlignedVec4([f32::NAN; 4]);
        let mut wb = AlignedVec4([f32::NAN; 4]);
        if to_world(vp_ctx, &a.0, z_plane, &mut wa.0) == 0
            || to_world(vp_ctx, &b.0, z_plane, &mut wb.0) == 0
        {
            return None;
        }
        let sign = if invert { -1.0 } else { 1.0 };
        let user_mul = (sens / DEFAULT_MAP_DRAG_SENS) * sign;
        let dx = (wa.0[0] - wb.0[0]) * user_mul;
        let dy = (wa.0[1] - wb.0[1]) * user_mul;
        if !dx.is_finite() || !dy.is_finite() || (dx == 0.0 && dy == 0.0) || dx.hypot(dy) > 8_000.0 {
            return None;
        }
        Some([dx, dy])
    }
}

/// Turns the map's cursor on if it is off, as `MapInputHandler::OnInputEvent` does.
unsafe fn ensure_map_cursor_ready(base: usize, handler: u64) {
    if !HELPERS_OK.load(Ordering::Relaxed) {
        return;
    }
    // SAFETY: a live handler on the map's thread; prologues matched at install.
    unsafe {
        if crate::memcheck::read::<u8>((handler + 0x159) as usize) == Some(0) {
            type InitCursorFn = unsafe extern "C" fn(u64);
            type SetCursorActiveFn = unsafe extern "C" fn(u64, u8);
            let init_cursor: InitCursorFn = std::mem::transmute(base + MAP_INIT_CURSOR);
            let set_active: SetCursorActiveFn = std::mem::transmute(base + MAP_SET_CURSOR_ACTIVE);
            init_cursor(handler);
            set_active(handler, 1);
        }
    }
}

/// Stops a pan the title is easing toward, so the drag wins.
unsafe fn cancel_map_pan_lerp(map_cam: u64) {
    // SAFETY: a live `MapCam*` on the map's thread; guarded via `memcheck`.
    unsafe {
        if crate::memcheck::read::<u32>((map_cam + 0x350) as usize).is_some_and(|v| v != 0) {
            let _ = crate::memcheck::write::<u32>((map_cam + 0x350) as usize, 0);
            let _ = crate::memcheck::write::<u32>((map_cam + 0x478) as usize, 0);
        }
    }
}

/// Tells the map it was panned or zoomed (its idle timer, the "panned" flag).
unsafe fn notify_map_pan_or_zoom(base: usize, handler: u64) {
    if !HELPERS_OK.load(Ordering::Relaxed) {
        return;
    }
    // SAFETY: pointers validated before each call; prologues matched at install.
    unsafe {
        if let Some(map_mgr) = crate::memcheck::read::<u64>(base + MAP_MGR)
            && ptr_ok(map_mgr)
        {
            type ResetIdleFn = unsafe extern "C" fn(u64);
            let reset_idle: ResetIdleFn = std::mem::transmute(base + MAP_MGR_RESET_IDLE);
            reset_idle(map_mgr);
        }
        type MarkPannedFn = unsafe extern "C" fn(u64, u8);
        let mark_panned: MarkPannedFn = std::mem::transmute(base + MAP_MARK_PANNED);
        mark_panned(handler, 1);
    }
}

unsafe fn after_pan_or_zoom(base: usize, map_cam: u64, handler: u64) {
    if !HELPERS_OK.load(Ordering::Relaxed) {
        return;
    }
    // SAFETY: the caller's live `MapCam*` and handler; prologues matched at install.
    unsafe {
        let _ = crate::memcheck::write::<u8>((map_cam + 0x48b) as usize, 2);
        type OnDragPostFn = unsafe extern "C" fn(u64);
        let on_drag_post: OnDragPostFn = std::mem::transmute(base + MAP_ON_DRAG_POST);
        on_drag_post(map_cam);
        notify_map_pan_or_zoom(base, handler);
    }
}

fn take_map_inputs() -> (Option<DragStep>, i32) {
    (
        lock(&DRAG_STEP).take(),
        WHEEL_DELTA.swap(0, Ordering::AcqRel),
    )
}

/// The map's `MapCam` getter returned (on the title's map thread): put the
/// map's cursor where the mouse is, and apply the drag and the wheel.
unsafe extern "C" fn map_cam_returned(rax: u64, slot: *mut u64) {
    let Some(ret) = MAP_CAM_CALLS.with(|c| c.borrow_mut().pop()) else {
        // The stub has no return address to put back: the title cannot go on.
        tracing::error!("map mouse: the map camera hook returned with no call of it pending; ending");
        std::process::abort();
    };
    // SAFETY: `after_code`'s return-address slot on the stack.
    unsafe { *slot = ret };
    let _ = std::panic::catch_unwind(|| {
        // SAFETY: `rax` is the `MapCam` the title's own getter returned for the
        // call this stub finishes; `apply_map_inputs` validates it.
        unsafe { apply_map_inputs(rax) }
    });
}

unsafe fn apply_map_inputs(rax: u64) {
    let base = BASE.load(Ordering::Acquire);
    if base == 0 || !ptr_ok(rax) || (rax & 0x0f) != 0 {
        let _ = take_map_inputs();
        return;
    }
    LIVE_MAP_CAM.store(rax as usize, Ordering::Release);
    let handler = LIVE_MAP_HANDLER.load(Ordering::Acquire) as u64;
    // SAFETY: both pointer-validated before the map's state is read.
    if !unsafe { is_map_active_at(base, handler, rax, true) } {
        let _ = take_map_inputs();
        return;
    }
    LAST_MAP_UPDATE_US.store(now_us(), Ordering::Release);
    if !LOGGED_ACTIVE.swap(true, Ordering::Relaxed) {
        tracing::info!("map mouse: the world map is open (mouse cursor, click, drag and wheel on it)");
    }
    // While the map is still opening, keep what was queued.
    // SAFETY: `rax` is a validated live `MapCam*`, guarded via `memcheck`.
    if unsafe { crate::memcheck::read::<u32>((rax + 0x450) as usize) }.unwrap_or(1) != 0 {
        return;
    }
    let (drag_step, wheel_delta) = take_map_inputs();
    let mouse_cursor = CURSOR_ACTIVE.load(Ordering::Relaxed);
    if !mouse_cursor && drag_step.is_none() && wheel_delta == 0 {
        return;
    }

    // SAFETY: `handler` and `rax` are validated this frame, and every
    // helper's prologue matched at install.
    unsafe {
        if HELPERS_OK.load(Ordering::Relaxed) && mouse_cursor {
            ensure_map_cursor_ready(base, handler);
            // Keeps the cursor from locking onto a blip or pulling the map toward it.
            let _ = crate::memcheck::write::<u8>((rax + 0x48b) as usize, 2);
            let norm = cursor_norm();
            type SetCursorNormFn = unsafe extern "C" fn(u64, *const [f32; 2]);
            type SetCursorActiveFn = unsafe extern "C" fn(u64, u8);
            let set_norm: SetCursorNormFn = std::mem::transmute(base + MAP_SET_CURSOR_NORM);
            let set_active: SetCursorActiveFn = std::mem::transmute(base + MAP_SET_CURSOR_ACTIVE);
            set_norm(handler, &norm);
            set_active(handler, 1);
        }

        if let Some(drag) = drag_step {
            ensure_map_cursor_ready(base, handler);
            cancel_map_pan_lerp(rax);
            let (sens, invert) = (*DRAG_SENS, *DRAG_INVERT);
            let world = raycast_map_drag_world_delta(base, rax, drag.prev_norm, drag.cur_norm, sens, invert)
                .unwrap_or_else(|| {
                    let heading = crate::memcheck::read::<f32>((rax + 0x238) as usize).unwrap_or(0.0);
                    let zoom = crate::memcheck::read::<f32>((rax + 0x314) as usize).unwrap_or(1.0);
                    map_drag_world_delta(drag.dx_px, drag.dy_px, heading, zoom, sens, invert)
                });
            if world[0].is_finite() && world[1].is_finite() && (world[0] != 0.0 || world[1] != 0.0) {
                let delta = AlignedVec4([world[0], world[1], 0.0, 0.0]);
                type AddTargetDeltaFn = unsafe extern "C" fn(u64, *const [f32; 4]) -> u8;
                let add_delta: AddTargetDeltaFn = std::mem::transmute(base + MAP_ADD_TARGET_DELTA);
                let _ = add_delta(rax, &delta.0);
                after_pan_or_zoom(base, rax, handler);
                if !LOGGED_DRAG.swap(true, Ordering::Relaxed) {
                    tracing::info!(
                        dx_px = drag.dx_px,
                        dy_px = drag.dy_px,
                        world_dx = world[0],
                        world_dy = world[1],
                        "map mouse: map dragged"
                    );
                }
            }
        }

        if wheel_delta != 0 && ZOOM_OK.load(Ordering::Relaxed) {
            ensure_map_cursor_ready(base, handler);
            cancel_map_pan_lerp(rax);
            let in_interior =
                crate::memcheck::read::<u8>((rax + 0x3cc) as usize).unwrap_or(0) != 0;
            if in_interior {
                // Wheel down in an interior's view: back to the world map.
                if wheel_delta < 0 && HELPERS_OK.load(Ordering::Relaxed) {
                    let map_mgr = crate::memcheck::read::<u64>(base + MAP_MGR).unwrap_or(0);
                    let locked = ptr_ok(map_mgr)
                        && crate::memcheck::read::<u8>((map_mgr + 0x486) as usize).unwrap_or(0)
                            != 0;
                    if !locked {
                        type SetInteriorFn = unsafe extern "C" fn(u64, u8, u8);
                        type SetCursorActiveFn = unsafe extern "C" fn(u64, u8);
                        let set_interior: SetInteriorFn = std::mem::transmute(base + MAP_SET_INTERIOR_MODE);
                        let set_active: SetCursorActiveFn = std::mem::transmute(base + MAP_SET_CURSOR_ACTIVE);
                        set_interior(rax, 0, 1);
                        set_active(handler, 1);
                        notify_map_pan_or_zoom(base, handler);
                    }
                }
            } else {
                let steps = (wheel_delta as f32 / 120.0).clamp(-12.0, 12.0);
                let factor = 1.24_f32.powf(steps);
                if factor.is_finite() && factor > 0.0 {
                    let [nx, ny] = cursor_norm();
                    let pivot = AlignedVec4([nx, ny, 0.0, 0.0]);
                    type ZoomStepPivotFn = unsafe extern "C" fn(u64, f32, *const [f32; 4]) -> u8;
                    let zoom_step: ZoomStepPivotFn = std::mem::transmute(base + MAP_ZOOM_STEP_PIVOT);
                    let _ = zoom_step(rax, factor, &pivot.0);
                    after_pan_or_zoom(base, rax, handler);
                    if !LOGGED_ZOOM.swap(true, Ordering::Relaxed) {
                        tracing::info!(wheel_delta, factor, nx, ny, "map mouse: map zoomed at the cursor");
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// The mouse on the map (the window's thread, and the pad's poll).
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Press {
    A,
    B,
    X,
    LeftShoulder,
    RightShoulder,
    LeftTrigger,
    RightTrigger,
}

#[derive(Clone, Copy, Debug)]
struct Pulse {
    press: Press,
    start_us: u64,
    polls: u32,
}

/// One mouse button held on the map: where it went down and was last seen.
#[derive(Clone, Copy, Debug)]
struct Held {
    origin: (i32, i32),
    last: (i32, i32),
    last_norm: [f32; 2],
    dragged: bool,
}

/// Client-pixel motion squared required on the open map before mouse takes over
/// the map cursor (ignores stationary/synthetic `WM_MOUSEMOVE` when a gamepad
/// user opens the map; ported from VODKA / LarpCity, GPL-3.0-or-later).
const MAP_CURSOR_ACTIVATE_SQ: i32 = 4;

#[derive(Debug)]
struct Ui {
    /// The map was open at the last look.
    on_map: bool,
    last_xy: Option<(i32, i32)>,
    lmb: Option<Held>,
    mmb: Option<Held>,
    /// Buttons held when the map opened: theirs until let go.
    swallow_lmb: bool,
    swallow_mmb: bool,
    swallow_rmb: bool,
    pulses: Vec<Pulse>,
}

impl Ui {
    const fn new() -> Self {
        Self {
            on_map: false,
            last_xy: None,
            lmb: None,
            mmb: None,
            swallow_lmb: false,
            swallow_mmb: false,
            swallow_rmb: false,
            pulses: Vec::new(),
        }
    }

    fn note_move_xy(&mut self, x: i32, y: i32) -> bool {
        match self.last_xy {
            None => {
                self.last_xy = Some((x, y));
                false
            }
            Some((lx, ly)) => {
                let (dx, dy) = (x - lx, y - ly);
                if dx * dx + dy * dy >= MAP_CURSOR_ACTIVATE_SQ {
                    self.last_xy = Some((x, y));
                    true
                } else {
                    false
                }
            }
        }
    }

    fn push(&mut self, press: Press, now: u64) {
        self.pulses.retain(|p| p.press != press);
        self.pulses.push(Pulse {
            press,
            start_us: now,
            polls: 0,
        });
    }

    /// Follows the map opening and closing; true while it is open.
    fn sync(&mut self, on_map: bool) -> bool {
        if on_map != self.on_map {
            *self = Self::new();
            self.on_map = on_map;
            if on_map {
                // SAFETY: plain key state queries.
                let down = |vk: u16| unsafe {
                    windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(i32::from(vk)) < 0
                };
                self.swallow_lmb = down(0x01);
                self.swallow_rmb = down(0x02);
                self.swallow_mmb = down(0x04);
            }
        }
        on_map
    }

    /// A move to `(x, y)`: the drag it makes, if any, from `prev_norm`.
    fn moved(&mut self, x: i32, y: i32, norm: [f32; 2]) -> Option<(i32, i32, [f32; 2])> {
        let mut out = None;
        for held in [self.lmb.as_mut(), self.mmb.as_mut()].into_iter().flatten() {
            let step = if held.dragged {
                Some((x - held.last.0, y - held.last.1, held.last_norm))
            } else {
                let (dx, dy) = (x - held.origin.0, y - held.origin.1);
                (dx * dx + dy * dy >= MAP_DRAG_THRESHOLD_SQ).then(|| {
                    held.dragged = true;
                    (dx, dy, held.last_norm)
                })
            };
            if held.dragged {
                held.last = (x, y);
                held.last_norm = norm;
            }
            // Both buttons dragging: one of them moves the map.
            if out.is_none() {
                out = step;
            }
        }
        out
    }

    /// One poll of the pad: the clicks' pulses, each held at least
    /// [`PULSE_MIN_POLLS`] polls and [`PULSE_MIN_US`], and never longer than
    /// [`PULSE_MAX_US`].
    fn pad(&mut self, now: u64) -> MapPad {
        let mut pad = MapPad::default();
        self.pulses.retain(|p| {
            let age = now.saturating_sub(p.start_us);
            age < PULSE_MAX_US && (age < PULSE_MIN_US || p.polls < PULSE_MIN_POLLS)
        });
        for p in &mut self.pulses {
            p.polls += 1;
            match p.press {
                Press::A => pad.a = true,
                Press::B => pad.b = true,
                Press::X => pad.x = true,
                Press::LeftShoulder => pad.left_shoulder = true,
                Press::RightShoulder => pad.right_shoulder = true,
                Press::LeftTrigger => pad.left_trigger = true,
                Press::RightTrigger => pad.right_trigger = true,
            }
        }
        pad
    }
}

fn client_norm(hwnd: HWND, x: i32, y: i32) -> Option<[f32; 2]> {
    let mut rect = RECT::default();
    // SAFETY: a plain query on a live window.
    if unsafe { wm::GetClientRect(hwnd, &mut rect) } == 0 {
        return None;
    }
    let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
    (w > 0 && h > 0).then(|| {
        [
            (x as f32 / w as f32).clamp(0.0, 1.0),
            (y as f32 / h as f32).clamp(0.0, 1.0),
        ]
    })
}

fn queue_drag(dx: i32, dy: i32, prev_norm: [f32; 2], cur_norm: [f32; 2]) {
    let mut step = lock(&DRAG_STEP);
    match step.as_mut() {
        Some(s) => {
            s.cur_norm = cur_norm;
            s.dx_px = s.dx_px.saturating_add(dx);
            s.dy_px = s.dy_px.saturating_add(dy);
        }
        None => {
            *step = Some(DragStep {
                prev_norm,
                cur_norm,
                dx_px: dx,
                dy_px: dy,
            });
        }
    }
}

fn accumulate_touchpad_drag(slot: &mut Option<DragStep>, dnx: f32, dny: f32) {
    if !dnx.is_finite() || !dny.is_finite() || (dnx == 0.0 && dny == 0.0) {
        return;
    }
    let dx_px = (dnx * TOUCHPAD_MAP_PX).round() as i32;
    let dy_px = (dny * TOUCHPAD_MAP_PX).round() as i32;
    match slot.as_mut() {
        Some(s) => {
            s.cur_norm[0] = (s.cur_norm[0] + dnx).clamp(0.05, 0.95);
            s.cur_norm[1] = (s.cur_norm[1] + dny).clamp(0.15, 0.95);
            s.dx_px = s.dx_px.saturating_add(dx_px);
            s.dy_px = s.dy_px.saturating_add(dy_px);
        }
        None => {
            *slot = Some(DragStep {
                prev_norm: [0.5, 0.5],
                cur_norm: [(0.5 + dnx).clamp(0.05, 0.95), (0.5 + dny).clamp(0.15, 0.95)],
                dx_px,
                dy_px,
            });
        }
    }
}

/// Queues a PlayStation capacitive touchpad pan delta (in normalized viewport
/// units) for the active world map camera.
pub(crate) fn on_touchpad_drag(dnx: f32, dny: f32) {
    if BASE.load(Ordering::Acquire) == 0 || !is_map_active() {
        return;
    }
    if !dnx.is_finite() || !dny.is_finite() || (dnx == 0.0 && dny == 0.0) {
        return;
    }
    // Keep the centered gamepad reticle active instead of a stale mouse corner.
    CURSOR_ACTIVE.store(false, Ordering::Relaxed);
    CURSOR_NX.store(0.5_f32.to_bits(), Ordering::Relaxed);
    CURSOR_NY.store(0.5_f32.to_bits(), Ordering::Relaxed);
    accumulate_touchpad_drag(&mut lock(&DRAG_STEP), dnx, dny);
}

/// Queues a PlayStation capacitive touchpad pinch-zoom delta (in `WM_MOUSEWHEEL`
/// units, 120 = 1 notch) pivoted around screen center on the active world map.
pub(crate) fn on_touchpad_zoom(delta: i32) {
    if BASE.load(Ordering::Acquire) == 0 || delta == 0 || !is_map_active() {
        return;
    }
    CURSOR_ACTIVE.store(false, Ordering::Relaxed);
    CURSOR_NX.store(0.5_f32.to_bits(), Ordering::Relaxed);
    CURSOR_NY.store(0.5_f32.to_bits(), Ordering::Relaxed);
    if ZOOM_OK.load(Ordering::Relaxed) {
        WHEEL_DELTA.fetch_add(delta, Ordering::Relaxed);
    }
}

/// What the open world map does with a window message: whether the mouse is
/// let go for it (and taken back once the map closes), and whether the
/// message goes to the map instead of the play handling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MapRoute {
    pub(crate) let_go: bool,
    pub(crate) to_map: bool,
}

/// [`MapRoute`] of `message` while the map is open. With
/// `VICTORY_MAP_MOUSE=wheel` the mouse is never let go and the map gets the
/// wheel alone: moves, raw input and the buttons stay on the captured path,
/// as in play.
fn map_route(wheel_only: bool, message: u32) -> MapRoute {
    if wheel_only {
        return MapRoute {
            let_go: false,
            to_map: message == wm::WM_MOUSEWHEEL,
        };
    }
    let to_map = matches!(
        message,
        wm::WM_MOUSEMOVE
            | wm::WM_LBUTTONDOWN
            | wm::WM_LBUTTONUP
            | wm::WM_RBUTTONDOWN
            | wm::WM_RBUTTONUP
            | wm::WM_MBUTTONDOWN
            | wm::WM_MBUTTONUP
            | wm::WM_XBUTTONDOWN
            | wm::WM_MOUSEWHEEL
    );
    MapRoute { let_go: true, to_map }
}

/// [`map_route`] for the mode in effect.
pub(crate) fn route(message: u32) -> MapRoute {
    map_route(*MODE == MapMouse::Wheel, message)
}

/// Real host gamepad input arrived: yield the map cursor back to the controller
/// immediately so a resting Windows cursor never blocks gamepad map navigation.
pub fn on_pad_activity() {
    let was_cursor = CURSOR_ACTIVE.swap(false, Ordering::Relaxed);
    let had_wheel = WHEEL_DELTA.swap(0, Ordering::Relaxed) != 0;
    if !was_cursor && !had_wheel {
        return;
    }
    let mut ui = lock(&UI);
    let on_map = ui.on_map;
    *ui = Ui::new();
    ui.on_map = on_map;
    *lock(&DRAG_STEP) = None;
}

/// The window's mouse messages (its thread). The title still gets them.
pub(crate) fn on_message(hwnd: HWND, message: u32, wparam: usize, lparam: isize) {
    if !active() {
        return;
    }
    let mut ui = lock(&UI);
    if !ui.sync(is_map_active()) {
        return;
    }
    let (x, y) = ((lparam & 0xffff) as i16 as i32, ((lparam >> 16) & 0xffff) as i16 as i32);
    let now = now_us();
    match message {
        wm::WM_MOUSEMOVE => {
            let already_active = CURSOR_ACTIVE.load(Ordering::Relaxed);
            let moved_enough = ui.note_move_xy(x, y);
            if !already_active && !moved_enough && ui.lmb.is_none() && ui.mmb.is_none() {
                return;
            }
            let Some(norm) = client_norm(hwnd, x, y) else {
                return;
            };
            CURSOR_NX.store(norm[0].to_bits(), Ordering::Relaxed);
            CURSOR_NY.store(norm[1].to_bits(), Ordering::Relaxed);
            CURSOR_ACTIVE.store(true, Ordering::Relaxed);
            if let Some((dx, dy, prev_norm)) = ui.moved(x, y, norm)
                && (dx != 0 || dy != 0)
            {
                queue_drag(dx, dy, prev_norm, norm);
            }
        }
        wm::WM_LBUTTONDOWN | wm::WM_MBUTTONDOWN => {
            let norm = client_norm(hwnd, x, y).unwrap_or_else(cursor_norm);
            ui.last_xy = Some((x, y));
            CURSOR_NX.store(norm[0].to_bits(), Ordering::Relaxed);
            CURSOR_NY.store(norm[1].to_bits(), Ordering::Relaxed);
            CURSOR_ACTIVE.store(true, Ordering::Relaxed);
            let held = Some(Held {
                origin: (x, y),
                last: (x, y),
                last_norm: norm,
                dragged: false,
            });
            if message == wm::WM_LBUTTONDOWN {
                if !ui.swallow_lmb {
                    ui.lmb = held;
                }
            } else if !ui.swallow_mmb {
                ui.mmb = held;
            }
        }
        wm::WM_LBUTTONUP => {
            ui.swallow_lmb = false;
            if let Some(held) = ui.lmb.take()
                && !held.dragged
            {
                ui.push(Press::A, now);
            }
        }
        wm::WM_MBUTTONUP => {
            ui.swallow_mmb = false;
            if let Some(held) = ui.mmb.take()
                && !held.dragged
            {
                ui.push(Press::X, now);
            }
        }
        wm::WM_RBUTTONDOWN => {
            if !ui.swallow_rmb {
                ui.push(Press::B, now);
            }
        }
        wm::WM_RBUTTONUP => ui.swallow_rmb = false,
        wm::WM_XBUTTONDOWN => match (wparam >> 16) & 0xffff {
            1 => ui.push(Press::LeftShoulder, now),
            2 => ui.push(Press::RightShoulder, now),
            _ => {}
        },
        wm::WM_MOUSEWHEEL => {
            let delta = wheel_delta(wparam, *WHEEL_INVERT);
            let wheel_only = *MODE == MapMouse::Wheel;
            if !wheel_only {
                CURSOR_ACTIVE.store(true, Ordering::Relaxed);
            }
            if ZOOM_OK.load(Ordering::Relaxed) && !wheel_only {
                WHEEL_DELTA.fetch_add(delta, Ordering::Relaxed);
            } else if let Some(press) = wheel_press(delta) {
                // No zoom call, or no cursor to zoom around (wheel only): the
                // triggers zoom.
                ui.push(press, now);
            }
        }
        _ => {}
    }
}

/// A `WM_MOUSEWHEEL`'s turn (its `wparam`'s high word: 120 a notch, up
/// positive), the other way round with `invert` (`VICTORY_MAP_WHEEL_INVERT=1`).
fn wheel_delta(wparam: usize, invert: bool) -> i32 {
    let delta = i32::from(((wparam >> 16) & 0xffff) as i16);
    if invert { -delta } else { delta }
}

/// The trigger a wheel turn presses where the wheel zooms by presses (no zoom
/// call, or `VICTORY_MAP_MOUSE=wheel`): the right one (in) up, the left one
/// (out) down; one press a message, however many notches it holds.
fn wheel_press(delta: i32) -> Option<Press> {
    match delta.signum() {
        1 => Some(Press::RightTrigger),
        -1 => Some(Press::LeftTrigger),
        _ => None,
    }
}

/// The window lost the focus: no button-up messages are coming.
pub(crate) fn on_focus_lost() {
    if !active() {
        return;
    }
    let mut ui = lock(&UI);
    let on_map = ui.on_map;
    *ui = Ui::new();
    ui.on_map = on_map;
    *lock(&DRAG_STEP) = None;
    WHEEL_DELTA.store(0, Ordering::Relaxed);
}

/// The map's share of one poll of the pad: the clicks' pulses.
pub(crate) fn pad() -> MapPad {
    if !active() {
        return MapPad::default();
    }
    let mut ui = lock(&UI);
    if !ui.sync(is_map_active()) {
        return MapPad::default();
    }
    ui.pad(now_us())
}

/// Places the map hooks when the image is build 1.0.2.1 and
/// `VICTORY_MAP_MOUSE` asks for them.
///
/// # Safety
/// `base` is the mapped title image and no title thread runs yet. Every
/// hook's prologue is checked inside the image first, so another build
/// gets no hook.
pub unsafe fn install(base: usize) {
    if !*HOOKS_ON {
        return;
    }
    let allowed = allowed_in(base, image_size(base));
    if !allowed.handler {
        tracing::warn!(
            "map mouse: not build 1.0.2.1's map (its input handler differs): no mouse on the map"
        );
        return;
    }
    BASE.store(base, Ordering::Release);
    // SAFETY: the caller's promise; `hook_entry` checks the prologue.
    if let Err(e) = unsafe {
        callhook::hook_entry(base + MAP_UPDATE_ENTRY, &MAP_UPDATE_PROLOGUE, map_update_entered)
    } {
        BASE.store(0, Ordering::Release);
        tracing::warn!(error = %e, "map mouse: no mouse on the map (its update differs)");
        return;
    }
    // SAFETY: as above, each checked.
    unsafe {
        if let Err(e) = callhook::hook_entry(base + MAP_BIND_INPUT, &MAP_BIND_PROLOGUE, map_bind_entered) {
            tracing::warn!(error = %e, "map mouse: map bind hook not placed");
        }
        if bytes_match(base, MAP_UNBIND_INPUT, &MAP_UNBIND_CHECK)
            && let Err(e) = callhook::hook_entry(
                base + MAP_UNBIND_INPUT,
                &MAP_UNBIND_PROLOGUE,
                map_unbind_or_dtor_entered,
            )
        {
            tracing::warn!(error = %e, "map mouse: map unbind hook not placed");
        }
        if let Err(e) = callhook::hook_entry(base + MAP_DTOR_ENTRY, &MAP_DTOR_PROLOGUE, map_unbind_or_dtor_entered)
        {
            tracing::warn!(error = %e, "map mouse: map destructor hook not placed");
        }
    }
    if !allowed.pan {
        tracing::warn!(
            "map mouse: the map's pan call differs: clicks only, no cursor, drag or wheel zoom"
        );
        return;
    }
    let stub = match callhook::after_stub(map_cam_returned) {
        Ok(stub) => stub,
        Err(e) => {
            tracing::warn!(error = %e, "map mouse: cursor, drag and zoom off (after_stub failed)");
            return;
        }
    };
    MAP_CAM_AFTER.store(stub, Ordering::Relaxed);
    // SAFETY: the caller's promise; `redirect_call` checks the call's target.
    if let Err(e) = unsafe {
        callhook::redirect_call(base + MAP_GET_CAM_SITE, base + MAP_GET_CAM_TARGET, map_get_cam_before)
    } {
        tracing::warn!(error = %e, "map mouse: cursor, drag and zoom off (call site differs)");
        return;
    }
    ZOOM_OK.store(allowed.zoom, Ordering::Release);
    RAYCAST_OK.store(allowed.raycast, Ordering::Release);
    HELPERS_OK.store(allowed.helpers, Ordering::Release);
    let cursor_kept = allowed.helpers
        // SAFETY: the caller's promise; `redirect_call` checks the call's target.
        && match unsafe {
            callhook::redirect_call(
                base + MAP_CENTER_CURSOR_SITE,
                base + MAP_SET_CURSOR_NORM,
                map_center_cursor_before,
            )
        } {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!(error = %e, "map mouse: map cursor centring hook not placed");
                false
            }
        };
    tracing::info!(
        at = format_args!("{:#x}", PREFERRED + MAP_GET_CAM_SITE),
        zoom_ok = allowed.zoom,
        raycast_ok = allowed.raycast,
        helpers_ok = allowed.helpers,
        cursor_kept,
        drag_sens = *DRAG_SENS,
        "map mouse: hooks installed (click = A, drag pans, wheel zooms, right click = B)"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A mapped image of `size` bytes: a PE header that says so, nothing else.
    fn image(size: usize) -> Vec<u8> {
        let mut arena = vec![0u8; size];
        let nt = 0x80usize;
        arena[0x3c..0x40].copy_from_slice(&(nt as u32).to_le_bytes());
        arena[nt + 0x50..nt + 0x54].copy_from_slice(&(size as u32).to_le_bytes());
        arena
    }

    /// Every prologue the hook groups need, with its RVA.
    fn all_sites() -> impl Iterator<Item = (usize, &'static [u8])> {
        HANDLER_SITES
            .iter()
            .chain(PAN_SITES.iter())
            .chain(ZOOM_SITES.iter())
            .chain(RAYCAST_SITES.iter())
            .chain(HELPER_SITES.iter())
            .copied()
    }

    #[test]
    fn map_mouse_is_opt_in() {
        // Unset, `0` and anything unknown leave the map as it was.
        assert_eq!(map_mouse(None), MapMouse::Off);
        assert_eq!(map_mouse(Some("")), MapMouse::Off);
        assert_eq!(map_mouse(Some("0")), MapMouse::Off);
        assert_eq!(map_mouse(Some(" off ")), MapMouse::Off);
        assert_eq!(map_mouse(Some("stick")), MapMouse::Off);
        assert_eq!(map_mouse(Some("full")), MapMouse::Full);
        assert_eq!(map_mouse(Some(" FULL ")), MapMouse::Full);
        assert_eq!(map_mouse(Some("1")), MapMouse::Full);
        assert_eq!(map_mouse(Some("on")), MapMouse::Full);
        assert_eq!(map_mouse(Some("wheel")), MapMouse::Wheel);
        assert_eq!(map_mouse(Some("Wheel ")), MapMouse::Wheel);
    }

    #[test]
    fn drag_sens_and_wheel_invert_read_their_flags() {
        assert!((drag_sens(None) - 2.5).abs() < 1e-6);
        assert!((drag_sens(Some(" 4 ")) - 4.0).abs() < 1e-6);
        // Out of range, unreadable and non-finite values: the default, clamped.
        assert!((drag_sens(Some("1000")) - 50.0).abs() < 1e-6);
        assert!((drag_sens(Some("0.001")) - 0.05).abs() < 1e-6);
        assert!((drag_sens(Some("fast")) - 2.5).abs() < 1e-6);
        assert!((drag_sens(Some("NaN")) - 2.5).abs() < 1e-6);
        assert!(!wheel_invert(None));
        assert!(!wheel_invert(Some("0")));
        assert!(wheel_invert(Some("1")));
    }

    #[test]
    fn a_wheel_message_presses_one_trigger_by_the_way_it_turns() {
        // A `WM_MOUSEWHEEL`'s wparam: the turn in the high word, the keys and
        // buttons held in the low one.
        let wparam = |delta: i16| usize::from(delta as u16) << 16;
        assert_eq!(wheel_delta(wparam(120), false), 120);
        assert_eq!(wheel_delta(wparam(-120), false), -120);
        assert_eq!(wheel_delta(wparam(120) | 0x0001, false), 120); // MK_LBUTTON held
        // Several notches in one message, and part of one (a fine wheel).
        assert_eq!(wheel_delta(wparam(360), false), 360);
        assert_eq!(wheel_delta(wparam(-30), false), -30);
        // `VICTORY_MAP_WHEEL_INVERT=1` turns them round.
        assert_eq!(wheel_delta(wparam(120), true), -120);
        assert_eq!(wheel_delta(wparam(-240), true), 240);
        // Up presses the right trigger (in), down the left one (out; in an
        // interior's view that takes the map back out, as on a pad); one
        // press a message, whatever its size; no turn, no press.
        assert_eq!(wheel_press(120), Some(Press::RightTrigger));
        assert_eq!(wheel_press(360), Some(Press::RightTrigger));
        assert_eq!(wheel_press(30), Some(Press::RightTrigger));
        assert_eq!(wheel_press(-120), Some(Press::LeftTrigger));
        assert_eq!(wheel_press(-240), Some(Press::LeftTrigger));
        assert_eq!(wheel_press(0), None);
        // A press pushed again while its pulse runs starts that pulse again:
        // quick turns hold the trigger, they do not queue presses.
        let mut ui = Ui::new();
        ui.push(Press::RightTrigger, 0);
        ui.push(Press::RightTrigger, 10);
        assert_eq!(ui.pulses.len(), 1);
        assert_eq!(ui.pulses[0].start_us, 10);
    }

    #[test]
    fn a_click_is_a_pulse_held_for_two_polls_and_150_ms() {
        let mut ui = Ui::new();
        ui.push(Press::A, 1_000);
        ui.push(Press::B, 1_000);
        // The first poll shows both, and counts them.
        let pad = ui.pad(1_000);
        assert!(pad.a && pad.b && !pad.x && !pad.left_trigger && !pad.right_trigger);
        // A poll 8 ms later, before the 60 ms minimum: still shown (two polls).
        let pad = ui.pad(9_000);
        assert!(pad.a && pad.b);
        // Past 60 ms but inside 150 ms, with both polls spent: gone.
        let pad = ui.pad(70_000);
        assert_eq!(pad, MapPad::default());
        // A pulse that was never polled stays for its 150 ms at most.
        let mut ui = Ui::new();
        ui.push(Press::X, 0);
        assert!(ui.pad(149_000).x);
        assert!(!ui.pad(150_000).x);
        // A pulse held long by polls is cut at 150 ms whatever the polls say.
        let mut ui = Ui::new();
        ui.push(Press::LeftShoulder, 0);
        ui.pad(0);
        ui.pad(8_000);
        assert!(!ui.pad(200_000).left_shoulder);
    }

    #[test]
    fn a_short_press_is_no_drag() {
        let mut ui = Ui::new();
        ui.lmb = Some(Held {
            origin: (100, 100),
            last: (100, 100),
            last_norm: [0.5, 0.5],
            dragged: false,
        });
        assert_eq!(ui.moved(102, 102, [0.5, 0.5]), None);
        assert!(!ui.lmb.unwrap().dragged);
    }

    #[test]
    fn a_long_move_drags_from_the_origin_then_steps() {
        let mut ui = Ui::new();
        ui.lmb = Some(Held {
            origin: (100, 100),
            last: (100, 100),
            last_norm: [0.1, 0.1],
            dragged: false,
        });
        assert_eq!(ui.moved(105, 100, [0.2, 0.1]), Some((5, 0, [0.1, 0.1])));
        assert_eq!(ui.moved(107, 103, [0.3, 0.2]), Some((2, 3, [0.2, 0.1])));
    }

    #[test]
    fn the_drag_turns_with_the_map_and_scales_with_its_sensitivity() {
        let d = map_drag_world_delta(10, 0, 0.0, 1.0, 1.0, false);
        assert!((d[0] + 10.0).abs() < 1e-4 && d[1].abs() < 1e-4);
        let d = map_drag_world_delta(10, 0, 90.0, 1.0, 1.0, false);
        assert!(d[0].abs() < 1e-3 && (d[1] - 10.0).abs() < 1e-3);
        // Twice the sensitivity, twice the world delta; a zoomed-in map (a
        // bigger zoom) needs less; an inverted drag goes the other way; no
        // movement, nothing.
        let one = map_drag_world_delta(10, 0, 0.0, 1.0, 2.5, false);
        assert!((one[0] + 25.0).abs() < 1e-3);
        assert!(map_drag_world_delta(10, 0, 0.0, 5.0, 2.5, false)[0].abs() < one[0].abs());
        assert!((map_drag_world_delta(10, 0, 0.0, 1.0, 1.0, true)[0] - 10.0).abs() < 1e-4);
        assert_eq!(map_drag_world_delta(0, 0, 0.0, 1.0, 2.5, false), [0.0, 0.0]);
        // A zoom the map has not got (zero, negative, NaN) is taken as 1.
        for zoom in [0.0, -3.0, f32::NAN] {
            let d = map_drag_world_delta(10, 0, 0.0, zoom, 1.0, false);
            assert!((d[0] + 10.0).abs() < 1e-4, "{zoom}");
        }
    }

    #[test]
    fn a_drag_outside_the_safe_viewport_stays_inside_it() {
        // (The halves are not exact in binary: 0.5 - 0.5 * 0.8 is not 0.1.)
        let close = |p: [f32; 2], q: [f32; 2]| (p[0] - q[0]).abs() < 1e-5 && (p[1] - q[1]).abs() < 1e-5;
        // Inside the map's safe viewport: the pair is used as it is.
        let (a, b) = clamp_drag_ray_pair([0.3, 0.4], [0.35, 0.45]);
        assert_eq!((a, b), ([0.3, 0.4], [0.35, 0.45]));
        // A corner (a menu bar or a blip at the edge) is moved to the middle,
        // keeping the step's size.
        let (a, b) = clamp_drag_ray_pair([0.0, 0.0], [0.1, 0.1]);
        assert!(close(a, [0.45, 0.45]) && close(b, [0.55, 0.55]), "{a:?} {b:?}");
        // A huge step is cut short.
        let (a, b) = clamp_drag_ray_pair([0.0, 0.0], [1.0, 1.0]);
        assert!(close(a, [0.1, 0.15]) && close(b, [0.9, 0.85]), "{a:?} {b:?}");
    }

    #[test]
    fn the_map_takes_the_mouse_only_for_what_it_uses() {
        // `full`: every mouse message is the map's, and the capture is let go.
        for message in [
            wm::WM_MOUSEMOVE,
            wm::WM_LBUTTONDOWN,
            wm::WM_LBUTTONUP,
            wm::WM_RBUTTONDOWN,
            wm::WM_RBUTTONUP,
            wm::WM_MBUTTONDOWN,
            wm::WM_MBUTTONUP,
            wm::WM_XBUTTONDOWN,
            wm::WM_MOUSEWHEEL,
        ] {
            assert_eq!(
                map_route(false, message),
                MapRoute { let_go: true, to_map: true },
                "{message:#x}"
            );
        }
        // Raw input is not the map's, but the mouse is let go all the same.
        assert_eq!(
            map_route(false, wm::WM_INPUT),
            MapRoute { let_go: true, to_map: false }
        );
        // `wheel`: the mouse stays captured and only the wheel is the map's.
        assert_eq!(
            map_route(true, wm::WM_MOUSEWHEEL),
            MapRoute { let_go: false, to_map: true }
        );
        for message in [wm::WM_MOUSEMOVE, wm::WM_LBUTTONDOWN, wm::WM_INPUT] {
            assert_eq!(
                map_route(true, message),
                MapRoute { let_go: false, to_map: false },
                "{message:#x}"
            );
        }
    }

    #[test]
    fn the_hooks_refuse_an_image_whose_bytes_differ() {
        let mut arena = image(0x0232_5000);
        let base = arena.as_ptr() as usize;
        let size = image_size(base);
        assert_eq!(size, 0x0232_5000);
        // Nothing of the build's map is there: nothing is hooked.
        assert_eq!(allowed_in(base, size), Allowed::default());
        // With every prologue in place, every group is allowed.
        for (rva, expected) in all_sites() {
            arena[rva..rva + expected.len()].copy_from_slice(expected);
        }
        let all = Allowed {
            handler: true,
            pan: true,
            zoom: true,
            raycast: true,
            helpers: true,
        };
        assert_eq!(allowed_in(base, size), all);
        // One wrong byte in the update entry refuses the handler hooks; the
        // rest of the groups are untouched.
        arena[MAP_UPDATE_ENTRY] ^= 0x01;
        assert_eq!(
            allowed_in(base, size),
            Allowed { handler: false, ..all }
        );
        arena[MAP_UPDATE_ENTRY] ^= 0x01;
        // One wrong byte in a helper refuses the helpers.
        arena[MAP_MGR_RESET_IDLE + 7] ^= 0x80;
        assert_eq!(allowed_in(base, size), Allowed { helpers: false, ..all });
        // A prologue that does not fit in the image is refused, not read.
        assert!(!bytes_match_in(base, size, size - 4, &[0u8; 8]));
        assert!(!bytes_match_in(base, size, usize::MAX, &[0u8; 8]));
        assert!(bytes_match_in(base, size, size - 8, &[0u8; 8]));
    }

    #[test]
    fn touchpad_drag_accumulates_across_reports_and_clamps_to_safe_viewport() {
        let mut slot = None;
        accumulate_touchpad_drag(&mut slot, 0.1, -0.05);
        accumulate_touchpad_drag(&mut slot, 0.15, -0.05);
        let step = slot.expect("drag queued");
        assert_eq!(step.prev_norm, [0.5, 0.5]);
        assert!((step.cur_norm[0] - 0.75).abs() < 1e-5);
        assert!((step.cur_norm[1] - 0.40).abs() < 1e-5);
        assert_eq!(step.dx_px, 320);
        assert_eq!(step.dy_px, -128);

        // Extreme drags clamp inside safe viewport bounds.
        accumulate_touchpad_drag(&mut slot, 5.0, -5.0);
        let clamped = slot.unwrap();
        assert_eq!(clamped.cur_norm, [0.95, 0.15]);

        // Non-finite or zero deltas are ignored.
        accumulate_touchpad_drag(&mut slot, f32::NAN, 0.1);
        assert_eq!(slot.unwrap().cur_norm, [0.95, 0.15]);
    }

    #[test]
    fn stationary_mouse_does_not_steal_map_cursor_and_pad_yields_it_back() {
        let mut ui = Ui::new();
        assert!(!ui.note_move_xy(500, 300));
        assert!(!ui.note_move_xy(500, 300));
        assert!(!ui.note_move_xy(501, 300));
        assert!(ui.note_move_xy(503, 300));

        CURSOR_ACTIVE.store(true, Ordering::Relaxed);
        WHEEL_DELTA.store(120, Ordering::Relaxed);
        on_pad_activity();
        assert!(!CURSOR_ACTIVE.load(Ordering::Relaxed));
        assert_eq!(WHEEL_DELTA.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn drag_invert_env_parser_defaults_off_and_flips_delta() {
        assert!(!drag_invert(None));
        assert!(!drag_invert(Some("0")));
        assert!(!drag_invert(Some("off")));
        assert!(drag_invert(Some("1")));
        assert!(drag_invert(Some(" true ")));
        assert!(drag_invert(Some("ON")));
        let normal = map_drag_world_delta(20, -10, 0.0, 1.0, 2.5, false);
        let inverted = map_drag_world_delta(20, -10, 0.0, 1.0, 2.5, true);
        assert_eq!(inverted, [-normal[0], -normal[1]]);
    }
}
