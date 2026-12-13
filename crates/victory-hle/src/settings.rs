//! Lean `SettingsManager` driver for build 1.0.2.1 (`0x6F8`-byte settings block).
//!
//! Ported from VODKA / LarpCity (`larp-hle/src/settings.rs`, `apps/larp/src/hooks.rs`,
//! `larp-game/src/hooks.rs`, `larp-game/src/settings.rs`, GPL-3.0-or-later).
//!
//! Hooks two functions on the title's settings manager:
//! - `frame_settings_mgr_apply` (`+0x1D7_0C40`): intercepts the `0x6F8` settings
//!   block before the title makes it current (boot apply and every subsequent
//!   commit), capturing the title's defaults and applying active overrides.
//! - `frame_settings_mgr_needs_update` (`+0x4F_6C90`): queried every frame before
//!   the settings update job runs. When a live change is queued, copies the
//!   current block (`manager + 0x848`), writes updated fields, updates the host
//!   frame clock (`victory_gpu::frame::apply_live_fps`) for `frame_rate`, and
//!   invokes the manager's `set(manager, &copy)` at vtable slot `+0x40`.
//!
//! Resolution fields (`+0x654` / `+0x658`) are intentionally never modified here
//! so `VICTORY_OUTPUT` / `victory_loader::resolution` remain authoritative.
//!
//! Environment variables:
//! - `VICTORY_DRAW_SCALE`: `0.20..=1.50` or `20%..=150%` (scales `lod_scale`,
//!   `grass_lod`, and inverse `small_cull_threshold` live).
//! - `VICTORY_MOTION_BLUR`: `0|1|off|on|false|true` (title-level motion blur at
//!   `+0x56C`, 0% shader cache impact).
//! - `VICTORY_MOTION_BLUR_SCALE`: `0.25..=2.0` (`+0x574`).
//! - `VICTORY_MOTION_BLUR_LIMIT`: `4.0..=32.0` (`+0x570`).
//! - `VICTORY_FRAME_RATE`: `1..=1000` (e.g. `20`, `30`, `40`, `60` at `+0x660`).

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

/// Size of the title's settings block (`frame_settings_mgr_apply` / `set`).
pub const BLOCK_SIZE: usize = 0x6F8;

/// Byte offsets within the `0x6F8` settings block (matching `victory-game/src/settings.rs`).
pub const OFFSET_VIBRATION_STRENGTH: usize = 0x230;
pub const OFFSET_GRASS_LOD: usize = 0x518;
pub const OFFSET_LOD_SCALE: usize = 0x524;
pub const OFFSET_SMALL_CULL_THRESHOLD: usize = 0x55C;
pub const OFFSET_MOTION_BLUR: usize = 0x56C;
pub const OFFSET_MOTION_BLUR_LIMIT: usize = 0x570;
pub const OFFSET_MOTION_BLUR_SCALE: usize = 0x574;
pub const OFFSET_FRAME_RATE: usize = 0x660;

/// Offsets inside the title's `SettingsManager` object (build 1.0.2.1).
const CURRENT_AT: usize = 0x848;
const PENDING_FLAG_AT: usize = 0x2488;
const RESTART_FLAG_AT: usize = 0x248B;
const SET_SLOT: usize = 0x40;

const BUILD_1_0_2_1_FULL: &str =
    "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";
const BUILD_1_0_2_1_PREFIX: &str = "b99f876b74d4a77f";

const MIN_DRAW_SCALE: f32 = 0.20;
const MAX_DRAW_SCALE: f32 = 1.50;
const MIN_MOTION_BLUR_SCALE: f32 = 0.25;
const MAX_MOTION_BLUR_SCALE: f32 = 2.0;
const MIN_MOTION_BLUR_LIMIT: f32 = 4.0;
const MAX_MOTION_BLUR_LIMIT: f32 = 32.0;
const MAX_FRAME_RATE: u32 = 1000;

/// Fast-path atomic flag checked on every `frame_settings_mgr_needs_update` call.
static QUEUED: AtomicBool = AtomicBool::new(false);
static INSTALLED: AtomicBool = AtomicBool::new(false);
static LIVE_HOOKED: AtomicBool = AtomicBool::new(false);

#[derive(Default)]
struct TitleDefaults {
    captured: bool,
    lod_scale: f32,
    grass_lod: f32,
    small_cull_threshold: f32,
    motion_blur: bool,
    motion_blur_limit: f32,
    motion_blur_scale: f32,
    frame_rate: u32,
}

#[derive(Default)]
struct SettingsState {
    env_loaded: bool,
    applied: bool,
    defaults: TitleDefaults,

    /// Current desired overrides (`None` = keep/restore title default).
    draw_scale: Option<f32>,
    motion_blur: Option<bool>,
    motion_blur_scale: Option<f32>,
    motion_blur_limit: Option<f32>,
    frame_rate: Option<u32>,

