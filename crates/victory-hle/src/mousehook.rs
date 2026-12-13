//! Direct 1:1 mouse camera (`VICTORY_MOUSE_CAMERA=direct`), dedicated
//! `HWND_MESSAGE` raw-mouse sampling thread (`VICTORY_MOUSE_RAW_THREAD`),
//! lock-free `AtomicPair`, `LookInputBlock` lock detection (`TickLock`), and
//! `same_tick` camera blend sharing for build 1.0.2.1 (RVAs from preferred base
//! `0x140000000`).
//!
//! Ported from Darner (`crates/darner-hle/src/mousehook.rs`, GPL-3.0, TrustNo1)
//! and VODKA / LarpCity (`crates/larp-hle/src/mouselook.rs`, GPL-3.0-or-later).
//!
//! Hooks `look_pull` (`0x140e4e3d0`), the one consumer that fills the
//! `LookInputBlock` `(dHeading, dPitch)` radian deltas for both of the title's
//! look cameras. When it returns, the raw mouse motion since the last call,
//! times the sensitivity, `VICTORY_ADS_SENS` / live `[`/`]` scale, and the
//! title's own zoom scale (`[block + 0x30]`, `[block + 0x34]`), is added to
//! `[block + 0x00]` (heading) and `[block + 0x04]` (pitch): no stick, no dead
//! zone, no smoothing, no acceleration.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::Instant;

use victory_loader::callhook::{self, Regs};

use crate::modules::gameinput;

const PREFERRED: usize = 0x1_4000_0000;
const LOOK_PULL: usize = 0x00e4_e3d0;
const LOOK_PULL_PROLOGUE: [u8; 8] = [0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x55, 0x53];

const ENGINE_TIME_MS: usize = 0x0abb_ef40;
const UI_FRONTEND_ACTIVE: usize = 0x0984_8c01;
const USER_PAUSE: usize = 0x0abb_e2e0;
const MENU_PAUSE: usize = 0x0abb_e2e1;
const SYS_PAUSE: usize = 0x0744_6278;
const LOCAL_PLAYER: usize = 0x0ab5_6e38;
const UI_HUD_MGR: usize = 0x0999_abd8;
const HUD_STD_STATE_VFN: usize = 0x04df_8430;

const HUD_QUICK_SELECT: u32 = 0x2c79_0e9c; // joaat("hud_quick_select"): weapon / equipment / radio wheel
const HUD_PAUSE_MENU: u32 = 0x01c4_6ad2; // joaat("pause_menu")
const HUD_SHOP_MENU: u32 = 0x4ce0_2008; // joaat("shop_menu")

/// Radians per mouse count at `sensitivity = 1.0` (Darner's default).
const DEFAULT_CAMERA_SENS: f32 = 0.0015;
/// The camera counts as live while the title asked for it this recently.
const LIVE_US: u64 = 100_000;
/// If `look_pull` has not run for this long while captured in-world, the title
/// has locked the gameplay camera (e.g. hotwiring, lockpicking, fishing).
const MINIGAME_LOCK_US: u64 = 250_000;
/// Maximum age of the cached radial-wheel hint before falling back to a live HUD check.
const RADIAL_HINT_MAX_AGE_US: u64 = 50_000;

/// Raw-input ownership watchdog timer ID and period (1 s).
const RAW_OWNER_TIMER: usize = 1;
const RAW_OWNER_CHECK_MS: u32 = 1000;

/// Two `i32` mouse counters packed into one `AtomicU64` so `(dx, dy)` are
/// always accumulated and drained as an indivisible pair without diagonal
/// tearing or cross-lane carry leaks.
pub(crate) struct AtomicPair(AtomicU64);

impl AtomicPair {
    pub(crate) const fn new() -> Self {
        Self(AtomicU64::new(0))
    }

    #[inline]
    fn pack(dx: i32, dy: i32) -> u64 {
        u64::from(dx as u32) | (u64::from(dy as u32) << 32)
    }

    #[inline]
    fn unpack(bits: u64) -> (i32, i32) {
        (bits as u32 as i32, (bits >> 32) as u32 as i32)
    }

    pub(crate) fn add(&self, dx: i32, dy: i32) {
        if dx == 0 && dy == 0 {
            return;
        }
        let mut cur = self.0.load(Ordering::Relaxed);
        loop {
            let (cx, cy) = Self::unpack(cur);
            let next = Self::pack(cx.wrapping_add(dx), cy.wrapping_add(dy));
            match self
                .0
                .compare_exchange_weak(cur, next, Ordering::Release, Ordering::Relaxed)
            {
                Ok(_) => return,
                Err(actual) => cur = actual,
            }
        }
    }

    pub(crate) fn take(&self) -> (i32, i32) {
        Self::unpack(self.0.swap(0, Ordering::AcqRel))
    }

    pub(crate) fn clear(&self) {
        self.0.store(0, Ordering::Relaxed);
    }
}

/// A slow render frame can outlast [`LIVE_US`] even with continuous raw input
/// (`#824`). Track the last motion packet timestamp to distinguish continuous
/// motion across a frame hitch from a stale accumulated mouse movement while
/// bounding total gap at [`MINIGAME_LOCK_US`].
struct LookMotion {
    counts: AtomicPair,
    last_motion_us: AtomicU64,
}

impl LookMotion {
    const fn new() -> Self {
        Self {
            counts: AtomicPair::new(),
            last_motion_us: AtomicU64::new(0),
        }
    }

    fn add(&self, dx: i32, dy: i32, now: u64) {
        if dx != 0 || dy != 0 {
            // Publish before the release on `counts` so any drain observing this
            // packet sees a timestamp at least as recent as the packet.
            self.last_motion_us.store(now, Ordering::Relaxed);
            self.counts.add(dx, dy);
        }
    }

