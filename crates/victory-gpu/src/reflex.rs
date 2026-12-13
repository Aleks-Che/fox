//! Standalone NVIDIA Reflex low-latency mode (`VICTORY_REFLEX=off|on|boost`,
//! also controllable live via [`set`]) with automatic delegation to Streamline
//! Reflex (`slReflexSleep` + PCL markers) whenever DLSS Frame Generation is
//! active.
//!
//! When Streamline DLSS-G is not active, calls `NvAPI_D3D_SetSleepMode`,
//! `NvAPI_D3D_Sleep`, and `NvAPI_D3D_SetLatencyMarker` directly through
//! `nvapi64.dll` (via [`crate::nvapi::query_interface`]), enabling Reflex
//! Low Latency + Boost even when Frame Generation is off.
//!
//! Off by default when `VICTORY_REFLEX` is unset and DLSS-G is inactive (so
//! `nvapi64.dll` is not loaded unnecessarily). When Streamline DLSS-G is
//! active, promotes `Off` to `On` and drives `slReflexSleep` on tick start.
//!
//! Ported from VODKA (`crates/larp-gpu/src/reflex.rs`, GPL-3.0-or-later).

use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Instant;

use windows::core::Interface;

/// NVAPI function IDs (`nvapi_QueryInterface`).
const SET_SLEEP_MODE: u32 = 0xAC1C_A9E0;
const SLEEP: u32 = 0x852C_D1D2;
const SET_LATENCY_MARKER: u32 = 0xD998_4C05;

/// `NV_SET_SLEEP_MODE_PARAMS_V1`.
#[repr(C)]
struct SleepMode {
    version: u32,
    low_latency: u8,
    boost: u8,
    /// Shortest frame interval the driver's sleep allows (`0` = no limit).
    minimum_interval_us: u32,
    use_markers: u8,
    use_min_queue_time: u8,
    reserved: [u8; 30],
}

/// `NV_LATENCY_MARKER_PARAMS_V1`.
#[repr(C)]
struct Marker {
    version: u32,
    frame: u64,
    kind: u32,
    reserved0: u64,
    reserved: [u8; 56],
}

const _: () = assert!(size_of::<SleepMode>() == 44 && size_of::<Marker>() == 88);

/// NVAPI struct version word: byte size in the low 16 bits, version 1 in bits 31..16.
const fn version<T>() -> u32 {
    size_of::<T>() as u32 | (1 << 16)
}

/// `NV_LATENCY_MARKER_TYPE` (identical integer values to `sl::PCLMarker`).
#[derive(Clone, Copy)]
#[repr(u32)]
enum Kind {
    SimulationStart = 0,
    SimulationEnd = 1,
    SubmitStart = 2,
    SubmitEnd = 3,
    PresentStart = 4,
    PresentEnd = 5,
}

struct Api {
    /// Host `ID3D12Device` raw pointer (lives for the process lifetime).
    device: usize,
    set_sleep_mode: unsafe extern "C" fn(*mut c_void, *mut SleepMode) -> i32,
    sleep: unsafe extern "C" fn(*mut c_void) -> i32,
    marker: unsafe extern "C" fn(*mut c_void, *mut Marker) -> i32,
}

/// What the driver's low latency mode is asked to be.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Mode {
    Off = 0,
    On = 1,
    /// On, and the GPU is held at its highest clock.
    Boost = 2,
}

impl Mode {
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "0" | "off" | "false" | "no" => Some(Self::Off),
            "1" | "on" | "true" | "yes" => Some(Self::On),
            "2" | "boost" | "on+boost" => Some(Self::Boost),
            _ => None,
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::On,
            2 => Self::Boost,
            _ => Self::Off,
        }
    }
}

/// NVAPI calls (resolved lazily on first enable when Streamline is not active).
static API: OnceLock<Result<Api, String>> = OnceLock::new();
/// One-time env seed (`VICTORY_REFLEX=off|on|boost`).
static ENV_INIT: OnceLock<()> = OnceLock::new();
static WANTED_SET: AtomicBool = AtomicBool::new(false);
static WANTED: AtomicU8 = AtomicU8::new(Mode::Off as u8);
static GIVEN: AtomicU8 = AtomicU8::new(NONE);
static ACTIVE: AtomicBool = AtomicBool::new(false);
const NONE: u8 = u8::MAX;

