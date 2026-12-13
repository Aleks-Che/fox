//! Menu hover-to-select & menu mouse input for retail build `1.0.2.1` (`b99f876b`).
//!
//! Ported from VODKA / Darner (`larp-hle/src/modules/gameinput/menumouse.rs` and
//! `larp-hle/src/mouselook.rs` fwui hooks, GPL-3.0-or-later).
//!
//! Opt-in via `VICTORY_MENU_MOUSE=1`. While a Pause / Frontend / Settings / Shop /
//! Modal screen is open (`menu_or_paused()`), the Windows cursor is shown:
//! - Hovering selects the widget or list row under the cursor (`UI_SCREENS_LOOP` +
//!   9 prologue-verified `FWUI_*` helpers, skipping Settings group headers via
//!   `ROW_HIGHLIGHT_VTABLE` and clipping partially-scrolled list edges via
//!   `rect_inside`).
//! - LMB = A, RMB = B, Wheel = D-Pad Up / Down (70 ms pulse + 40 ms gap),
//!   XButton1 / XButton2 = LB / RB.
//!
//! World map mouse handling remains in `crate::mapmouse` (which also supports
//! PlayStation capacitive touchpad pan/pinch-zoom and `VICTORY_MAP_MOUSE=wheel`).

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

#[cfg(windows)]
use victory_loader::callhook::{self, Regs};
#[cfg(windows)]
use windows_sys::Win32::Foundation::RECT;
#[cfg(windows)]
use windows_sys::Win32::UI::WindowsAndMessaging as wm;

use super::{A, B, DOWN, LEFT_SHOULDER, PadState, RIGHT_SHOULDER, UP};

/// Retail build 1.0.2.1 BLAKE3 prefix.
const BUILD_1_0_2_1: &str = "b99f876b74d4a77f";

/// What UI mode owns the mouse right now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UiMode {
    /// Gameplay world (no menu or world map owns the cursor).
    #[default]
    None,
    /// Frontend, Pause, Settings, Shop, or Modal menu (`VICTORY_MENU_MOUSE=1`).
    Menu,
    /// World map (`crate::mapmouse`).
    Map,
}

// ---------------------------------------------------------------------------
// Title globals for `menu_or_paused()` (build 1.0.2.1)
// ---------------------------------------------------------------------------

const UI_FRONTEND_ACTIVE: usize = 0x0984_8c01;
const USER_PAUSE: usize = 0x0abb_e2e0;
const MENU_PAUSE: usize = 0x0abb_e2e1;
const SYS_PAUSE: usize = 0x0744_6278;
const EXTRA_PAUSE: usize = 0x0745_3ed0;
const UI_MODAL_MGR: usize = 0x09e2_4df8;
const LOCAL_PLAYER: usize = 0x0ab5_6e38;
const UI_HUD_MGR: usize = 0x0999_abd8;
const HUD_STD_STATE_VFN: usize = 0x04df_8430;
const HUD_QUICK_SELECT: u32 = 0x2c79_0e9c;
const HUD_PAUSE_MENU: u32 = 0x01c4_6ad2;
const HUD_SHOP_MENU: u32 = 0x4ce0_2008;

// ---------------------------------------------------------------------------
// Verified RVAs and prologues for `UI_SCREENS_LOOP` + 9 `FWUI_*` helpers
// ---------------------------------------------------------------------------

#[cfg(windows)]
const UI_SCREENS_LOOP: usize = 0x022b_f310;
#[cfg(windows)]
const UI_SCREENS_LOOP_PROLOGUE: [u8; 7] = [0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x20];
#[cfg(windows)]
const FWUI_GET_BOUNDS: usize = 0x0108_abf0;
#[cfg(windows)]
const FWUI_GET_BOUNDS_PROLOGUE: [u8; 8] = [0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x40, 0x48];
#[cfg(windows)]
const FWUI_IS_FOCUSABLE_1: usize = 0x0232_f250;
#[cfg(windows)]
const FWUI_IS_FOCUSABLE_1_PROLOGUE: [u8; 8] = [0x56, 0x57, 0x48, 0x83, 0xec, 0x28, 0x48, 0x8d];
#[cfg(windows)]
const FWUI_IS_FOCUSABLE_2: usize = 0x02a2_95f0;
#[cfg(windows)]
const FWUI_IS_FOCUSABLE_2_PROLOGUE: [u8; 8] = [0x56, 0x57, 0x48, 0x83, 0xec, 0x28, 0x48, 0x8d];
#[cfg(windows)]
const FWUI_DYN_LIST_WIDGET: usize = 0x008e_84e0;
#[cfg(windows)]
const FWUI_DYN_LIST_WIDGET_PROLOGUE: [u8; 8] = [0x56, 0x57, 0x48, 0x83, 0xec, 0x28, 0x48, 0x8d];
#[cfg(windows)]
const FWUI_LIST_ITEM_ID0: usize = 0x02a2_bc50;
#[cfg(windows)]
const FWUI_LIST_ITEM_ID0_PROLOGUE: [u8; 8] = [0x56, 0x57, 0x48, 0x83, 0xec, 0x28, 0x89, 0xd6];
#[cfg(windows)]
const FWUI_CTRL_PROCESS_FOCUS: usize = 0x0232_e580;
#[cfg(windows)]
const FWUI_CTRL_PROCESS_FOCUS_PROLOGUE: [u8; 8] =
    [0x41, 0x57, 0x41, 0x56, 0x41, 0x54, 0x56, 0x57];