    /// Explicit flags prevent `load_env()` from clobbering programmatic setters.
    draw_scale_explicit: bool,
    motion_blur_explicit: bool,
    motion_blur_scale_explicit: bool,
    motion_blur_limit_explicit: bool,
    frame_rate_explicit: bool,

    /// Queued live deltas to commit in `asking()`.
    queued_draw_scale: Option<Option<f32>>,
    queued_motion_blur: Option<Option<bool>>,
    queued_motion_blur_scale: Option<Option<f32>>,
    queued_motion_blur_limit: Option<Option<f32>>,
    queued_frame_rate: Option<Option<u32>>,
}

static STATE: Mutex<SettingsState> = Mutex::new(SettingsState {
    env_loaded: false,
    applied: false,
    defaults: TitleDefaults {
        captured: false,
        lod_scale: 1.0,
        grass_lod: 1.0,
        small_cull_threshold: 0.0,
        motion_blur: true,
        motion_blur_limit: 16.0,
        motion_blur_scale: 1.0,
        frame_rate: 30,
    },
    draw_scale: None,
    motion_blur: None,
    motion_blur_scale: None,
    motion_blur_limit: None,
    frame_rate: None,
    draw_scale_explicit: false,
    motion_blur_explicit: false,
    motion_blur_scale_explicit: false,
    motion_blur_limit_explicit: false,
    frame_rate_explicit: false,
    queued_draw_scale: None,
    queued_motion_blur: None,
    queued_motion_blur_scale: None,
    queued_motion_blur_limit: None,
    queued_frame_rate: None,
});

fn lock_state() -> std::sync::MutexGuard<'static, SettingsState> {
    let mut s = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if !s.env_loaded {
        s.env_loaded = true;
        s.load_env();
    }
    s
}

fn matches_build_1_0_2_1(blake3_hex: &str) -> bool {
    let hex = blake3_hex.trim();
    if hex.len() >= BUILD_1_0_2_1_FULL.len() {
        hex.eq_ignore_ascii_case(BUILD_1_0_2_1_FULL)
    } else if hex.len() >= BUILD_1_0_2_1_PREFIX.len() {
        hex[..BUILD_1_0_2_1_PREFIX.len()].eq_ignore_ascii_case(BUILD_1_0_2_1_PREFIX)
    } else {
        false
    }
}

/// Parses `VICTORY_DRAW_SCALE` (`"20%"`..`"150%"`, `"0.20"`..`"1.50"`, `"default"`/`"auto"`).
pub(crate) fn parse_draw_scale(raw: &str) -> Option<Option<f32>> {
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }
    if t.eq_ignore_ascii_case("default") || t.eq_ignore_ascii_case("auto") {
        return Some(None);
    }
    if let Some(pct) = t.strip_suffix('%') {
        let v: f32 = pct.trim().parse().ok()?;
        if !v.is_finite() || v <= 0.0 {
            return None;
        }
        return Some(Some((v / 100.0).clamp(MIN_DRAW_SCALE, MAX_DRAW_SCALE)));
    }
    let v: f32 = t.parse().ok()?;
    if !v.is_finite() || v <= 0.0 {
        return None;
    }
    Some(Some(v.clamp(MIN_DRAW_SCALE, MAX_DRAW_SCALE)))
}

/// Parses a boolean setting (`"0"`/`"off"`/`"false"`, `"1"`/`"on"`/`"true"`, `"default"`/`"auto"`).
pub(crate) fn parse_bool_setting(raw: &str) -> Option<Option<bool>> {
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }
    if t.eq_ignore_ascii_case("default") || t.eq_ignore_ascii_case("auto") {
        return Some(None);
    }
    match t.to_ascii_lowercase().as_str() {
        "0" | "off" | "false" | "no" => Some(Some(false)),
        "1" | "on" | "true" | "yes" => Some(Some(true)),
        _ => None,
    }
}

/// Parses `VICTORY_FRAME_RATE` (`1..=1000`, `"default"`/`"auto"` -> `None`).
pub(crate) fn parse_frame_rate(raw: &str) -> Option<Option<u32>> {
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }
    if t.eq_ignore_ascii_case("default") || t.eq_ignore_ascii_case("auto") || t == "0" {
        return Some(None);
    }
    let fps: u32 = t.parse().ok()?;
    if !(1..=MAX_FRAME_RATE).contains(&fps) {
        return None;
    }
    Some(Some(fps))
}

fn parse_clamped_f32(raw: &str, min: f32, max: f32) -> Option<Option<f32>> {
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }
    if t.eq_ignore_ascii_case("default") || t.eq_ignore_ascii_case("auto") {
        return Some(None);
    }
    let v: f32 = t.parse().ok()?;
    if !v.is_finite() || v <= 0.0 {
        return None;
    }
    Some(Some(v.clamp(min, max)))
}