    fn take(&self, last_look: u64, now: u64) -> Option<(i32, i32)> {
        let counts = self.counts.take();
        if last_look == 0 {
            return None;
        }
        let gap = now.saturating_sub(last_look);
        if gap >= MINIGAME_LOCK_US
            || (gap > LIVE_US
                && now.saturating_sub(self.last_motion_us.load(Ordering::Relaxed)) > LIVE_US)
        {
            return None;
        }
        Some(counts)
    }

    fn clear(&self) {
        // A timestamp without counts cannot move the camera; avoid erasing a
        // racing packet's timestamp.
        self.counts.clear();
    }
}

/// Decides whether two camera calls belong to the same engine tick (survives
/// > 1.5 ms frame spikes when `engine_ms` matches, capped at 50 ms).
#[inline]
fn same_tick(last_us: u64, now: u64, last_ms: u32, engine_ms: u32) -> bool {
    let dt = now.saturating_sub(last_us);
    dt < 1_500 || (engine_ms != 0 && engine_ms == last_ms && dt < 50_000)
}

/// Decides whether a secondary camera block should reuse the latched delta from
/// the same engine tick.
#[inline]
fn share_latched(
    last_block: usize,
    block: usize,
    last_us: u64,
    now: u64,
    last_ms: u32,
    engine_ms: u32,
) -> bool {
    if last_block == 0 || block == last_block {
        return false;
    }
    same_tick(last_us, now, last_ms, engine_ms)
}

/// Tracks whether every `LookInputBlock` in the current tick disabled camera look.
/// The first block of the next tick confirms a lock; any live block cancels it
/// immediately so an idle secondary camera never locks out the live camera.
struct TickLock {
    start_us: u64,
    start_ms: u32,
    all_locked: bool,
    locked: bool,
}

impl TickLock {
    const NEW: Self = Self {
        start_us: 0,
        start_ms: 0,
        all_locked: false,
        locked: false,
    };

    fn record(&mut self, now: u64, engine_ms: u32, block_locked: bool) -> bool {
        if self.start_us == 0 || !same_tick(self.start_us, now, self.start_ms, engine_ms) {
            self.locked = self.all_locked;
            self.start_us = now;
            self.start_ms = engine_ms;
            self.all_locked = true;
        }
        self.all_locked &= block_locked;
        self.locked &= block_locked;
        self.locked
    }
}

/// The image, once the look hook is in (0: not hooked).
static BASE: AtomicUsize = AtomicUsize::new(0);
static AFTER: AtomicUsize = AtomicUsize::new(0);
/// Cached radial-wheel flag refreshed on the input poll so `look_returned` avoids
/// walking the HUD table on the camera thread.
static RADIAL_WHEEL_CACHED: AtomicBool = AtomicBool::new(false);
static RADIAL_WHEEL_CACHED_US: AtomicU64 = AtomicU64::new(0);
/// Published by [`TickLock`] when every camera block in a tick has look disabled.
static LOOK_LOCKED_BY_BLOCK: AtomicBool = AtomicBool::new(false);
static TICK_LOCK: Mutex<TickLock> = Mutex::new(TickLock::NEW);
/// Mouse counts not yet given to the camera (lock-free packed pair + timestamp).
static CAM_DELTA: LookMotion = LookMotion::new();
/// When the title last asked for the camera (µs since [`START`]; 0: never).
static LAST_LOOK_US: AtomicU64 = AtomicU64::new(0);
/// `(block, when_us, engine_ms, dx, dy)` of the last hand-out, for blending cameras.
static BLEND_LATCH: Mutex<(usize, u64, u32, i32, i32)> = Mutex::new((0, 0, 0, 0, 0));
/// Live sensitivity multiplier adjusted by `[`/`]` (±15%).
static LIVE_SENS_MULT_BITS: AtomicU32 = AtomicU32::new(1.0_f32.to_bits());
/// True while our dedicated `HWND_MESSAGE` raw-mouse thread owns mouse raw input.
static RAW_THREAD_ACTIVE: AtomicBool = AtomicBool::new(false);
static START: LazyLock<Instant> = LazyLock::new(Instant::now);

/// Direct camera is opt-in: `VICTORY_MOUSE_CAMERA=direct|1|on|true|native`.
/// Unset or `stick|0|off|false|emulated` keeps the emulated right stick.
fn parse_direct_camera(value: Option<&str>) -> bool {
    match value.map(|v| v.trim().to_ascii_lowercase()) {
        Some(v) => matches!(v.as_str(), "direct" | "1" | "on" | "true" | "native"),
        None => false,
    }
}

/// Direct 1:1 mouse camera is on only when asked for and MnK look is active.
static WANTED: LazyLock<bool> = LazyLock::new(|| {
    gameinput::mnk_enabled()
        && parse_direct_camera(std::env::var("VICTORY_MOUSE_CAMERA").ok().as_deref())
});

/// Radians per count at `sensitivity = 1.0` (`VICTORY_MOUSE_CAMERA_SENS`).
static CAMERA_SENS: LazyLock<f32> = LazyLock::new(|| {
    std::env::var("VICTORY_MOUSE_CAMERA_SENS")
        .ok()
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite() && (0.00005..=0.05).contains(v))
        .unwrap_or(DEFAULT_CAMERA_SENS)
});

thread_local! {
    /// Calls of `look_pull` under way on this thread: `(real_ret, block)`.
    static LOOK_CALLS: RefCell<Vec<(u64, u64)>> = const { RefCell::new(Vec::new()) };
}