#[cfg(windows)]
const FWUI_CTRL_SET_TARGET: usize = 0x0232_f300;
#[cfg(windows)]
const FWUI_CTRL_SET_TARGET_PROLOGUE: [u8; 8] =
    [0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54];
#[cfg(windows)]
const FWUI_MGR_PROCESS_FOCUS: usize = 0x02a2_8670;
#[cfg(windows)]
const FWUI_MGR_PROCESS_FOCUS_PROLOGUE: [u8; 8] =
    [0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x55, 0x53];
#[cfg(windows)]
const FWUI_MGR_SET_TARGET: usize = 0x02a2_8820;
#[cfg(windows)]
const FWUI_MGR_SET_TARGET_PROLOGUE: [u8; 8] =
    [0x41, 0x57, 0x41, 0x56, 0x41, 0x54, 0x56, 0x57];

/// Highlight background vtable present as a direct child of selectable Pause and
/// Settings list rows on build `1.0.2.1` (Settings group headers and separators
/// omit it; focusing a header snaps list selection back to item 0).
#[cfg(windows)]
const ROW_HIGHLIGHT_VTABLE: u64 = 0x061a_0f90;

/// How long a click's button is pulsed.
const PULSE: Duration = Duration::from_millis(80);
/// A wheel notch on a menu: pressed 70 ms, then 40 ms release gap.
const WHEEL_PULSE: Duration = Duration::from_millis(70);
const WHEEL_GAP: Duration = Duration::from_millis(40);

static BASE: AtomicUsize = AtomicUsize::new(0);
static MENUS_ON: AtomicBool = AtomicBool::new(false);
static HOVER_HOOKED: AtomicBool = AtomicBool::new(false);

static CURSOR_X: AtomicU32 = AtomicU32::new(0x3f00_0000);
static CURSOR_Y: AtomicU32 = AtomicU32::new(0x3f00_0000);
static HOVER_SEQ: AtomicU64 = AtomicU64::new(0);
static HOVER_TAKEN: AtomicU64 = AtomicU64::new(0);

fn lock<T>(m: &'static Mutex<T>) -> MutexGuard<'static, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn ptr_ok(at: u64) -> bool {
    at >= 0x1_0000 && (at >> 47) == 0 && (at & 3) == 0
}

/// Whether `VICTORY_MENU_MOUSE=1` asks for menu hover-to-select & menu clicks.
pub fn env_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("VICTORY_MENU_MOUSE").is_ok_and(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "on" | "true" | "yes"
            )
        })
    })
}

/// Whether menu mouse is active on this build.
pub fn active() -> bool {
    MENUS_ON.load(Ordering::Relaxed)
}

/// Whether the `UI_SCREENS_LOOP` hover-to-select hook is installed.
pub fn hover_hooked() -> bool {
    HOVER_HOOKED.load(Ordering::Relaxed)
}

/// Current UI mode for mouse routing.
pub fn ui_mode() -> UiMode {
    #[cfg(windows)]
    if crate::mapmouse::is_map_active() {
        return UiMode::Map;
    }
    if MENUS_ON.load(Ordering::Relaxed) && menu_or_paused().is_some() {
        UiMode::Menu
    } else {
        UiMode::None
    }
}

/// Whether `VICTORY_MENU_MOUSE` currently owns the mouse (cursor visible,
/// clicks/wheel routed to menu pad buttons).
pub(crate) fn has_mouse() -> bool {
    ui_mode() == UiMode::Menu
}

/// Normalized client cursor `(0..=1, 0..=1)`.
pub fn cursor_norm() -> [f32; 2] {
    [
        f32::from_bits(CURSOR_X.load(Ordering::Relaxed)),
        f32::from_bits(CURSOR_Y.load(Ordering::Relaxed)),
    ]
}

/// Returns the cursor position if it moved since the menu hook last took it.
pub fn take_hover_if_moved() -> Option<[f32; 2]> {
    let seq = HOVER_SEQ.load(Ordering::Acquire);
    (HOVER_TAKEN.swap(seq, Ordering::AcqRel) != seq).then(cursor_norm)
}

/// Records the validated title image base for `menu_or_paused()` even if
/// `VICTORY_MENU_MOUSE` is off (called from `mousehook::install` or `install`).
pub(crate) fn set_image_base(base: usize) {
    if base != 0 {
        BASE.store(base, Ordering::Release);
    }
}