/// Computes `(lod_scale, grass_lod, small_cull_threshold)` from captured title
/// defaults and `scale` (`0.20..=1.50`), matching `victory-game/src/settings.rs`.
pub fn compute_draw_scale(
    base_lod: f32,
    base_grass: f32,
    base_cull: f32,
    scale: f32,
) -> (f32, f32, f32) {
    let lod = if base_lod > 0.0 {
        (base_lod * scale).clamp(0.15, 4.0)
    } else {
        base_lod
    };
    let grass = if base_grass > 0.0 {
        (base_grass * scale).clamp(0.10, 4.0)
    } else {
        base_grass
    };
    let cull = if scale < 1.0 {
        if base_cull > 0.0 {
            (base_cull / scale).min(4.0)
        } else {
            ((1.0 - scale) * 2.5).clamp(0.0, 4.0)
        }
    } else {
        base_cull
    };
    (lod, grass, cull)
}

unsafe fn read_bool(block: *const u8, at: usize) -> bool {
    // SAFETY: caller guarantees `block` covers `BLOCK_SIZE` bytes and `at < BLOCK_SIZE`.
    unsafe { *block.add(at) != 0 }
}

unsafe fn write_bool(block: *mut u8, at: usize, value: bool) {
    // SAFETY: caller guarantees `block` is writable for `BLOCK_SIZE` bytes.
    unsafe { *block.add(at) = u8::from(value) };
}

unsafe fn read_u32(block: *const u8, at: usize) -> u32 {
    // SAFETY: caller guarantees `block` covers `BLOCK_SIZE` bytes and `at + 4 <= BLOCK_SIZE`.
    unsafe { block.add(at).cast::<u32>().read_unaligned() }
}

unsafe fn write_u32(block: *mut u8, at: usize, value: u32) {
    // SAFETY: caller guarantees `block` is writable for `BLOCK_SIZE` bytes.
    unsafe { block.add(at).cast::<u32>().write_unaligned(value) };
}

unsafe fn read_f32(block: *const u8, at: usize) -> f32 {
    // SAFETY: caller guarantees `block` covers `BLOCK_SIZE` bytes and `at + 4 <= BLOCK_SIZE`.
    unsafe { block.add(at).cast::<f32>().read_unaligned() }
}

unsafe fn write_f32(block: *mut u8, at: usize, value: f32) {
    // SAFETY: caller guarantees `block` is writable for `BLOCK_SIZE` bytes.
    unsafe { block.add(at).cast::<f32>().write_unaligned(value) };
}

impl SettingsState {
    fn load_env(&mut self) {
        if !self.draw_scale_explicit
            && let Ok(raw) = std::env::var("VICTORY_DRAW_SCALE")
        {
            match parse_draw_scale(&raw) {
                Some(v) => self.draw_scale = v,
                None => tracing::warn!(value = raw, "settings: ignoring invalid VICTORY_DRAW_SCALE"),
            }
        }
        if !self.motion_blur_explicit
            && let Ok(raw) = std::env::var("VICTORY_MOTION_BLUR")
        {
            match parse_bool_setting(&raw) {
                Some(v) => self.motion_blur = v,
                None => tracing::warn!(value = raw, "settings: ignoring invalid VICTORY_MOTION_BLUR"),
            }
        }
        if !self.motion_blur_scale_explicit
            && let Ok(raw) = std::env::var("VICTORY_MOTION_BLUR_SCALE")
        {
            match parse_clamped_f32(&raw, MIN_MOTION_BLUR_SCALE, MAX_MOTION_BLUR_SCALE) {
                Some(v) => self.motion_blur_scale = v,
                None => tracing::warn!(
                    value = raw,
                    "settings: ignoring invalid VICTORY_MOTION_BLUR_SCALE"
                ),
            }
        }
        if !self.motion_blur_limit_explicit
            && let Ok(raw) = std::env::var("VICTORY_MOTION_BLUR_LIMIT")
        {
            match parse_clamped_f32(&raw, MIN_MOTION_BLUR_LIMIT, MAX_MOTION_BLUR_LIMIT) {
                Some(v) => self.motion_blur_limit = v,
                None => tracing::warn!(
                    value = raw,
                    "settings: ignoring invalid VICTORY_MOTION_BLUR_LIMIT"
                ),
            }
        }
        if !self.frame_rate_explicit
            && let Ok(raw) = std::env::var("VICTORY_FRAME_RATE")
        {
            match parse_frame_rate(&raw) {
                Some(v) => self.frame_rate = v,
                None => tracing::warn!(value = raw, "settings: ignoring invalid VICTORY_FRAME_RATE"),
            }
        }
    }