fn init_env() {
    ENV_INIT.get_or_init(|| {
        if !WANTED_SET.load(Relaxed)
            && let Ok(v) = std::env::var("VICTORY_REFLEX")
            && let Some(m) = Mode::from_name(&v)
        {
            WANTED.store(m as u8, Relaxed);
        }
    });
}

/// Asks for `mode`, from any thread at any time.
pub fn set(mode: Mode) {
    WANTED_SET.store(true, Relaxed);
    WANTED.store(mode as u8, Relaxed);
}

/// Current configured Reflex mode (before Streamline DLSS-G promotion).
pub fn mode() -> Mode {
    init_env();
    Mode::from_u8(WANTED.load(Relaxed))
}

/// Human-readable Reflex status for settings/overlay UI.
pub fn status() -> String {
    init_env();
    let wanted = wanted_now();
    if GIVEN.load(Relaxed) != wanted {
        return if wanted == Mode::Off as u8 {
            String::new()
        } else {
            "Given to the driver at the title's next frame.".to_owned()
        };
    }
    match API.get() {
        Some(Err(why)) if wanted != Mode::Off as u8 && !crate::streamline::reflex_available() => {
            format!("Not available: {why}.")
        }
        _ if wanted != Mode::Off as u8 && !ACTIVE.load(Relaxed) => {
            "The driver refused the mode.".to_owned()
        }
        _ if ACTIVE.load(Relaxed) => {
            let label = match Mode::from_u8(wanted) {
                Mode::Boost => "On + Boost",
                Mode::On => "On",
                Mode::Off => "Off",
            };
            if crate::streamline::reflex_available() {
                format!("Active: {label} (Streamline).")
            } else {
                format!("Active: {label} (NVAPI).")
            }
        }
        _ => String::new(),
    }
}

#[derive(Clone, Copy)]
enum Backend {
    Nvapi(&'static Api),
    Streamline,
}

/// Effective Reflex mode: promotes `Off` to `On` while Streamline DLSS-G is
/// active (because DLSS-G requires Reflex).
fn wanted_now() -> u8 {
    init_env();
    let wanted = WANTED.load(Relaxed);
    if wanted == Mode::Off as u8 && crate::streamline::fg_ready() {
        Mode::On as u8
    } else {
        wanted
    }
}

fn api() -> Option<Backend> {
    let wanted = wanted_now();
    if GIVEN.load(Relaxed) != wanted {
        give(wanted);
    }
    if !ACTIVE.load(Relaxed) {
        return None;
    }
    if crate::streamline::reflex_available() {
        return Some(Backend::Streamline);
    }
    API.get()?.as_ref().ok().map(Backend::Nvapi)
}

/// Gives the mode asked for to the driver (serialized across threads).
#[cold]
fn give(wanted: u8) {
    static GIVING: Mutex<()> = Mutex::new(());
    let _one = GIVING.lock().unwrap_or_else(PoisonError::into_inner);
    if GIVEN.load(Relaxed) == wanted {
        return;
    }
    let on = wanted != Mode::Off as u8;
    if crate::streamline::reflex_available() {
        let given = crate::streamline::reflex_set_mode(u32::from(wanted));
        if given {
            tracing::info!(
                mode = ?Mode::from_u8(wanted),
                "Reflex: through Streamline; update thread sleeps via slReflexSleep"
            );
        } else {
            tracing::warn!("Reflex: Streamline refused the mode; no sleep and no markers");
        }
        ACTIVE.store(given, Relaxed);
        GIVEN.store(wanted, Relaxed);
        return;
    }
    // Off with NVAPI never loaded: avoid touching nvapi64.dll.
    let api = if on { Some(API.get_or_init(load)) } else { API.get() };
    let active = match api {
        None => false,
        Some(Err(why)) => {
            if on {
                tracing::info!("Reflex: not available: {why}");
            }
            false
        }
        Some(Ok(api)) => {
            let boost = wanted == Mode::Boost as u8;
            let mut sleep_mode = SleepMode {
                version: version::<SleepMode>(),
                low_latency: u8::from(on),
                boost: u8::from(boost),
                minimum_interval_us: 0,
                use_markers: 1,
                use_min_queue_time: 0,
                reserved: [0; 30],
            };
            // SAFETY: live host device and versioned NVAPI struct.
            let status =
                unsafe { (api.set_sleep_mode)(api.device as *mut c_void, &mut sleep_mode) };
            if status != 0 {
                tracing::warn!(
                    status,
                    "Reflex: NvAPI_D3D_SetSleepMode refused low latency mode"
                );
                false
            } else if on {
                tracing::info!(
                    boost,
                    "Reflex: standalone NVAPI low latency mode on (VICTORY_REFLEX)"
                );
                true
            } else {
                tracing::info!("Reflex: standalone NVAPI low latency mode off");
                false
            }
        }
    };
    ACTIVE.store(active, Relaxed);
    GIVEN.store(wanted, Relaxed);
}

fn load() -> Result<Api, String> {
    let host = crate::host::host().ok_or("no host device")?;
    let query = crate::nvapi::query_interface()?;
    let find = |id: u32, name: &str| {
        // SAFETY: initialized `nvapi_QueryInterface`.
        let f = unsafe { query(id) };
        if f.is_null() {
            Err(format!("NVAPI has no {name}"))
        } else {
            Ok(f)
        }
    };
    // SAFETY: function pointers resolved from documented NVAPI IDs matching `nvapi.h`.
    let (set_sleep_mode, sleep, marker) = unsafe {
        (
            std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut c_void, *mut SleepMode) -> i32>(
                find(SET_SLEEP_MODE, "NvAPI_D3D_SetSleepMode")?,
            ),
            std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut c_void) -> i32>(find(
                SLEEP,
                "NvAPI_D3D_Sleep",
            )?),
            std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut c_void, *mut Marker) -> i32>(
                find(SET_LATENCY_MARKER, "NvAPI_D3D_SetLatencyMarker")?,
            ),
        )
    };
    Ok(Api {
        device: host.device.as_raw() as usize,
        set_sleep_mode,
        sleep,
        marker,
    })
}