unsafe fn hud_comp_visible(base: usize, entries: u64, count: usize, hash: u32) -> bool {
    let (mut lo, mut hi) = (0usize, count);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let entry = entries + (mid * 16) as u64;
        // SAFETY: inside the HUD table (caller validated count and pointer).
        let entry_hash = unsafe { (entry as *const u32).read_unaligned() };
        match entry_hash.cmp(&hash) {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => {
                // SAFETY: pointers checked with `ptr_ok` before dereference.
                unsafe {
                    let comp = ((entry + 8) as *const u64).read_unaligned();
                    if !ptr_ok(comp) {
                        return false;
                    }
                    let vtbl = (comp as *const u64).read_unaligned();
                    if !ptr_ok(vtbl)
                        || ((vtbl + 0x28) as *const u64).read_unaligned()
                            != (base + HUD_STD_STATE_VFN) as u64
                    {
                        return false;
                    }
                    if ((comp + 0x3a) as *const u8).read() != 2
                        || ((comp + 0x38) as *const u16).read_unaligned() != 0
                    {
                        return false;
                    }
                    let vis = ((comp + 0x34) as *const u32).read_unaligned();
                    return (vis & 2) != 0 || (vis & 1) == 0;
                }
            }
        }
    }
    false
}

unsafe fn hud_table(base: usize) -> Option<(u64, usize)> {
    // SAFETY: `.data` global of build 1.0.2.1; pointers checked before use.
    unsafe {
        let mgr = ((base + UI_HUD_MGR) as *const u64).read_unaligned();
        if !ptr_ok(mgr) {
            return None;
        }
        let entries = ((mgr + 0x20) as *const u64).read_unaligned();
        let count = ((mgr + 0x28) as *const u16).read_unaligned() as usize;
        ((1..=4096).contains(&count) && ptr_ok(entries)).then_some((entries, count))
    }
}

/// Checks whether a title menu, pause screen, shop, or modal dialog is open in
/// the mapped build 1.0.2.1 image at `base`.
///
/// # Safety
/// `base` must point to the validated build 1.0.2.1 image (or synthetic test arena).
unsafe fn menu_or_paused_in(base: usize) -> Option<&'static str> {
    // SAFETY: caller guarantees `base` covers the `.data` globals of build 1.0.2.1.
    unsafe {
        let byte = |rva: usize| *((base + rva) as *const u8);
        if byte(UI_FRONTEND_ACTIVE) != 0 {
            return Some("frontend");
        }
        if byte(USER_PAUSE) != 0 {
            return Some("user_pause");
        }
        if byte(MENU_PAUSE) != 0 {
            return Some("menu_pause");
        }
        if byte(SYS_PAUSE) != 0 {
            return Some("sys_pause");
        }
        if ((base + LOCAL_PLAYER) as *const u64).read_unaligned() == 0 {
            return Some("no_local_player");
        }
        if let Some((entries, count)) = hud_table(base) {
            if hud_comp_visible(base, entries, count, HUD_PAUSE_MENU) {
                return Some("pause_menu");
            }
            if hud_comp_visible(base, entries, count, HUD_SHOP_MENU) {
                return Some("shop_menu");
            }
            if hud_comp_visible(base, entries, count, HUD_QUICK_SELECT) {
                return None;
            }
        }
        if ((base + EXTRA_PAUSE) as *const u32).read_unaligned() != 0 {
            return Some("extra_pause");
        }
        let modal = ((base + UI_MODAL_MGR) as *const u64).read_unaligned();
        if ptr_ok(modal) && ((modal + 0x14) as *const u32).read_unaligned() != 0 {
            return Some("modal");
        }
    }
    None
}

/// Why the mouse is not captured by gameplay look right now: map, frontend,
/// pause, no local player, pause/shop menu, extra pause, or modal dialog.
/// Returns `None` during world gameplay (including the weapon wheel).
pub fn menu_or_paused() -> Option<&'static str> {
    let base = BASE.load(Ordering::Acquire);
    if base == 0 {
        return None;
    }
    #[cfg(windows)]
    if crate::mapmouse::is_map_active() {
        return Some("map");
    }
    // SAFETY: `BASE` is set only for build 1.0.2.1.
    unsafe { menu_or_paused_in(base) }
}

// ---------------------------------------------------------------------------
// Menu window-message & pad state machine
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct MenuUi {
    in_menu: bool,
    lmb: bool,
    rmb: bool,
    xb1: bool,
    xb2: bool,
    pulses: Vec<(u32, Instant)>,
    wheel_steps: i32,
    wheel_rest: i32,
    wheel_now: Option<(bool, Instant)>,
    wheel_free_at: Option<Instant>,
}

static UI: Mutex<MenuUi> = Mutex::new(MenuUi {
    in_menu: false,
    lmb: false,
    rmb: false,
    xb1: false,
    xb2: false,
    pulses: Vec::new(),
    wheel_steps: 0,
    wheel_rest: 0,
    wheel_now: None,
    wheel_free_at: None,
});

impl MenuUi {
    fn pulse(&mut self, button: u32) {
        self.pulses.retain(|(b, _)| *b != button);
        self.pulses.push((button, Instant::now()));
    }