fn now_us() -> u64 {
    START.elapsed().as_micros() as u64 + 1
}

fn ptr_ok(at: u64) -> bool {
    at >= 0x1_0000 && (at >> 47) == 0 && (at & 3) == 0
}

fn image_size(base: usize) -> usize {
    // SAFETY: a mapped image keeps its headers (`e_lfanew` at 0x3c, `SizeOfImage` at +0x50).
    unsafe {
        let nt = base + ((base + 0x3c) as *const u32).read_unaligned() as usize;
        ((nt + 0x50) as *const u32).read_unaligned() as usize
    }
}

fn bytes(base: usize, rva: usize, n: usize) -> Vec<u8> {
    if rva.saturating_add(n) > image_size(base) {
        return Vec::new();
    }
    // SAFETY: inside the mapped image, whose headers gave its size.
    unsafe { std::slice::from_raw_parts((base + rva) as *const u8, n) }.to_vec()
}

/// Whether the direct 1:1 mouse camera hook is installed.
pub fn active() -> bool {
    BASE.load(Ordering::Acquire) != 0
}

/// Scales the live direct-camera sensitivity multiplier by `factor` (`[` / `]`: ±15%),
/// clamped to `0.10..=10.0`, returning the effective radians/count.
pub(crate) fn adjust_sensitivity(factor: f32) -> f32 {
    let mut cur = LIVE_SENS_MULT_BITS.load(Ordering::Relaxed);
    let next_mult = loop {
        let mult = f32::from_bits(cur);
        let next = (mult * factor).clamp(0.10, 10.0);
        match LIVE_SENS_MULT_BITS.compare_exchange_weak(
            cur,
            next.to_bits(),
            Ordering::AcqRel,
            Ordering::Relaxed,
        ) {
            Ok(_) => break next,
            Err(observed) => cur = observed,
        }
    };
    *CAMERA_SENS * next_mult
}

/// Live sensitivity multiplier from `[` / `]` hotkeys.
pub(crate) fn live_sensitivity_multiplier() -> f32 {
    f32::from_bits(LIVE_SENS_MULT_BITS.load(Ordering::Relaxed))
}

/// Refreshes the cached radial-wheel state from the input poll thread.
pub fn refresh_radial_wheel_cache() -> bool {
    let open = is_radial_wheel_active();
    RADIAL_WHEEL_CACHED.store(open, Ordering::Relaxed);
    RADIAL_WHEEL_CACHED_US.store(now_us(), Ordering::Release);
    open
}

fn cached_radial_wheel_active() -> bool {
    let last = RADIAL_WHEEL_CACHED_US.load(Ordering::Acquire);
    if last != 0 && now_us().saturating_sub(last) <= RADIAL_HINT_MAX_AGE_US {
        RADIAL_WHEEL_CACHED.load(Ordering::Relaxed)
    } else {
        is_radial_wheel_active()
    }
}

/// Cached radial-wheel check for `native_actions` and `gameinput`.
pub fn radial_wheel_active() -> bool {
    cached_radial_wheel_active()
}

/// True when `LookInputBlock` disabled camera look on every block of a tick, or
/// when `look_pull` has gone idle for `MINIGAME_LOCK_US` while captured in-world.
pub(crate) fn camera_locked_for_minigame() -> bool {
    if !active() || !gameinput::mouse_captured() {
        return false;
    }
    if LOOK_LOCKED_BY_BLOCK.load(Ordering::Relaxed) {
        return true;
    }
    let last = LAST_LOOK_US.load(Ordering::Relaxed);
    last != 0 && now_us().saturating_sub(last) >= MINIGAME_LOCK_US
}

/// Raw mouse motion (counts), from `WM_INPUT` while the mouse is captured.
pub fn add_motion(dx: i32, dy: i32) {
    if BASE.load(Ordering::Relaxed) != 0 {
        CAM_DELTA.add(dx, dy, now_us());
    }
}

/// Drops motion not yet given to the camera (the mouse was let go or context changed).
pub fn clear_motion() {
    let mut latch = BLEND_LATCH.lock().unwrap_or_else(|e| e.into_inner());
    *latch = (0, 0, 0, 0, 0);
    CAM_DELTA.clear();
}

/// Whether the mouse turns the camera directly now: the hook is in, the
/// title asked for the camera lately, look is not locked on `LookInputBlock`,
/// and no weapon / radio wheel or UI owns the mouse.
pub fn camera_live() -> bool {
    if BASE.load(Ordering::Relaxed) == 0
        || LOOK_LOCKED_BY_BLOCK.load(Ordering::Relaxed)
        || gameinput::right_stick_mouse_active()
        || gameinput::stick_drag_active()
        || gameinput::flight_mouse_active()
        || crate::mapmouse::has_mouse()
        || gameinput::menumouse::has_mouse()
    {
        return false;
    }
    let last = LAST_LOOK_US.load(Ordering::Relaxed);
    last != 0 && now_us().saturating_sub(last) < LIVE_US && !cached_radial_wheel_active()
}

/// The motion since the last hand-out; repeated for a second camera blending in
/// during the same engine tick (`same_tick`). Motion gathered while the camera
/// was not asked for (menus, the map) is dropped so the view never jumps.
fn take_motion(block: usize, engine_ms: u32) -> (i32, i32) {
    let now = now_us();
    let last = LAST_LOOK_US.swap(now, Ordering::Relaxed);
    let mut latch = BLEND_LATCH.lock().unwrap_or_else(|e| e.into_inner());
    let (last_block, last_us, last_ms, last_dx, last_dy) = *latch;
    if share_latched(last_block, block, last_us, now, last_ms, engine_ms) {
        return (last_dx, last_dy);
    }
    let (dx, dy) = CAM_DELTA.take(last, now).unwrap_or((0, 0));
    *latch = (block, now, engine_ms, dx, dy);
    (dx, dy)
}