/// Monotonic frame counter (first frame is 1).
static LAST: AtomicU64 = AtomicU64::new(0);

fn number() -> u64 {
    LAST.fetch_add(1, Relaxed) + 1
}

static TICK: AtomicU64 = AtomicU64::new(0);
static FLIPPED: AtomicU64 = AtomicU64::new(0);
static BUILT: AtomicU64 = AtomicU64::new(0);

type Frame = (u64, bool);

#[derive(Default)]
struct Submitting {
    posted: VecDeque<Frame>,
    current: Option<Frame>,
}

const POSTED: usize = 4;

fn submitting() -> std::sync::MutexGuard<'static, Submitting> {
    static SUBMITTING: OnceLock<Mutex<Submitting>> = OnceLock::new();
    SUBMITTING
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

static SLEEPS: AtomicU64 = AtomicU64::new(0);
static SLEPT_US: AtomicU64 = AtomicU64::new(0);
static LONGEST_US: AtomicU64 = AtomicU64::new(0);
static OF_A_TICK: AtomicU64 = AtomicU64::new(0);
static OF_THEIR_OWN: AtomicU64 = AtomicU64::new(0);
static NOT_BEGUN: AtomicU64 = AtomicU64::new(0);
static NOT_RUN: AtomicU64 = AtomicU64::new(0);
static REFUSED: AtomicU64 = AtomicU64::new(0);

fn mark(api: Backend, frame: u64, kind: Kind) {
    let given = match api {
        Backend::Streamline => crate::streamline::reflex_marker(kind as u32, frame),
        Backend::Nvapi(api) => {
            let mut marker = Marker {
                version: version::<Marker>(),
                frame,
                kind: kind as u32,
                reserved0: 0,
                reserved: [0; 56],
            };
            // SAFETY: live host device and versioned NVAPI marker struct.
            unsafe { (api.marker)(api.device as *mut c_void, &mut marker) == 0 }
        }
    };
    if !given {
        REFUSED.fetch_add(1, Relaxed);
    }
}

fn parse_sleep_enabled(value: Option<&str>) -> bool {
    !value.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "off" | "false" | "no"
        )
    })
}

/// Whether [`tick_begin`] / [`submit_begin`] invoke the driver's pre-tick CPU
/// sleep (`VICTORY_REFLEX_SLEEP`, default `1`). Setting `VICTORY_REFLEX_SLEEP=0`
/// keeps Reflex initialized and all Streamline PCL frame markers active
/// (required by DLSS Frame Generation) while skipping the CPU sleep.
fn sleep_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = parse_sleep_enabled(std::env::var("VICTORY_REFLEX_SLEEP").ok().as_deref());
        if !on {
            tracing::info!(
                "Reflex: pre-tick CPU sleep disabled (VICTORY_REFLEX_SLEEP=0); Streamline Reflex & PCL markers remain active for frame generation"
            );
        }
        on
    })
}