    fn sync(&mut self, in_menu: bool) {
        if self.in_menu != in_menu {
            *self = MenuUi {
                in_menu,
                ..Default::default()
            };
        }
    }

    fn feed_wheel(&mut self, delta: i32) {
        self.wheel_rest += delta;
        let notches = self.wheel_rest / 120;
        self.wheel_rest %= 120;
        self.wheel_steps = (self.wheel_steps + notches).clamp(-16, 16);
    }

    fn step_wheel(&mut self, now: Instant) -> Option<bool> {
        if let Some((_, since)) = self.wheel_now
            && now.duration_since(since) >= WHEEL_PULSE
        {
            self.wheel_now = None;
            self.wheel_free_at = Some(now + WHEEL_GAP);
        }
        if self.wheel_now.is_none()
            && self.wheel_steps != 0
            && self.wheel_free_at.is_none_or(|t| now >= t)
        {
            let up = self.wheel_steps > 0;
            self.wheel_steps -= if up { 1 } else { -1 };
            self.wheel_now = Some((up, now));
        }
        self.wheel_now.map(|(up, _)| up)
    }
}

/// Clears menu-mouse buttons/wheel on focus loss.
pub(crate) fn on_focus_lost() {
    let mut ui = lock(&UI);
    let in_menu = ui.in_menu;
    *ui = MenuUi {
        in_menu,
        ..Default::default()
    };
}

/// Clears queued menu-mouse clicks/wheel when host gamepad activity arrives.
pub(crate) fn on_pad_activity() {
    on_focus_lost();
}

#[cfg(windows)]
fn client(hwnd: *mut std::ffi::c_void) -> Option<(i32, i32)> {
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: plain Win32 query on a window of this process.
    (unsafe { wm::GetClientRect(hwnd, &mut rect) } != 0 && rect.right > 0 && rect.bottom > 0)
        .then_some((rect.right, rect.bottom))
}

#[cfg(windows)]
fn norm_at(x: i32, y: i32, size: (i32, i32)) -> [f32; 2] {
    [
        (x as f32 / size.0 as f32).clamp(0.0, 1.0),
        (y as f32 / size.1 as f32).clamp(0.0, 1.0),
    ]
}

/// Handles a window mouse message while `ui_mode() == UiMode::Menu`.
/// Returns `true` if the message was consumed by menu mouse.
#[cfg(windows)]
pub(crate) fn window_message(
    hwnd: *mut std::ffi::c_void,
    message: u32,
    wparam: usize,
    lparam: isize,
) -> bool {
    let in_menu = ui_mode() == UiMode::Menu;
    let mut ui = lock(&UI);
    ui.sync(in_menu);
    if !in_menu {
        return false;
    }
    let at = (
        (lparam & 0xffff) as u16 as i16 as i32,
        ((lparam >> 16) & 0xffff) as u16 as i16 as i32,
    );
    let size = client(hwnd);
    let norm = size.map_or_else(cursor_norm, |s| norm_at(at.0, at.1, s));
    let place = |norm: [f32; 2]| {
        let moved = cursor_norm() != norm;
        CURSOR_X.store(norm[0].to_bits(), Ordering::Relaxed);
        CURSOR_Y.store(norm[1].to_bits(), Ordering::Relaxed);
        if moved {
            HOVER_SEQ.fetch_add(1, Ordering::AcqRel);
        }
    };
    match message {
        wm::WM_MOUSEMOVE => {
            if size.is_some() {
                place(norm);
            }
        }
        wm::WM_LBUTTONDOWN => {
            place(norm);
            ui.lmb = true;
            ui.pulse(A);
        }
        wm::WM_LBUTTONUP => {
            ui.lmb = false;
        }
        wm::WM_RBUTTONDOWN => {
            ui.rmb = true;
            ui.pulse(B);
        }
        wm::WM_RBUTTONUP => {
            ui.rmb = false;
        }
        wm::WM_XBUTTONDOWN | wm::WM_XBUTTONUP => {
            let down = message == wm::WM_XBUTTONDOWN;
            let (held, button) = if (wparam >> 16) & 0xffff == 2 {
                (&mut ui.xb2, RIGHT_SHOULDER)
            } else {
                (&mut ui.xb1, LEFT_SHOULDER)
            };
            *held = down;
            if down {
                ui.pulse(button);
            }
        }
        wm::WM_MOUSEWHEEL => {
            let delta = i32::from((wparam >> 16) as u16 as i16);
            ui.feed_wheel(delta);
        }
        _ => return false,
    }
    true
}