    fn has_queued(&self) -> bool {
        self.queued_draw_scale.is_some()
            || self.queued_motion_blur.is_some()
            || self.queued_motion_blur_scale.is_some()
            || self.queued_motion_blur_limit.is_some()
            || self.queued_frame_rate.is_some()
    }

    /// Writes overrides into `block` during `frame_settings_mgr_apply`, capturing
    /// the title's baseline defaults first.
    ///
    /// # Safety
    /// `block` must point to a writable `BLOCK_SIZE`-byte settings block.
    unsafe fn apply_block(&mut self, block: *mut u8) -> Option<u32> {
        let first = !self.applied;
        self.applied = true;

        // SAFETY: `block` is a valid `BLOCK_SIZE`-byte block per caller contract.
        unsafe {
            let was_lod = read_f32(block, OFFSET_LOD_SCALE);
            let was_grass = read_f32(block, OFFSET_GRASS_LOD);
            let was_cull = read_f32(block, OFFSET_SMALL_CULL_THRESHOLD);
            let was_mb = read_bool(block, OFFSET_MOTION_BLUR);
            let was_mb_limit = read_f32(block, OFFSET_MOTION_BLUR_LIMIT);
            let was_mb_scale = read_f32(block, OFFSET_MOTION_BLUR_SCALE);
            let was_fps = read_u32(block, OFFSET_FRAME_RATE);

            if !self.defaults.captured || first {
                self.defaults.captured = true;
                self.defaults.lod_scale = was_lod;
                self.defaults.grass_lod = was_grass;
                self.defaults.small_cull_threshold = was_cull;
                self.defaults.motion_blur = was_mb;
                self.defaults.motion_blur_limit = was_mb_limit;
                self.defaults.motion_blur_scale = was_mb_scale;
                self.defaults.frame_rate = was_fps;
            } else {
                // Refresh title defaults for un-overridden fields when the title itself updates them.
                if self.draw_scale.is_none() {
                    self.defaults.lod_scale = was_lod;
                    self.defaults.grass_lod = was_grass;
                    self.defaults.small_cull_threshold = was_cull;
                }
                if self.motion_blur.is_none() {
                    self.defaults.motion_blur = was_mb;
                }
                if self.motion_blur_limit.is_none() {
                    self.defaults.motion_blur_limit = was_mb_limit;
                }
                if self.motion_blur_scale.is_none() {
                    self.defaults.motion_blur_scale = was_mb_scale;
                }
                if self.frame_rate.is_none() {
                    self.defaults.frame_rate = was_fps;
                }
            }

            let mut applied_log = Vec::new();
            if let Some(scale) = self.draw_scale {
                let (lod, grass, cull) = compute_draw_scale(
                    self.defaults.lod_scale,
                    self.defaults.grass_lod,
                    self.defaults.small_cull_threshold,
                    scale,
                );
                write_f32(block, OFFSET_LOD_SCALE, lod);
                write_f32(block, OFFSET_GRASS_LOD, grass);
                write_f32(block, OFFSET_SMALL_CULL_THRESHOLD, cull);
                if first {
                    applied_log.push(format!("draw_scale={}%", (scale * 100.0).round() as u32));
                }
            }
            if let Some(mb) = self.motion_blur {
                write_bool(block, OFFSET_MOTION_BLUR, mb);
                if first {
                    applied_log.push(format!("motion_blur={mb}"));
                }
            }
            if let Some(scale) = self.motion_blur_scale {
                write_f32(block, OFFSET_MOTION_BLUR_SCALE, scale);
                if first {
                    applied_log.push(format!("motion_blur_scale={scale}"));
                }
            }
            if let Some(limit) = self.motion_blur_limit {
                write_f32(block, OFFSET_MOTION_BLUR_LIMIT, limit);
                if first {
                    applied_log.push(format!("motion_blur_limit={limit}"));
                }
            }
            let mut fps_to_apply = None;
            if let Some(fps) = self.frame_rate {
                write_u32(block, OFFSET_FRAME_RATE, fps);
                fps_to_apply = Some(fps);
                if first {
                    applied_log.push(format!("frame_rate={fps} (was {was_fps})"));
                }
            }
            if first {
                tracing::info!(
                    overrides = if applied_log.is_empty() {
                        "none".to_owned()
                    } else {
                        applied_log.join(", ")
                    },
                    "settings: first frame_settings_mgr_apply intercepted"
                );
            }
            fps_to_apply
        }
    }