unsafe extern "C" fn look_entered(regs: *mut Regs) {
    // SAFETY: `callhook`'s saved volatile registers and stack return slot.
    let regs = unsafe { &mut *regs };
    let block = regs.rcx;
    if !ptr_ok(block) {
        return;
    }
    LOOK_CALLS.with(|c| c.borrow_mut().push((regs.ret, block)));
    regs.ret = AFTER.load(Ordering::Relaxed) as u64;
}

unsafe extern "C" fn look_returned(_rax: u64, slot: *mut u64) {
    let Some((ret, block)) = LOOK_CALLS.with(|c| c.borrow_mut().pop()) else {
        tracing::error!("mouse look hook: a return was lost (no matching look_pull entry)");
        return;
    };
    // SAFETY: `after_code`'s return-address slot on the stack.
    unsafe { *slot = ret };

    // Check if GTA VI's own `look_pull` disabled camera look on this block:
    // `[block + 0x34c] == 0`, or `[block + 0x20/+0x24]` both 0, or `[block + 0x30/+0x34]` both 0.
    let block_addr = block as usize;
    let block_locked = unsafe {
        let Some(count) = crate::memcheck::read::<u32>(block_addr + 0x34c) else {
            return;
        };
        let Some(s20) = crate::memcheck::read::<f32>(block_addr + 0x20) else {
            return;
        };
        let Some(s24) = crate::memcheck::read::<f32>(block_addr + 0x24) else {
            return;
        };
        let Some(s30) = crate::memcheck::read::<f32>(block_addr + 0x30) else {
            return;
        };
        let Some(s34) = crate::memcheck::read::<f32>(block_addr + 0x34) else {
            return;
        };
        count == 0 || (s20 == 0.0 && s24 == 0.0) || (s30 == 0.0 && s34 == 0.0)
    };
    let base = BASE.load(Ordering::Relaxed);
    // SAFETY: `ENGINE_TIME_MS` lies in mapped `.data` when `base != 0`, guarded via `memcheck`.
    let now_ms = if base != 0 {
        unsafe { crate::memcheck::read::<u32>(base + ENGINE_TIME_MS).unwrap_or(0) }
    } else {
        0
    };
    let locked = {
        let mut tick = TICK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let locked = tick.record(now_us(), now_ms, block_locked);
        let changed = LOOK_LOCKED_BY_BLOCK.swap(locked, Ordering::Relaxed) != locked;
        drop(tick);
        if changed {
            tracing::info!(
                locked,
                "mouse camera: LookInputBlock camera-look lock state changed"
            );
        }
        locked
    };
    if block_locked {
        if locked {
            clear_motion();
        }
        return;
    }

    if !gameinput::mouse_captured() {
        clear_motion();
        LAST_LOOK_US.store(now_us(), Ordering::Relaxed);
        return;
    }
    if cached_radial_wheel_active()
        || gameinput::right_stick_mouse_active()
        || gameinput::positional_stick_active()
        || gameinput::stick_drag_active()
        || gameinput::flight_mouse_active()
        || crate::mapmouse::has_mouse()
        || gameinput::menumouse::has_mouse()
    {
        clear_motion();
        return;
    }
    let (dx, dy) = take_motion(block as usize, now_ms);
    if dx == 0 && dy == 0 {
        return;
    }
    let _ = std::panic::catch_unwind(|| {
        let sens = *CAMERA_SENS
            * live_sensitivity_multiplier()
            * gameinput::camera_look_sensitivity()
            * gameinput::look_scale();
        let invert_y = gameinput::look_invert_y();
        // SAFETY: `block` is the live `LookInputBlock` whose callee just
        // filled `+0x00..+0x38`; guarded through `memcheck`.
        unsafe {
            let Some(zoom_x) = crate::memcheck::read::<f32>(block_addr + 0x30) else {
                return;
            };
            let Some(zoom_y) = crate::memcheck::read::<f32>(block_addr + 0x34) else {
                return;
            };
            let sx = if zoom_x.is_finite() && (0.02..=2.0).contains(&zoom_x) {
                zoom_x
            } else {
                1.0
            };
            let sy = if zoom_y.is_finite() && (0.02..=2.0).contains(&zoom_y) {
                zoom_y
            } else {
                1.0
            };
            // Z up, right handed: mouse right (+dx) turns clockwise (-heading),
            // mouse up (-dy) raises pitch.
            let dh = -(dx as f32) * sens * sx;
            let dp = if invert_y { dy as f32 } else { -(dy as f32) } * sens * sy;
            let Some(cur_h) = crate::memcheck::read::<f32>(block_addr) else {
                return;
            };
            let Some(cur_p) = crate::memcheck::read::<f32>(block_addr + 0x04) else {
                return;
            };
            let _ = crate::memcheck::write::<f32>(
                block_addr,
                if cur_h.is_finite() { cur_h + dh } else { dh },
            );
            let _ = crate::memcheck::write::<f32>(
                block_addr + 0x04,
                if cur_p.is_finite() { cur_p + dp } else { dp },
            );
            let _ = crate::memcheck::write::<f32>(block_addr + 0x8c, 1.0);
            let _ = crate::memcheck::write::<u32>(block_addr + 0x90, now_ms);
            let _ = crate::memcheck::write::<u8>(block_addr + 0x94, 1);
        }
    });
}

// ---------------------------------------------------------------------------
// Dedicated HWND_MESSAGE Raw Mouse Thread (`VICTORY_MOUSE_RAW_THREAD`)
// ---------------------------------------------------------------------------