/// Returns the virtual pad contribution of menu mouse clicks/wheel during
/// `UiMode::Menu`. `buttons_held` is a bitmask by virtual key (bits 1..=6) so
/// a release missed across focus loss never sticks.
pub(super) fn pad(buttons_held: u32) -> PadState {
    let in_menu = ui_mode() == UiMode::Menu;
    let mut ui = lock(&UI);
    ui.sync(in_menu);
    if !in_menu {
        return PadState::default();
    }
    let held = |vk: u32| buttons_held & (1 << vk) != 0;
    if !held(1) {
        ui.lmb = false;
    }
    if !held(2) {
        ui.rmb = false;
    }
    if !held(5) {
        ui.xb1 = false;
    }
    if !held(6) {
        ui.xb2 = false;
    }
    let now = Instant::now();
    ui.pulses.retain(|(_, at)| now.duration_since(*at) < PULSE);
    let mut buttons = ui.pulses.iter().fold(0, |v, (b, _)| v | b);
    if ui.lmb {
        buttons |= A;
    }
    if ui.rmb {
        buttons |= B;
    }
    if ui.xb1 {
        buttons |= LEFT_SHOULDER;
    }
    if ui.xb2 {
        buttons |= RIGHT_SHOULDER;
    }
    if let Some(up) = ui.step_wheel(now) {
        buttons |= if up { UP } else { DOWN };
    }
    PadState {
        buttons,
        ..Default::default()
    }
}

// ---------------------------------------------------------------------------
// `UI_SCREENS_LOOP` & 9 `FWUI_*` hover-to-select hooks
// ---------------------------------------------------------------------------

/// Area of `rect` (`[x, y, w, h]`) if it contains `(px, py)`.
fn rect_area_at(rect: [f32; 4], px: f32, py: f32) -> Option<f32> {
    let [x, y, w, h] = rect;
    const EPS: f32 = 0.001;
    (w > 0.0
        && h > 0.0
        && px >= x - EPS
        && px <= x + w + EPS
        && py >= y - EPS
        && py <= y + h + EPS)
        .then_some(w * h)
}

/// Whether `r` lies entirely inside `clip` (with 2 px tolerance); no clip = yes.
/// Prevents hovering a partially scrolled list edge row from causing auto-scroll
/// oscillation under a still cursor.
fn rect_inside(r: [f32; 4], clip: Option<[f32; 4]>) -> bool {
    let Some([cx, cy, cw, ch]) = clip else {
        return true;
    };
    let [x, y, w, h] = r;
    const SLACK: f32 = 2.0;
    x >= cx - SLACK && y >= cy - SLACK && x + w <= cx + cw + SLACK && y + h <= cy + ch + SLACK
}

#[cfg(windows)]
mod fwui {
    use super::*;

    #[repr(C, align(16))]
    #[derive(Clone, Copy, Default)]
    struct Vec4([f32; 4]);

    #[repr(C)]
    struct HitTarget {
        widget: u64,
        slot_idx: i32,
        sub_idx: i32,
        item_id0: i32,
        item_id1: i32,
    }

    impl HitTarget {
        fn widget(widget: u64) -> Self {
            Self {
                widget,
                slot_idx: -1,
                sub_idx: -1,
                item_id0: -1,
                item_id1: -1,
            }
        }
    }

    #[derive(Clone, Copy)]
    enum Hover {
        Widget {
            mgr: bool,
            root: u64,
            widget: u64,
        },
        ListItem {
            mgr: bool,
            root: u64,
            list: u64,
            list_widget: u64,
            id0: i32,
        },
    }

    fn consider(best: &mut Option<(f32, Hover)>, area: f32, hover: Hover) {
        if area > 0.0 && best.is_none_or(|(a, _)| area < a) {
            *best = Some((area, hover));
        }
    }