/// The title's update thread is about to run a game tick: performs Reflex
/// sleep (`slReflexSleep` or `NvAPI_D3D_Sleep`, unless `VICTORY_REFLEX_SLEEP=0`)
/// and emits `SimulationStart`.
pub fn tick_begin() {
    let Some(api) = api() else { return };
    let frame = number();
    if sleep_enabled() {
        let before = Instant::now();
        let slept_ok = match api {
            Backend::Streamline => crate::streamline::reflex_sleep(frame),
            // SAFETY: live host device.
            Backend::Nvapi(api) => unsafe { (api.sleep)(api.device as *mut c_void) == 0 },
        };
        if !slept_ok {
            REFUSED.fetch_add(1, Relaxed);
        }
        let slept = before.elapsed().as_micros() as u64;
        crate::host::note_hitch_us(crate::host::HITCH_REFLEX, slept);
        SLEEPS.fetch_add(1, Relaxed);
        SLEPT_US.fetch_add(slept, Relaxed);
        LONGEST_US.fetch_max(slept, Relaxed);
    }
    TICK.store(frame, Relaxed);
    mark(api, frame, Kind::SimulationStart);
}

/// The game tick opened by [`tick_begin`] has returned: emits `SimulationEnd`.
pub fn tick_end() {
    let frame = TICK.swap(0, Relaxed);
    if frame != 0
        && let Some(api) = api()
    {
        mark(api, frame, Kind::SimulationEnd);
    }
}

/// The update thread flips the frame heaps: binds the current tick's frame ID
/// for the render thread.
pub fn frame_built() {
    let frame = TICK.load(Relaxed);
    if frame != 0
        && FLIPPED.swap(frame, Relaxed) != frame
        && BUILT.swap(frame, Relaxed) != 0
    {
        NOT_BEGUN.fetch_add(1, Relaxed);
    }
}

/// The render thread posts a frame's token item to the submit thread.
pub fn frame_posted(token: u64) {
    let built = BUILT.swap(0, Relaxed);
    if token != 0 {
        NOT_BEGUN.fetch_add(u64::from(built != 0), Relaxed);
        return;
    }
    if !ACTIVE.load(Relaxed) {
        return;
    }
    let frame = if built != 0 {
        (built, true)
    } else {
        (number(), false)
    };
    let mut submitting = submitting();
    submitting.posted.push_back(frame);
    while submitting.posted.len() > POSTED {
        submitting.posted.pop_front();
        NOT_RUN.fetch_add(1, Relaxed);
    }
}

/// The title's submit thread begins a frame at the origin event (`frame::wait`).
/// Skips duplicate PCL markers when Streamline DLSS-G owns the present markers.
pub(crate) fn submit_begin() {
    let Some(api) = api() else { return };
    if matches!(api, Backend::Streamline) {
        // When Streamline DLSS-G is active and title update hooks aren't calling
        // `tick_begin`, still invoke `slReflexSleep` once per submitted frame so
        // Reflex paces submissions before render work begins (unless `VICTORY_REFLEX_SLEEP=0`).
        if sleep_enabled() && TICK.load(Relaxed) == 0 && FLIPPED.load(Relaxed) == 0 {
            let frame = crate::frame::current().max(1);
            let before = Instant::now();
            if !crate::streamline::reflex_sleep(frame) {
                REFUSED.fetch_add(1, Relaxed);
            }
            let slept = before.elapsed().as_micros() as u64;
            crate::host::note_hitch_us(crate::host::HITCH_REFLEX, slept);
            SLEEPS.fetch_add(1, Relaxed);
            SLEPT_US.fetch_add(slept, Relaxed);
            LONGEST_US.fetch_max(slept, Relaxed);
        }
        return;
    }
    let frame = {
        let mut submitting = submitting();
        let frame = submitting
            .posted
            .pop_front()
            .unwrap_or_else(|| (number(), false));
        submitting.current = Some(frame);
        frame.0
    };
    // If update-thread tick hooks aren't wired, perform standalone NVAPI sleep here.
    if sleep_enabled() && TICK.load(Relaxed) == 0 && FLIPPED.load(Relaxed) == 0 {
        let before = Instant::now();
        if let Backend::Nvapi(nv) = api {
            // SAFETY: live host device.
            if unsafe { (nv.sleep)(nv.device as *mut c_void) } != 0 {
                REFUSED.fetch_add(1, Relaxed);
            }
        }
        let slept = before.elapsed().as_micros() as u64;
        crate::host::note_hitch_us(crate::host::HITCH_REFLEX, slept);
        SLEEPS.fetch_add(1, Relaxed);
        SLEPT_US.fetch_add(slept, Relaxed);
        LONGEST_US.fetch_max(slept, Relaxed);
    }
    mark(api, frame, Kind::SubmitStart);
}