    /// Consumes queued live updates into `block` (copied from `manager + CURRENT_AT`).
    /// Returns `(changed_labels, live_fps_change)`.
    ///
    /// # Safety
    /// `block` must point to a writable `BLOCK_SIZE`-byte settings block copy.
    unsafe fn drain_queued_into(
        &mut self,
        block: *mut u8,
    ) -> (Vec<String>, Option<Option<u32>>) {
        let mut given = Vec::new();
        let mut live_fps: Option<Option<u32>> = None;

        // SAFETY: `block` is a writable `BLOCK_SIZE`-byte buffer.
        unsafe {
            if let Some(scale) = self.queued_draw_scale.take() {
                self.draw_scale = scale;
                let (lod, grass, cull) = match scale {
                    Some(s) => compute_draw_scale(
                        self.defaults.lod_scale,
                        self.defaults.grass_lod,
                        self.defaults.small_cull_threshold,
                        s,
                    ),
                    None => (
                        self.defaults.lod_scale,
                        self.defaults.grass_lod,
                        self.defaults.small_cull_threshold,
                    ),
                };
                write_f32(block, OFFSET_LOD_SCALE, lod);
                write_f32(block, OFFSET_GRASS_LOD, grass);
                write_f32(block, OFFSET_SMALL_CULL_THRESHOLD, cull);
                given.push(match scale {
                    Some(s) => format!("draw_scale={}%", (s * 100.0).round() as u32),
                    None => "draw_scale=default".to_owned(),
                });
            }
            if let Some(mb) = self.queued_motion_blur.take() {
                self.motion_blur = mb;
                let val = mb.unwrap_or(self.defaults.motion_blur);
                write_bool(block, OFFSET_MOTION_BLUR, val);
                given.push(format!("motion_blur={val}"));
            }
            if let Some(scale) = self.queued_motion_blur_scale.take() {
                self.motion_blur_scale = scale;
                let val = scale.unwrap_or(self.defaults.motion_blur_scale);
                write_f32(block, OFFSET_MOTION_BLUR_SCALE, val);
                given.push(format!("motion_blur_scale={val}"));
            }
            if let Some(limit) = self.queued_motion_blur_limit.take() {
                self.motion_blur_limit = limit;
                let val = limit.unwrap_or(self.defaults.motion_blur_limit);
                write_f32(block, OFFSET_MOTION_BLUR_LIMIT, val);
                given.push(format!("motion_blur_limit={val}"));
            }
            if let Some(fps) = self.queued_frame_rate.take() {
                self.frame_rate = fps;
                match fps {
                    Some(f) => {
                        write_u32(block, OFFSET_FRAME_RATE, f);
                        live_fps = Some(Some(f));
                        given.push(format!("frame_rate={f}"));
                    }
                    None => {
                        let base = self.defaults.frame_rate;
                        if base > 0 {
                            write_u32(block, OFFSET_FRAME_RATE, base);
                        }
                        live_fps = Some(None);
                        given.push("frame_rate=default".to_owned());
                    }
                }
            }
        }
        (given, live_fps)
    }
}

/// Sets the live draw-distance scale (`0.20..=1.50`; `None` restores the title's default).
pub fn set_draw_scale(scale: Option<f32>) {
    let scale = scale.and_then(|v| {
        v.is_finite()
            .then(|| v.clamp(MIN_DRAW_SCALE, MAX_DRAW_SCALE))
    });
    let mut s = lock_state();
    s.draw_scale_explicit = true;
    s.draw_scale = scale;
    if s.applied {
        s.queued_draw_scale = Some(scale);
        QUEUED.store(true, Ordering::Release);
    }
}

/// Sets the title-level motion blur enable (`+0x56C`; `None` restores the title's default).
pub fn set_motion_blur(enabled: Option<bool>) {
    let mut s = lock_state();
    s.motion_blur_explicit = true;
    s.motion_blur = enabled;
    if s.applied {
        s.queued_motion_blur = Some(enabled);
        QUEUED.store(true, Ordering::Release);
    }
}

/// Sets the title-level motion blur scale (`0.25..=2.0` at `+0x574`; `None` restores default).
pub fn set_motion_blur_scale(scale: Option<f32>) {
    let scale = scale.and_then(|v| {
        v.is_finite()
            .then(|| v.clamp(MIN_MOTION_BLUR_SCALE, MAX_MOTION_BLUR_SCALE))
    });
    let mut s = lock_state();
    s.motion_blur_scale_explicit = true;
    s.motion_blur_scale = scale;
    if s.applied {
        s.queued_motion_blur_scale = Some(scale);
        QUEUED.store(true, Ordering::Release);
    }
}

/// Sets the title-level motion blur pixel limit (`4.0..=32.0` at `+0x570`; `None` restores default).
pub fn set_motion_blur_limit(limit: Option<f32>) {
    let limit = limit.and_then(|v| {
        v.is_finite()
            .then(|| v.clamp(MIN_MOTION_BLUR_LIMIT, MAX_MOTION_BLUR_LIMIT))
    });
    let mut s = lock_state();
    s.motion_blur_limit_explicit = true;
    s.motion_blur_limit = limit;
    if s.applied {
        s.queued_motion_blur_limit = Some(limit);
        QUEUED.store(true, Ordering::Release);
    }
}