fn raw_thread_enabled() -> bool {
    !matches!(
        std::env::var("VICTORY_MOUSE_RAW_THREAD")
            .ok()
            .as_deref()
            .map(str::trim),
        Some("0" | "off" | "OFF" | "false" | "FALSE" | "no" | "NO")
    )
}

/// True while the dedicated `HWND_MESSAGE` raw-mouse thread owns raw mouse
/// registration (lifecycle skips registering / handling `WM_INPUT` mouse).
pub(crate) fn raw_thread_active() -> bool {
    RAW_THREAD_ACTIVE.load(Ordering::Acquire)
}

#[derive(Debug, PartialEq, Eq)]
enum MouseOwner {
    Ours,
    Other(usize),
    Unregistered,
}

fn mouse_owner(
    devices: &[windows_sys::Win32::UI::Input::RAWINPUTDEVICE],
    ours: *mut std::ffi::c_void,
) -> MouseOwner {
    match devices
        .iter()
        .find(|d| d.usUsagePage == 0x01 && d.usUsage == 0x02)
    {
        Some(d) if d.hwndTarget == ours => MouseOwner::Ours,
        Some(d) => MouseOwner::Other(d.hwndTarget as usize),
        None => MouseOwner::Unregistered,
    }
}

fn registered_raw_devices() -> Option<Vec<windows_sys::Win32::UI::Input::RAWINPUTDEVICE>> {
    use windows_sys::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;
    use windows_sys::Win32::UI::Input::{GetRegisteredRawInputDevices, RAWINPUTDEVICE};
    let mut list = vec![RAWINPUTDEVICE::default(); 8];
    for _ in 0..3 {
        let mut count = list.len() as u32;
        // SAFETY: `list` has room for `count` entries of `RAWINPUTDEVICE`.
        let got = unsafe {
            GetRegisteredRawInputDevices(
                list.as_mut_ptr(),
                &mut count,
                size_of::<RAWINPUTDEVICE>() as u32,
            )
        };
        if got != u32::MAX {
            list.truncate(got as usize);
            return Some(list);
        }
        let short =
            std::io::Error::last_os_error().raw_os_error() == Some(ERROR_INSUFFICIENT_BUFFER as i32);
        if !short || count as usize <= list.len() {
            return None;
        }
        list.resize(count as usize, RAWINPUTDEVICE::default());
    }
    None
}