    fn image_bytes(base: usize, rva: usize, n: usize) -> &'static [u8] {
        // SAFETY: validated build 1.0.2.1 image mapped at `base`.
        unsafe { std::slice::from_raw_parts((base + rva) as *const u8, n) }
    }

    unsafe fn widget_from_holder(holder: u64) -> Option<u64> {
        if !ptr_ok(holder) {
            return None;
        }
        let w = unsafe { ((holder + 0x10) as *const u64).read_unaligned() };
        ptr_ok(w).then_some(w)
    }

    unsafe fn widget_visible(w: u64) -> bool {
        if !ptr_ok(w) {
            return false;
        }
        unsafe {
            ptr_ok((w as *const u64).read_unaligned())
                && ((w + 0x148) as *const u32).read_unaligned() & 0x400 == 0
                && ((w + 0x153) as *const u8).read() == 1
                && ((w + 0x155) as *const u8).read() == 1
        }
    }

    unsafe fn focus_input_active(node: u64) -> bool {
        unsafe {
            ptr_ok(node) && {
                let p = ((node + 0x48) as *const u64).read_unaligned();
                ptr_ok(p) && ((p + 0x20) as *const u8).read() != 0
            }
        }
    }

    unsafe fn top_root_widget(mut w: u64) -> u64 {
        for _ in 0..16 {
            let parent = unsafe { ((w + 0x70) as *const u64).read_unaligned() };
            if !ptr_ok(parent) || parent == w {
                break;
            }
            w = parent;
        }
        w
    }

    unsafe fn widget_bounds(base: usize, w: u64) -> Option<[f32; 4]> {
        let mut rect = Vec4::default();
        unsafe {
            let get: unsafe extern "C" fn(u64, *mut [f32; 4]) =
                std::mem::transmute(base + FWUI_GET_BOUNDS);
            get(w, &mut rect.0);
        }
        (rect.0.iter().all(|v| v.is_finite()) && rect.0[2] > 1e-4 && rect.0[3] > 1e-4)
            .then_some(rect.0)
    }

    unsafe fn row_has_highlight(base: usize, row: u64) -> bool {
        if !ptr_ok(row) {
            return false;
        }
        let target = (base as u64).wrapping_add(ROW_HIGHLIGHT_VTABLE);
        unsafe {
            let count = ((row + 0x16c) as *const i32).read_unaligned();
            let children = ((row + 0x170) as *const u64).read_unaligned();
            if !(1..=64).contains(&count) || !ptr_ok(children) {
                return false;
            }
            for i in 0..count as usize {
                let child = ((children + (i * 8) as u64) as *const u64).read_unaligned();
                if ptr_ok(child) && (child as *const u64).read_unaligned() == target {
                    return true;
                }
            }
            false
        }
    }

    unsafe fn hovered_list_item(
        base: usize,
        root: u64,
        px: f32,
        py: f32,
        depth: usize,
        clip: Option<[f32; 4]>,
    ) -> Option<(i32, f32)> {
        unsafe {
            if depth > 5 || !widget_visible(root) {
                return None;
            }
            let count = ((root + 0x16c) as *const i32).read_unaligned();
            let children = ((root + 0x170) as *const u64).read_unaligned();
            if !(1..=512).contains(&count) || !ptr_ok(children) {
                return None;
            }
            let dyn_list: unsafe extern "C" fn(u64) -> u64 =
                std::mem::transmute(base + FWUI_DYN_LIST_WIDGET);
            let item_id0: unsafe extern "C" fn(u64, i32) -> i32 =
                std::mem::transmute(base + FWUI_LIST_ITEM_ID0);
            let is_list = dyn_list(root) != 0;
            let filter_highlight = is_list
                && (0..count as usize).any(|i| {
                    let c = ((children + (i * 8) as u64) as *const u64).read_unaligned();
                    widget_visible(c) && row_has_highlight(base, c)
                });
            let mut best: Option<(i32, f32)> = None;
            for i in 0..count as usize {
                let child = ((children + (i * 8) as u64) as *const u64).read_unaligned();
                if !widget_visible(child) {
                    continue;
                }
                if let Some((id, area)) = hovered_list_item(base, child, px, py, depth + 1, clip)
                    && best.is_none_or(|(_, a)| area < a)
                {
                    best = Some((id, area));
                }
                if is_list
                    && (!filter_highlight || row_has_highlight(base, child))
                    && let Some(bounds) = widget_bounds(base, child)
                    && rect_inside(bounds, clip)
                    && let Some(area) = rect_area_at(bounds, px, py)
                    && best.is_none_or(|(_, a)| area < a)
                {
                    let id = item_id0(root, i as i32);
                    if id != -1 {
                        best = Some((id, area));
                    }
                }
            }
            best
        }
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn walk_focus(
        base: usize,
        mgr: bool,
        root: u64,
        node: u64,
        px: f32,
        py: f32,
        depth: usize,
        best: &mut Option<(f32, Hover)>,
    ) {
        let (children_at, count_at, list_at, focusable) = if mgr {
            (0x58, 0x60, 0x198, base + FWUI_IS_FOCUSABLE_2)
        } else {
            (0x60, 0x68, 0x1a8, base + FWUI_IS_FOCUSABLE_1)
        };
        unsafe {
            if depth > 6 || !focus_input_active(node) {
                return;
            }
            let focusable: unsafe extern "C" fn(u64) -> u8 = std::mem::transmute(focusable);
            let count = ((node + count_at) as *const u16).read_unaligned() as usize;
            let children = ((node + children_at) as *const u64).read_unaligned();
            if (1..=256).contains(&count) && ptr_ok(children) {
                for i in 0..count {
                    let child = ((children + (i * 8) as u64) as *const u64).read_unaligned();
                    if !focus_input_active(child) {
                        continue;
                    }
                    let Some(w) = widget_from_holder(((child + 0x30) as *const u64).read_unaligned())
                    else {
                        continue;
                    };
                    if !widget_visible(w) {
                        continue;
                    }
                    let sub = ((child + count_at) as *const u16).read_unaligned();
                    if sub > 0 {
                        walk_focus(base, mgr, root, child, px, py, depth + 1, best);
                    }
                    if focusable(child) == 0 {
                        continue;
                    }
                    if ((child + list_at) as *const u32).read_unaligned() != 0 {
                        let clip = widget_bounds(base, w);
                        if let Some((id0, area)) = hovered_list_item(base, w, px, py, 0, clip) {
                            consider(
                                best,
                                area,
                                Hover::ListItem {
                                    mgr,
                                    root,
                                    list: child,
                                    list_widget: w,
                                    id0,
                                },
                            );
                        }
                    } else if sub == 0
                        && let Some(bounds) = widget_bounds(base, w)
                        && let Some(area) = rect_area_at(bounds, px, py)
                    {
                        consider(
                            best,
                            area,
                            Hover::Widget {
                                mgr,
                                root,
                                widget: w,
                            },
                        );
                    }
                }
            } else if ((node + list_at) as *const u32).read_unaligned() != 0
                && focusable(node) != 0
                && let Some(w) = widget_from_holder(((node + 0x30) as *const u64).read_unaligned())
                && let Some((id0, area)) =
                    hovered_list_item(base, w, px, py, 0, widget_bounds(base, w))
            {
                consider(
                    best,
                    area,
                    Hover::ListItem {
                        mgr,
                        root,
                        list: node,
                        list_widget: w,
                        id0,
                    },
                );
            }
        }
    }

    unsafe extern "C" fn ui_screens_before(regs: *mut Regs) {
        if ui_mode() != UiMode::Menu {
            return;
        }
        let Some([nx, ny]) = take_hover_if_moved() else {
            return;
        };
        let base = BASE.load(Ordering::Acquire);
        let regs = unsafe { &*regs };
        let count = regs.rcx as u32 as usize;
        let screens = regs.rdx;
        if base == 0 || !(1..=64).contains(&count) || !ptr_ok(screens) {
            return;
        }
        let _ = std::panic::catch_unwind(|| unsafe {
            let mut best = None;
            for i in 0..count {
                let wrapper = ((screens + (i * 8) as u64) as *const u64).read_unaligned();
                if !ptr_ok(wrapper) {
                    continue;
                }
                let kind = ((wrapper + 8) as *const u8).read();
                let obj = (wrapper as *const u64).read_unaligned();
                if kind > 1 || !focus_input_active(obj) {
                    continue;
                }
                let Some(root_w) =
                    widget_from_holder(((obj + 0x30) as *const u64).read_unaligned())
                else {
                    continue;
                };
                if !widget_visible(root_w) {
                    continue;
                }
                let (px, py) = match widget_bounds(base, top_root_widget(root_w)) {
                    Some([rx, ry, rw, rh]) => (rx + nx * rw, ry + ny * rh),
                    None => (nx, ny),
                };
                walk_focus(base, kind == 1, obj, obj, px, py, 0, &mut best);
            }
            let Some((_, hover)) = best else { return };
            let set_target = |mgr: bool, root: u64, widget: u64| {
                let (at, how) = if mgr {
                    (FWUI_MGR_SET_TARGET, 2)
                } else {
                    (FWUI_CTRL_SET_TARGET, 3)
                };
                let f: unsafe extern "C" fn(u64, *const HitTarget, u32) =
                    std::mem::transmute(base + at);
                let target = HitTarget::widget(widget);
                f(root, &target, how);
            };
            match hover {
                Hover::Widget { mgr, root, widget } => set_target(mgr, root, widget),
                Hover::ListItem {
                    mgr,
                    root,
                    list,
                    list_widget,
                    id0,
                } => {
                    if list != root {
                        set_target(mgr, root, list_widget);
                    }
                    let (current, wanted, how, process) = if mgr {
                        (0x190, 0x178, 2, FWUI_MGR_PROCESS_FOCUS)
                    } else {
                        (0x19c, 0x180, 3, FWUI_CTRL_PROCESS_FOCUS)
                    };
                    if ((list + current) as *const i32).read_unaligned() != id0 {
                        ((list + wanted) as *mut u32).write_unaligned(id0 as u32);
                        ((list + wanted + 4) as *mut u32).write_unaligned(u32::MAX);
                        let f: unsafe extern "C" fn(u64, u32, u8) =
                            std::mem::transmute(base + process);
                        f(list, how, 1);
                    }
                }
            }
        });
    }

    /// Installs menu mouse (`UI_SCREENS_LOOP` + 9 `FWUI_*` prologue checks) for
    /// build 1.0.2.1 when `VICTORY_MENU_MOUSE=1` is set. Always records `BASE`
    /// on build 1.0.2.1 so `menu_or_paused()` (`EXTRA_PAUSE` + `UI_MODAL_MGR`)
    /// is available to `mousehook`, `gameinput`, and `lifecycle`.
    ///
    /// # Safety
    /// `base` is the mapped title image and no title thread runs yet.
    pub unsafe fn install(blake3_hex: &str, base: usize) -> bool {
        if !blake3_hex.to_ascii_lowercase().starts_with(BUILD_1_0_2_1) {
            return false;
        }
        BASE.store(base, Ordering::Release);
        if !env_enabled() {
            return false;
        }
        MENUS_ON.store(true, Ordering::Release);
        let same = |rva: usize, bytes: &[u8]| image_bytes(base, rva, bytes.len()) == bytes;
        let fwui_ok = same(FWUI_GET_BOUNDS, &FWUI_GET_BOUNDS_PROLOGUE)
            && same(FWUI_IS_FOCUSABLE_1, &FWUI_IS_FOCUSABLE_1_PROLOGUE)
            && same(FWUI_IS_FOCUSABLE_2, &FWUI_IS_FOCUSABLE_2_PROLOGUE)
            && same(FWUI_DYN_LIST_WIDGET, &FWUI_DYN_LIST_WIDGET_PROLOGUE)
            && same(FWUI_LIST_ITEM_ID0, &FWUI_LIST_ITEM_ID0_PROLOGUE)
            && same(FWUI_CTRL_PROCESS_FOCUS, &FWUI_CTRL_PROCESS_FOCUS_PROLOGUE)
            && same(FWUI_CTRL_SET_TARGET, &FWUI_CTRL_SET_TARGET_PROLOGUE)
            && same(FWUI_MGR_PROCESS_FOCUS, &FWUI_MGR_PROCESS_FOCUS_PROLOGUE)
            && same(FWUI_MGR_SET_TARGET, &FWUI_MGR_SET_TARGET_PROLOGUE);
        if !fwui_ok {
            tracing::warn!("menu mouse: no hover-to-select (FWUI prologue mismatch)");
            return false;
        }
        // SAFETY: validated build 1.0.2.1 image mapped at `base`; prologues verified.
        match unsafe {
            callhook::hook_entry(
                base + UI_SCREENS_LOOP,
                &UI_SCREENS_LOOP_PROLOGUE,
                ui_screens_before,
            )
        } {
            Ok(()) => {
                HOVER_HOOKED.store(true, Ordering::Release);
                tracing::info!("menu mouse: hover-to-select on title menus hooked (VICTORY_MENU_MOUSE=1)");
                true
            }
            Err(e) => {
                tracing::warn!("menu mouse: UI_SCREENS_LOOP hook failed ({e})");
                false
            }
        }
    }
}