/// Sets the live title frame-rate cap (`1..=1000` at `+0x660`; `None` restores default).
/// When committed through `SettingsManager`, calls `victory_gpu::frame::apply_live_fps`
/// right before `frame_settings_mgr_set` to avoid the 1-change lag (#219).
pub fn set_frame_rate(fps: Option<u32>) {
    let fps = fps.and_then(|f| (1..=MAX_FRAME_RATE).contains(&f).then_some(f));
    let mut s = lock_state();
    s.frame_rate_explicit = true;
    s.frame_rate = fps;
    if s.applied {
        s.queued_frame_rate = Some(fps);
        QUEUED.store(true, Ordering::Release);
    }
}

/// Whether `VICTORY_FRAME_RATE` (or an explicit [`set_frame_rate`]) requests
/// driving the title's frame-rate cap through `SettingsManager` instead of
/// static `victory_loader::frame_rate` code patches.
pub fn live_frame_rate_requested() -> bool {
    lock_state().frame_rate.is_some()
}

/// Whether the `SettingsManager` hooks are installed for this run.
pub fn installed() -> bool {
    INSTALLED.load(Ordering::Acquire)
}

/// Whether live mid-run updates (`frame_settings_mgr_needs_update`) are hooked.
pub fn live_hooked() -> bool {
    LIVE_HOOKED.load(Ordering::Acquire)
}

/// Entry handler for `frame_settings_mgr_apply(manager, block, flag)`.
///
/// # Safety
/// `block` must point to the title's writable `0x6F8`-byte settings block.
pub unsafe fn applying(block: *mut u8) {
    if block.is_null() {
        return;
    }
    // Vibration & Haptics Strength (`0..=10` at `+0x230` in build 1.0.2.1):
    // observe it even when no launcher setting overrides are active so zero
    // cleanly mutes rumble, adaptive triggers, and PadHaptics WASAPI audio.
    #[cfg(windows)]
    let strength = unsafe { crate::memcheck::read::<u32>(block as usize + OFFSET_VIBRATION_STRENGTH) };
    #[cfg(not(windows))]
    let strength = Some(unsafe { read_u32(block, OFFSET_VIBRATION_STRENGTH) });
    if let Some(strength) = strength {
        crate::modules::gameinput::set_feedback_strength(strength);
    }
    let fps = {
        let mut s = lock_state();
        // SAFETY: caller guarantees `block` is writable for `BLOCK_SIZE` bytes.
        unsafe { s.apply_block(block) }
    };
    if let Some(fps) = fps {
        victory_gpu::frame::apply_live_fps(Some(fps));
    }
}

/// Entry handler for `frame_settings_mgr_needs_update(manager)`.
///
/// # Safety
/// `manager` must be the title's `SettingsManager` instance on the title's
/// settings update thread.
pub unsafe fn asking(manager: usize) {
    if manager == 0 || !QUEUED.load(Ordering::Acquire) {
        return;
    }
    // SAFETY: offsets verified for build 1.0.2.1 (`pending_flag_at`, `restart_flag_at`).
    let busy = unsafe {
        ((manager + PENDING_FLAG_AT) as *const u8).read() != 0
            || ((manager + RESTART_FLAG_AT) as *const u8).read() != 0
    };
    if busy {
        return;
    }
    let mut copy = vec![0u128; BLOCK_SIZE.div_ceil(16)];
    let block = copy.as_mut_ptr().cast::<u8>();
    // SAFETY: manager's current block is `BLOCK_SIZE` bytes at `+CURRENT_AT`.
    unsafe {
        std::ptr::copy_nonoverlapping((manager + CURRENT_AT) as *const u8, block, BLOCK_SIZE);
    }
    let (given, live_fps) = {
        let mut s = lock_state();
        // SAFETY: `block` points to our `BLOCK_SIZE`-byte local copy.
        let out = unsafe { s.drain_queued_into(block) };
        QUEUED.store(s.has_queued(), Ordering::Release);
        out
    };
    if given.is_empty() {
        return;
    }
    if let Some(fps) = live_fps {
        victory_gpu::frame::apply_live_fps(fps);
    }
    // SAFETY: manager's vtable slot `+SET_SLOT` is `frame_settings_mgr_set(manager, block) -> u8`.
    let changed = unsafe {
        let vtable = *(manager as *const usize);
        let set: extern "system" fn(usize, usize) -> u8 =
            std::mem::transmute(*((vtable + SET_SLOT) as *const usize));
        set(manager, block as usize)
    };
    tracing::info!(
        changed = (changed & 1) != 0,
        settings = given.join(", "),
        "settings: committed live update to SettingsManager"
    );
    drop(copy);
}