fn window_class(hwnd: usize) -> String {
    use windows_sys::Win32::UI::WindowsAndMessaging::GetClassNameW;
    let mut buf = [0u16; 128];
    // SAFETY: plain query into local stack buffer.
    let n = unsafe {
        GetClassNameW(
            hwnd as *mut std::ffi::c_void,
            buf.as_mut_ptr(),
            buf.len() as i32,
        )
    };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn raw_mouse_still_ours(ours: *mut std::ffi::c_void) -> bool {
    let Some(devices) = registered_raw_devices() else {
        return true;
    };
    match mouse_owner(&devices, ours) {
        MouseOwner::Ours => return true,
        MouseOwner::Other(0) => tracing::warn!(
            "mouse input: another component took raw mouse input (untargeted); dedicated raw-mouse thread stopping, falling back to game window pump"
        ),
        MouseOwner::Other(hwnd) => tracing::warn!(
            target_window = format_args!("{hwnd:#x}"),
            class = %window_class(hwnd),
            "mouse input: another component took raw mouse input; dedicated raw-mouse thread stopping, falling back to game window pump"
        ),
        MouseOwner::Unregistered => tracing::warn!(
            "mouse input: raw mouse input was unregistered; dedicated raw-mouse thread stopping, falling back to game window pump"
        ),
    }
    false
}

fn handle_raw_mouse_packet(lparam: isize) {
    use windows_sys::Win32::UI::Input::{
        GetRawInputData, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, RAWINPUT, RAWINPUTHEADER, RID_INPUT,
        RIM_TYPEMOUSE,
    };
    let mut buf = [0u64; 8];
    let mut size = size_of_val(&buf) as u32;
    // SAFETY: 64-byte aligned buffer large enough for a mouse RAWINPUT packet (48 bytes on x64).
    let read = unsafe {
        GetRawInputData(
            lparam as HRAWINPUT,
            RID_INPUT,
            buf.as_mut_ptr().cast(),
            &mut size,
            size_of::<RAWINPUTHEADER>() as u32,
        )
    };
    if read == u32::MAX || (read as usize) < size_of::<RAWINPUTHEADER>() {
        return;
    }
    // SAFETY: aligned buffer holding at least RAWINPUTHEADER.
    let raw = unsafe { &*(buf.as_ptr() as *const RAWINPUT) };
    if raw.header.dwType != RIM_TYPEMOUSE {
        return;
    }
    // SAFETY: verified `RIM_TYPEMOUSE`.
    let mouse = unsafe { &raw.data.mouse };
    if mouse.usFlags & MOUSE_MOVE_ABSOLUTE as u16 != 0 {
        return;
    }
    let (dx, dy) = (mouse.lLastX, mouse.lLastY);
    if dx == 0 && dy == 0 {
        return;
    }
    crate::vehicle::note_mouse_motion();
    gameinput::note_mouse_raw(dx, dy);
    if gameinput::mouse_look_active()
        && gameinput::mouse_captured()
        && !crate::mapmouse::has_mouse()
        && !gameinput::menumouse::has_mouse()
    {
        gameinput::mouse_moved(dx, dy);
        add_motion(dx, dy);
    }
}

unsafe extern "system" fn raw_wndproc(
    hwnd: *mut std::ffi::c_void,
    msg: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    use windows_sys::Win32::UI::WindowsAndMessaging::{DefWindowProcW, WM_INPUT};
    if msg == WM_INPUT {
        handle_raw_mouse_packet(lparam);
    }
    // SAFETY: Win32 requires DefWindowProcW on WM_INPUT to release the input buffer.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Starts the dedicated `HWND_MESSAGE` raw-mouse sampling thread (`"victory-raw-mouse"`,
/// `THREAD_PRIORITY_ABOVE_NORMAL`, `RIDEV_INPUTSINK`, 1 s ownership watchdog) once,
/// whenever `gameinput::mouse_look_active()` is true (unless `VICTORY_MOUSE_RAW_THREAD=0`).
pub(crate) fn ensure_raw_input_thread() {
    static STARTED: OnceLock<()> = OnceLock::new();
    if !gameinput::mouse_look_active() {
        return;
    }
    if !raw_thread_enabled() {
        STARTED.get_or_init(|| {
            tracing::info!(
                "mouse input: dedicated raw-mouse thread disabled (VICTORY_MOUSE_RAW_THREAD=0); using game window pump"
            );
        });
        return;
    }
    STARTED.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
        let spawned = std::thread::Builder::new()
            .name("victory-raw-mouse".into())
            .spawn(move || {
                use windows_sys::Win32::Foundation::ERROR_CLASS_ALREADY_EXISTS;
                use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
                use windows_sys::Win32::System::Threading::{
                    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
                };
                use windows_sys::Win32::UI::Input::{
                    RAWINPUTDEVICE, RIDEV_INPUTSINK, RegisterRawInputDevices,
                };
                use windows_sys::Win32::UI::WindowsAndMessaging::{
                    CreateWindowExW, DestroyWindow, DispatchMessageW, GetMessageW, HWND_MESSAGE,
                    KillTimer, MSG, RegisterClassExW, SetTimer, WM_TIMER, WNDCLASSEXW,
                };
                // SAFETY: raising this lightweight I/O thread avoids mouse jitter under heavy CPU load.
                unsafe {
                    SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
                }
                let class_name: Vec<u16> = "VictoryRawMouseInput\0".encode_utf16().collect();
                // SAFETY: null requests the current executable's HMODULE.
                let hinstance = unsafe { GetModuleHandleW(std::ptr::null()) };
                let wc = WNDCLASSEXW {
                    cbSize: size_of::<WNDCLASSEXW>() as u32,
                    style: 0,
                    lpfnWndProc: Some(raw_wndproc),
                    cbClsExtra: 0,
                    cbWndExtra: 0,
                    hInstance: hinstance,
                    hIcon: std::ptr::null_mut(),
                    hCursor: std::ptr::null_mut(),
                    hbrBackground: std::ptr::null_mut(),
                    lpszMenuName: std::ptr::null(),
                    lpszClassName: class_name.as_ptr(),
                    hIconSm: std::ptr::null_mut(),
                };
                if unsafe { RegisterClassExW(&wc) } == 0 {
                    let err = std::io::Error::last_os_error();
                    if err.raw_os_error() != Some(ERROR_CLASS_ALREADY_EXISTS as i32) {
                        let _ = tx.send(Err(format!("RegisterClassExW failed: {err}")));
                        return;
                    }
                }
                let hwnd = unsafe {
                    CreateWindowExW(
                        0,
                        class_name.as_ptr(),
                        std::ptr::null(),
                        0,
                        0,
                        0,
                        0,
                        0,
                        HWND_MESSAGE,
                        std::ptr::null_mut(),
                        hinstance,
                        std::ptr::null(),
                    )
                };
                if hwnd.is_null() {
                    let err = std::io::Error::last_os_error();
                    let _ = tx.send(Err(format!("CreateWindowExW(HWND_MESSAGE) failed: {err}")));
                    return;
                }
                if unsafe { SetTimer(hwnd, RAW_OWNER_TIMER, RAW_OWNER_CHECK_MS, None) } == 0 {
                    let err = std::io::Error::last_os_error();
                    unsafe { DestroyWindow(hwnd) };
                    let _ = tx.send(Err(format!("SetTimer failed: {err}")));
                    return;
                }
                let rid = RAWINPUTDEVICE {
                    usUsagePage: 0x01,
                    usUsage: 0x02,
                    dwFlags: RIDEV_INPUTSINK,
                    hwndTarget: hwnd,
                };
                if unsafe { RegisterRawInputDevices(&rid, 1, size_of::<RAWINPUTDEVICE>() as u32) }
                    == 0
                {
                    let err = std::io::Error::last_os_error();
                    unsafe {
                        KillTimer(hwnd, RAW_OWNER_TIMER);
                        DestroyWindow(hwnd);
                    }
                    let _ = tx.send(Err(format!("RegisterRawInputDevices failed: {err}")));
                    return;
                }
                RAW_THREAD_ACTIVE.store(true, Ordering::Release);
                let _ = tx.send(Ok(()));
                let mut msg: MSG = unsafe { std::mem::zeroed() };
                while unsafe { GetMessageW(&mut msg, hwnd, 0, 0) } > 0 {
                    if msg.message == WM_TIMER && msg.wParam == RAW_OWNER_TIMER {
                        if !raw_mouse_still_ours(hwnd) {
                            break;
                        }
                        continue;
                    }
                    unsafe { DispatchMessageW(&msg) };
                }
                RAW_THREAD_ACTIVE.store(false, Ordering::Release);
                unsafe {
                    KillTimer(hwnd, RAW_OWNER_TIMER);
                    DestroyWindow(hwnd);
                }
            });
        match spawned {
            Ok(_) => match rx.recv_timeout(std::time::Duration::from_millis(500)) {
                Ok(Ok(())) => {
                    tracing::info!(
                        "mouse input: dedicated raw-mouse thread active (decoupled from game window pump)"
                    );
                }
                Ok(Err(why)) => {
                    tracing::warn!(
                        why,
                        "mouse input: dedicated raw-mouse thread unavailable; falling back to game window pump"
                    );
                }
                Err(_) => {
                    tracing::warn!(
                        "mouse input: dedicated raw-mouse thread timed out; falling back to game window pump"
                    );
                }
            },
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "mouse input: could not spawn raw-mouse thread; falling back to game window pump"
                );
            }
        }
    });
}