/// Called right before `IDXGISwapChain::Present` for standalone NVAPI Reflex.
/// Returns the frame ID to pass to [`present_end`], or `0` when inactive or
/// delegated to Streamline DLSS-G's own present markers.
pub(crate) fn present_begin() -> u64 {
    let Some(api) = api() else { return 0 };
    if matches!(api, Backend::Streamline) {
        return 0;
    }
    let (frame, ticked) = submitting()
        .current
        .take()
        .unwrap_or_else(|| (number(), false));
    if ticked { &OF_A_TICK } else { &OF_THEIR_OWN }.fetch_add(1, Relaxed);
    mark(api, frame, Kind::SubmitEnd);
    mark(api, frame, Kind::PresentStart);
    frame
}

/// Called right after `IDXGISwapChain::Present` for standalone NVAPI Reflex.
pub(crate) fn present_end(frame: u64) {
    if frame != 0
        && let Some(api) = api()
        && !matches!(api, Backend::Streamline)
    {
        mark(api, frame, Kind::PresentEnd);
    }
}

/// Emits a periodic debug summary while Reflex is active.
#[allow(dead_code)]
pub(crate) fn line() {
    if !ACTIVE.load(Relaxed) {
        return;
    }
    let sleeps = SLEEPS.swap(0, Relaxed);
    let slept = SLEPT_US.swap(0, Relaxed);
    tracing::debug!(
        "Reflex since last line: {} sleeps, avg {:.1} ms, max {:.1} ms; ticked {}, own {}; skipped built {}, dropped posted {}, refused {}",
        sleeps,
        slept as f64 / 1e3 / sleeps.max(1) as f64,
        LONGEST_US.swap(0, Relaxed) as f64 / 1e3,
        OF_A_TICK.swap(0, Relaxed),
        OF_THEIR_OWN.swap(0, Relaxed),
        NOT_BEGUN.swap(0, Relaxed),
        NOT_RUN.swap(0, Relaxed),
        REFUSED.swap(0, Relaxed),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nvapi_reflex_structs_match_header_sizes_and_versions() {
        assert_eq!(size_of::<SleepMode>(), 44);
        assert_eq!(size_of::<Marker>(), 88);
        assert_eq!(version::<SleepMode>(), 0x0001_002C);
        assert_eq!(version::<Marker>(), 0x0001_0058);
    }

    #[test]
    fn reflex_mode_names_parse_cleanly() {
        assert_eq!(Mode::from_name("0"), Some(Mode::Off));
        assert_eq!(Mode::from_name(" off "), Some(Mode::Off));
        assert_eq!(Mode::from_name("1"), Some(Mode::On));
        assert_eq!(Mode::from_name("ON"), Some(Mode::On));
        assert_eq!(Mode::from_name("boost"), Some(Mode::Boost));
        assert_eq!(Mode::from_name("2"), Some(Mode::Boost));
        assert_eq!(Mode::from_name("bogus"), None);
    }

    #[test]
    fn reflex_sleep_env_defaults_on_and_honors_disable_values() {
        assert!(parse_sleep_enabled(None));
        assert!(parse_sleep_enabled(Some("")));
        assert!(parse_sleep_enabled(Some("1")));
        assert!(parse_sleep_enabled(Some("on")));
        assert!(parse_sleep_enabled(Some("true")));
        assert!(!parse_sleep_enabled(Some("0")));
        assert!(!parse_sleep_enabled(Some(" OFF ")));
        assert!(!parse_sleep_enabled(Some("false")));
        assert!(!parse_sleep_enabled(Some("no")));
    }
}