#[cfg(windows)]
mod hooks {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{INSTALLED, LIVE_HOOKED, applying, asking, lock_state, matches_build_1_0_2_1};

    /// `frame_settings_mgr_apply` (build 1.0.2.1):
    /// `push r15..r12, rsi, rdi, rbp, rbx`.
    const APPLY_RVA: usize = 0x01D7_0C40;
    const APPLY_ENTRY: [u8; 12] = [
        0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53,
    ];

    /// `frame_settings_mgr_needs_update` (build 1.0.2.1):
    /// `mov edx, [rcx+840h]; mov al, 1`.
    const NEEDS_UPDATE_RVA: usize = 0x004F_6C90;
    const NEEDS_UPDATE_ENTRY: [u8; 8] = [0x8B, 0x91, 0x40, 0x08, 0x00, 0x00, 0xB0, 0x01];

    static ORIG_APPLY: AtomicUsize = AtomicUsize::new(0);
    static ORIG_NEEDS_UPDATE: AtomicUsize = AtomicUsize::new(0);

    extern "system" fn settings_applied(manager: usize, settings: usize, flag: u32) -> u64 {
        // SAFETY: title's `0x6F8`-byte settings block before apply.
        unsafe { applying(settings as *mut u8) };
        // SAFETY: original prologue trampoline placed by `victory_loader::detour`.
        let original: extern "system" fn(usize, usize, u32) -> u64 =
            unsafe { std::mem::transmute(ORIG_APPLY.load(Ordering::Acquire)) };
        original(manager, settings, flag)
    }

    extern "system" fn settings_asked(manager: usize) -> u64 {
        // SAFETY: title's settings manager at update condition check.
        unsafe { asking(manager) };
        // SAFETY: original prologue trampoline placed by `victory_loader::detour`.
        let original: extern "system" fn(usize) -> u64 =
            unsafe { std::mem::transmute(ORIG_NEEDS_UPDATE.load(Ordering::Acquire)) };
        original(manager)
    }

    /// Installs the `SettingsManager` detours (`frame_settings_mgr_apply` and
    /// `frame_settings_mgr_needs_update`) on build 1.0.2.1.
    ///
    /// Returns `true` if `frame_settings_mgr_apply` was installed.
    ///
    /// # Safety
    /// `base` must be the mapped title image and no title thread may be running yet.
    pub unsafe fn install(blake3_hex: &str, base: usize) -> bool {
        // Ensure env overrides are read before title threads start.
        drop(lock_state());
        if !matches_build_1_0_2_1(blake3_hex) {
            tracing::warn!(
                "settings: no SettingsManager hooks for this build; draw_scale/motion_blur/live frame_rate unavailable"
            );
            return false;
        }
        // SAFETY: validated build 1.0.2.1 image mapped at `base`, before execution starts.
        match unsafe {
            victory_loader::detour(
                base + APPLY_RVA,
                &APPLY_ENTRY,
                &[],
                settings_applied as *const () as usize,
                &ORIG_APPLY,
            )
        } {
            Ok(()) => tracing::info!(
                "settings: hooked frame_settings_mgr_apply at title+{APPLY_RVA:#x}"
            ),
            Err(e) => {
                tracing::warn!(
                    "settings: frame_settings_mgr_apply at title+{APPLY_RVA:#x} not placed: {e}"
                );
                return false;
            }
        }
        INSTALLED.store(true, Ordering::Release);

        // SAFETY: validated build 1.0.2.1 image mapped at `base`, before execution starts.
        match unsafe {
            victory_loader::detour(
                base + NEEDS_UPDATE_RVA,
                &NEEDS_UPDATE_ENTRY,
                &[],
                settings_asked as *const () as usize,
                &ORIG_NEEDS_UPDATE,
            )
        } {
            Ok(()) => {
                LIVE_HOOKED.store(true, Ordering::Release);
                tracing::info!(
                    "settings: hooked frame_settings_mgr_needs_update at title+{NEEDS_UPDATE_RVA:#x} (live updates enabled)"
                );
            }
            Err(e) => {
                tracing::warn!(
                    "settings: frame_settings_mgr_needs_update at title+{NEEDS_UPDATE_RVA:#x} not placed: {e}; live updates disabled"
                );
            }
        }
        true
    }
}

#[cfg(windows)]
pub use hooks::install;