// ---------------------------------------------------------------------------
// HUD table / radial wheel check
// ---------------------------------------------------------------------------

unsafe fn hud_comp_visible(base: usize, entries: u64, count: usize, hash: u32) -> bool {
    let (mut lo, mut hi) = (0usize, count);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let entry = entries + (mid * 16) as u64;
        // SAFETY: guarded through `memcheck::read`.
        let Some(entry_hash) = (unsafe { crate::memcheck::read::<u32>(entry as usize) }) else {
            return false;
        };
        match entry_hash.cmp(&hash) {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => {
                // SAFETY: each pointer is guarded through `memcheck::read`.
                unsafe {
                    let Some(comp) = crate::memcheck::read::<u64>((entry + 8) as usize) else {
                        return false;
                    };
                    if !ptr_ok(comp) {
                        return false;
                    }
                    let Some(vtbl) = crate::memcheck::read::<u64>(comp as usize) else {
                        return false;
                    };
                    if !ptr_ok(vtbl)
                        || crate::memcheck::read::<u64>((vtbl + 0x28) as usize)
                            != Some((base + HUD_STD_STATE_VFN) as u64)
                    {
                        return false;
                    }
                    if crate::memcheck::read::<u8>((comp + 0x3a) as usize) != Some(2)
                        || crate::memcheck::read::<u16>((comp + 0x38) as usize) != Some(0)
                    {
                        return false;
                    }
                    let Some(vis) = crate::memcheck::read::<u32>((comp + 0x34) as usize) else {
                        return false;
                    };
                    return (vis & 2) != 0 || (vis & 1) == 0;
                }
            }
        }
    }
    false
}

unsafe fn hud_table(base: usize) -> Option<(u64, usize)> {
    // SAFETY: `base + UI_HUD_MGR` lies in the known build's `.data`, guarded via `memcheck`.
    unsafe {
        let mgr = crate::memcheck::read::<u64>(base + UI_HUD_MGR)?;
        if !ptr_ok(mgr) {
            return None;
        }
        let entries = crate::memcheck::read::<u64>((mgr + 0x20) as usize)?;
        let count = crate::memcheck::read::<u16>((mgr + 0x28) as usize)? as usize;
        ((1..=4096).contains(&count) && ptr_ok(entries)).then_some((entries, count))
    }
}

/// Whether the title shows its weapon / equipment / radio wheel
/// (`hud_quick_select`), and no pause or shop menu.
pub fn is_radial_wheel_active() -> bool {
    let base = BASE.load(Ordering::Acquire);
    if base == 0 {
        return false;
    }
    // SAFETY: `BASE` is set only for the known build; guarded through `memcheck`.
    unsafe {
        if crate::memcheck::read::<u8>(base + UI_FRONTEND_ACTIVE) != Some(0)
            || crate::memcheck::read::<u8>(base + USER_PAUSE) != Some(0)
            || crate::memcheck::read::<u8>(base + MENU_PAUSE) != Some(0)
            || crate::memcheck::read::<u8>(base + SYS_PAUSE) != Some(0)
            || crate::memcheck::read::<u64>(base + LOCAL_PLAYER).is_none_or(|p| p == 0)
        {
            return false;
        }
        if let Some((entries, count)) = hud_table(base) {
            if hud_comp_visible(base, entries, count, HUD_PAUSE_MENU)
                || hud_comp_visible(base, entries, count, HUD_SHOP_MENU)
            {
                return false;
            }
            return hud_comp_visible(base, entries, count, HUD_QUICK_SELECT);
        }
    }
    false
}