#[cfg(windows)]
pub use fwui::install;

#[cfg(not(windows))]
pub unsafe fn install(_blake3_hex: &str, _base: usize) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rect_inside_allows_2px_slack_and_rejects_clipped_edge_rows() {
        let clip = Some([100.0, 200.0, 400.0, 300.0]);
        assert!(rect_inside([100.0, 200.0, 400.0, 40.0], clip));
        assert!(rect_inside([99.0, 199.0, 401.0, 40.0], clip));
        // Partially scrolled out top or bottom edge (> 2 px outside clip).
        assert!(!rect_inside([100.0, 190.0, 400.0, 40.0], clip));
        assert!(!rect_inside([100.0, 470.0, 400.0, 40.0], clip));
        assert!(rect_inside([100.0, 190.0, 400.0, 40.0], None));
    }

    #[test]
    fn rect_area_at_matches_containing_bounds() {
        assert_eq!(rect_area_at([10.0, 20.0, 100.0, 50.0], 50.0, 40.0), Some(5000.0));
        assert_eq!(rect_area_at([10.0, 20.0, 100.0, 50.0], 200.0, 40.0), None);
    }

    #[test]
    fn menu_wheel_steps_pulse_and_respect_gap() {
        let mut ui = MenuUi::default();
        ui.feed_wheel(240);
        let t0 = Instant::now();
        assert_eq!(ui.step_wheel(t0), Some(true));
        assert_eq!(ui.step_wheel(t0 + Duration::from_millis(50)), Some(true));
        // After 70 ms pulse, enters 40 ms release gap.
        assert_eq!(ui.step_wheel(t0 + Duration::from_millis(75)), None);
        // After gap, second notch starts.
        assert_eq!(ui.step_wheel(t0 + Duration::from_millis(120)), Some(true));
        assert_eq!(ui.step_wheel(t0 + Duration::from_millis(200)), None);
    }

    #[test]
    fn menu_or_paused_detects_extra_pause_and_modal() {
        let mut arena = vec![0u8; MENU_PAUSE + 16];
        let base = arena.as_ptr() as usize;
        // Write a dummy non-zero local player pointer so we reach EXTRA_PAUSE / UI_MODAL_MGR.
        arena[LOCAL_PLAYER..LOCAL_PLAYER + 8].copy_from_slice(&0x1000_0000u64.to_le_bytes());

        // SAFETY: `arena` covers all `.data` globals read by `menu_or_paused_in`.
        unsafe {
            assert_eq!(menu_or_paused_in(base), None);

            // EXTRA_PAUSE non-zero -> Some("extra_pause")
            arena[EXTRA_PAUSE..EXTRA_PAUSE + 4].copy_from_slice(&1u32.to_le_bytes());
            assert_eq!(menu_or_paused_in(base), Some("extra_pause"));
            arena[EXTRA_PAUSE..EXTRA_PAUSE + 4].copy_from_slice(&0u32.to_le_bytes());

            // UI_MODAL_MGR -> modal object with +0x14 != 0 -> Some("modal")
            let mut modal = [0u32; 8];
            let modal_ptr = modal.as_mut_ptr();
            modal_ptr.add(0x14 / 4).write_volatile(1);
            arena[UI_MODAL_MGR..UI_MODAL_MGR + 8]
                .copy_from_slice(&(modal_ptr as u64).to_le_bytes());
            assert_eq!(menu_or_paused_in(base), Some("modal"));
            modal_ptr.add(0x14 / 4).write_volatile(0);
            assert_eq!(menu_or_paused_in(base), None);
        }
    }
}