#[cfg(not(windows))]
pub unsafe fn install(_blake3_hex: &str, _base: usize) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsers_handle_percentages_bools_and_frame_rates() {
        assert_eq!(parse_draw_scale("50%"), Some(Some(0.50)));
        assert_eq!(parse_draw_scale("10%"), Some(Some(0.20)));
        assert_eq!(parse_draw_scale("200%"), Some(Some(1.50)));
        assert_eq!(parse_draw_scale("1.25"), Some(Some(1.25)));
        assert_eq!(parse_draw_scale("default"), Some(None));
        assert_eq!(parse_draw_scale("-1"), None);
        assert_eq!(parse_draw_scale("abc"), None);

        assert_eq!(parse_bool_setting("0"), Some(Some(false)));
        assert_eq!(parse_bool_setting("off"), Some(Some(false)));
        assert_eq!(parse_bool_setting("1"), Some(Some(true)));
        assert_eq!(parse_bool_setting("on"), Some(Some(true)));
        assert_eq!(parse_bool_setting("default"), Some(None));
        assert_eq!(parse_bool_setting("maybe"), None);

        assert_eq!(parse_frame_rate("20"), Some(Some(20)));
        assert_eq!(parse_frame_rate("60"), Some(Some(60)));
        assert_eq!(parse_frame_rate("0"), Some(None));
        assert_eq!(parse_frame_rate("auto"), Some(None));
        assert_eq!(parse_frame_rate("1001"), None);
    }

    #[test]
    fn draw_scale_and_apply_block_preserve_resolution_fields() {
        let mut s = SettingsState {
            env_loaded: true,
            draw_scale: Some(0.5),
            motion_blur: Some(false),
            motion_blur_scale: Some(0.75),
            frame_rate: Some(40),
            ..Default::default()
        };
        let mut block = [0u8; BLOCK_SIZE];
        // SAFETY: `block` has length `BLOCK_SIZE`.
        unsafe {
            write_f32(block.as_mut_ptr(), OFFSET_LOD_SCALE, 1.0);
            write_f32(block.as_mut_ptr(), OFFSET_GRASS_LOD, 1.0);
            write_f32(block.as_mut_ptr(), OFFSET_SMALL_CULL_THRESHOLD, 0.0);
            write_bool(block.as_mut_ptr(), OFFSET_MOTION_BLUR, true);
            write_f32(block.as_mut_ptr(), OFFSET_MOTION_BLUR_SCALE, 1.0);
            write_u32(block.as_mut_ptr(), OFFSET_FRAME_RATE, 30);
            // Resolution fields at +0x654 / +0x658 must remain untouched.
            write_u32(block.as_mut_ptr(), 0x654, 3440);
            write_u32(block.as_mut_ptr(), 0x658, 1440);

            let fps = s.apply_block(block.as_mut_ptr());
            assert_eq!(fps, Some(40));
            assert_eq!(read_f32(block.as_ptr(), OFFSET_LOD_SCALE), 0.5);
            assert_eq!(read_f32(block.as_ptr(), OFFSET_GRASS_LOD), 0.5);
            assert_eq!(read_f32(block.as_ptr(), OFFSET_SMALL_CULL_THRESHOLD), 1.25);
            assert!(!read_bool(block.as_ptr(), OFFSET_MOTION_BLUR));
            assert_eq!(read_f32(block.as_ptr(), OFFSET_MOTION_BLUR_SCALE), 0.75);
            assert_eq!(read_u32(block.as_ptr(), OFFSET_FRAME_RATE), 40);
            assert_eq!(read_u32(block.as_ptr(), 0x654), 3440);
            assert_eq!(read_u32(block.as_ptr(), 0x658), 1440);

            // Live drain restoring draw_scale to default restores captured title defaults.
            s.queued_draw_scale = Some(None);
            s.queued_frame_rate = Some(Some(60));
            let (given, live_fps) = s.drain_queued_into(block.as_mut_ptr());
            assert_eq!(live_fps, Some(Some(60)));
            assert_eq!(given.len(), 2);
            assert_eq!(read_f32(block.as_ptr(), OFFSET_LOD_SCALE), 1.0);
            assert_eq!(read_f32(block.as_ptr(), OFFSET_GRASS_LOD), 1.0);
            assert_eq!(read_f32(block.as_ptr(), OFFSET_SMALL_CULL_THRESHOLD), 0.0);
            assert_eq!(read_u32(block.as_ptr(), OFFSET_FRAME_RATE), 60);
        }
    }

    #[test]
    #[cfg(windows)]
    fn applying_forwards_vibration_strength_at_0x230_to_gameinput() {
        let mut block = [0u8; BLOCK_SIZE];
        // SAFETY: `block` covers `BLOCK_SIZE` (> 0x234) bytes on the stack.
        unsafe {
            write_u32(block.as_mut_ptr(), OFFSET_VIBRATION_STRENGTH, 0);
            applying(block.as_mut_ptr());
            // Restore default audible strength so subsequent tests are unaffected.
            write_u32(block.as_mut_ptr(), OFFSET_VIBRATION_STRENGTH, 10);
            applying(block.as_mut_ptr());
        }
    }
}