/// Places the look hook when `VICTORY_MOUSE_CAMERA=direct` and the image is
/// build 1.0.2.1 (its hook's prologue matches). Also starts the dedicated
/// raw-mouse thread whenever `gameinput::mouse_look_active()` is true.
///
/// # Safety
/// `base` is the mapped title image and no title thread runs yet.
pub unsafe fn install(base: usize) {
    ensure_raw_input_thread();
    let found = bytes(base, LOOK_PULL, LOOK_PULL_PROLOGUE.len());
    if found == LOOK_PULL_PROLOGUE {
        // Record base for `menumouse::menu_or_paused()` even if direct camera is off.
        gameinput::menumouse::set_image_base(base);
    }
    if !*WANTED {
        return;
    }
    if found != LOOK_PULL_PROLOGUE {
        tracing::warn!(
            ?found,
            "mouse camera: the title's look function differs (another build?): the mouse stays on the right stick"
        );
        return;
    }
    let stub = match callhook::after_stub(look_returned) {
        Ok(stub) => stub,
        Err(e) => {
            tracing::warn!(error = %e, "mouse camera: no direct camera (after_stub failed)");
            return;
        }
    };
    AFTER.store(stub, Ordering::Relaxed);
    BASE.store(base, Ordering::Release);
    // SAFETY: the caller's promise; `hook_entry` checks the 8-byte prologue again.
    match unsafe { callhook::hook_entry(base + LOOK_PULL, &LOOK_PULL_PROLOGUE, look_entered) } {
        Ok(()) => tracing::info!(
            at = format_args!("{:#x}", PREFERRED + LOOK_PULL),
            radians_per_count = *CAMERA_SENS,
            "mouse camera: direct 1:1 camera hook installed (VICTORY_MOUSE_CAMERA=direct)"
        ),
        Err(e) => {
            BASE.store(0, Ordering::Release);
            tracing::warn!(error = %e, "mouse camera: hook not placed; the mouse stays on the right stick");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_camera_is_opt_in_with_stick_default() {
        assert!(!parse_direct_camera(None));
        assert!(!parse_direct_camera(Some("")));
        assert!(!parse_direct_camera(Some("stick")));
        assert!(!parse_direct_camera(Some("emulated")));
        assert!(!parse_direct_camera(Some("0")));
        assert!(!parse_direct_camera(Some("off")));
        assert!(!parse_direct_camera(Some("false")));
        assert!(parse_direct_camera(Some("direct")));
        assert!(parse_direct_camera(Some("1")));
        assert!(parse_direct_camera(Some("native")));
        assert!(parse_direct_camera(Some(" DIRECT ")));
    }

    #[test]
    fn atomic_pair_accumulates_negative_deltas_without_carry_leak() {
        let pair = AtomicPair::new();
        pair.add(-1, 1);
        pair.add(-1, 2);
        pair.add(5, -10);
        assert_eq!(pair.take(), (3, -7));
        assert_eq!(pair.take(), (0, 0));

        // Crossing 0 from negative to positive in the low 32-bit lane must never
        // carry +1 into the high 32-bit lane.
        pair.add(-100, 0);
        pair.add(100, 0);
        assert_eq!(pair.take(), (0, 0));

        pair.add(i32::MAX, -1);
        pair.add(1, 1);
        assert_eq!(pair.take(), (i32::MIN, 0));
    }

    #[test]
    fn tick_lock_requires_all_blocks_in_a_tick_locked_and_unlocks_immediately() {
        let mut tl = TickLock::NEW;
        // Tick 1: secondary block locked, primary live -> stays unlocked.
        assert!(!tl.record(10_000, 100, true));
        assert!(!tl.record(10_500, 100, false));
        // Tick 2: first block locked -> previous tick was NOT all locked -> still unlocked.
        assert!(!tl.record(26_000, 116, true));
        // Tick 3: first block locked -> tick 2 WAS all locked -> now locked!
        assert!(tl.record(42_000, 132, true));
        // Same tick 3: live block arrives -> immediately unlocks!
        assert!(!tl.record(42_500, 132, false));
    }

    #[test]
    fn same_tick_shares_latch_across_slow_frames_with_matching_engine_ms() {
        assert!(share_latched(0x1000, 0x2000, 10_000, 11_000, 500, 500));
        // Slow 20 ms frame between two blending cameras in the same engine tick still shares.
        assert!(share_latched(0x1000, 0x2000, 10_000, 30_000, 500, 500));
        // Different engine tick past 1.5 ms does not share.
        assert!(!share_latched(0x1000, 0x2000, 10_000, 30_000, 500, 516));
        // Same block never reuses its own latch.
        assert!(!share_latched(0x1000, 0x1000, 10_000, 10_200, 500, 500));
    }

    #[test]
    fn mouse_owner_classifies_raw_device_registrations() {
        use windows_sys::Win32::UI::Input::RAWINPUTDEVICE;
        let ours = 0x1234usize as *mut std::ffi::c_void;
        let other = 0x5678usize as *mut std::ffi::c_void;
        let kb = RAWINPUTDEVICE {
            usUsagePage: 0x01,
            usUsage: 0x06,
            dwFlags: 0,
            hwndTarget: other,
        };
        assert_eq!(mouse_owner(&[kb], ours), MouseOwner::Unregistered);
        let mine = RAWINPUTDEVICE {
            usUsagePage: 0x01,
            usUsage: 0x02,
            dwFlags: 0,
            hwndTarget: ours,
        };
        assert_eq!(mouse_owner(&[kb, mine], ours), MouseOwner::Ours);
        let stolen = RAWINPUTDEVICE {
            usUsagePage: 0x01,
            usUsage: 0x02,
            dwFlags: 0,
            hwndTarget: other,
        };
        assert_eq!(
            mouse_owner(&[stolen], ours),
            MouseOwner::Other(other as usize)
        );
    }

    #[test]
    fn look_motion_survives_long_frame_hitch_with_fresh_input_but_drops_stale_and_minigame_gaps() {
        let motion = LookMotion::new();
        // First look (`last_look == 0`) discards initial pre-camera motion.
        motion.add(10, -5, 1_000);
        assert_eq!(motion.take(0, 2_000), None);

        // Normal frame (< 100 ms): keeps motion.
        motion.add(12, -4, 15_000);
        assert_eq!(motion.take(10_000, 26_000), Some((12, -4)));

        // #824: 150 ms render hitch (> LIVE_US, < MINIGAME_LOCK_US) with recent
        // mouse motion (20 ms old) preserves accumulated movement.
        motion.add(30, -10, 230_000);
        assert_eq!(motion.take(100_000, 250_000), Some((30, -10)));

        // 150 ms gap with stale motion (> LIVE_US old) is discarded.
        motion.add(30, -10, 120_000);
        assert_eq!(motion.take(100_000, 250_000), None);

        // >= MINIGAME_LOCK_US (250 ms) gap always discards even with fresh motion.
        motion.add(30, -10, 349_000);
        assert_eq!(motion.take(100_000, 350_000), None);
    }
}
