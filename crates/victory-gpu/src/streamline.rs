//! NVIDIA DLSS Super Resolution and DLSS Frame Generation through NVIDIA
//! Streamline, plus AMD FSR 3.1/4 PC upscaling and FSR 3/4 Frame Generation
//! through AMD's FidelityFX SDK, loaded at run time from a folder of the
//! user's; all off by default.
//!
//! - `VICTORY_DLSS=1`: the title's FidelityFX upscaling (its `ffxDispatch`,
//!   served by `victory_hle::modules::fidelityfx`) is done by DLSS instead,
//!   from the same colour, depth, motion vectors, exposure and reactive mask
//!   into the same output, at the same place of the title's command list.
//!   `VICTORY_DLSS_MODE` (dlaa, quality, balanced, performance,
//!   ultraperformance) is the render scale the app patches the title's
//!   renderer to; the DLSS mode follows the sizes the title then passes.
//!   `VICTORY_DLSS_PRESET` (default, j, k, l, m) picks the model.
//! - `VICTORY_FSR_UPSCALE=auto|1`: AMD's PC upscaler (FSR 4 where offered,
//!   else newest FSR 3.1) in DLSS's place.
//! - `VICTORY_FRAMEGEN=1`: DLSS Frame Generation (2x..6x) on our present. The
//!   device's direct queue and the swap chain are made through Streamline's
//!   proxies; every present tags the depth and motion vectors of the last
//!   upscaling submitted before it, with constants made from it, and sends
//!   the latency markers Frame Generation needs (Reflex on). Needs the line
//!   of submissions (`VICTORY_THIN=1` or `VICTORY_ASYNC_SUBMIT=1`).
//! - `VICTORY_FSR_FRAMEGEN=1`: AMD FSR 3/4 Frame Generation where DLSS Frame
//!   Generation does not run.
//! - `VICTORY_STREAMLINE_DIR`: the folder of `sl.interposer.dll`, its plugins
//!   and NGX's DLLs (default [`DEFAULT_DIR`]).
//!
//! Anything missing (the folder, a signature, a feature on this GPU, the
//! device hand-over) leaves the title's own upscaling and our plain present
//! as they were, with a warning in the log.
//!
//! Streamline is used with manual hooking: nothing of D3D12 or DXGI is
//! hooked globally; only the objects handed to `slUpgradeInterface` are
//! proxies (the device that makes the direct queue, the factory that makes
//! the swap chain, and what they make).

#![allow(clippy::not_unsafe_ptr_arg_deref)]

pub(crate) mod abi;
pub mod plan;

pub use plan::Mode;

use std::ffi::{CStr, c_char, c_void};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::*};
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;

use crate::object::Object;

/// Where `sl.interposer.dll` is looked for without `VICTORY_STREAMLINE_DIR`.
pub const DEFAULT_DIR: &str = r"C:\dev\sdk\streamline-sdk-v2.14.16\bin\x64";
const INTERPOSER: &str = "sl.interposer.dll";
/// The project id NGX is given (engine "custom", no NVIDIA application id).
const PROJECT_ID: &CStr = c"6f0d7b2e-3a41-4c1e-9b57-2d8e4f1a9c30";
const ENGINE_VERSION: &CStr = c"VIctory 0.1";
/// The viewport of each feature; frame generation wants 0.
const VIEWPORT_FG: u32 = 0;
const VIEWPORT_DLSS: u32 = 1;
const VIEWPORT_DLSS_RR: u32 = 2;
const DLSS_RR_PLUGIN: &str = "sl.dlss_d.dll";
const NVNGX_DLSSD: &str = "nvngx_dlssd.dll";

/// Where `sl.interposer.dll` is looked for without `VICTORY_STREAMLINE_DIR`:
/// first next to the running executable (`streamline\`, `streamline\bin\x64\`,
/// or the executable's own folder), then [`DEFAULT_DIR`].
fn default_dir() -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(here) = exe.parent()
    {
        for candidate in [
            here.join("streamline"),
            here.join("streamline").join("bin").join("x64"),
            here.to_path_buf(),
        ] {
            if candidate.join(INTERPOSER).is_file() {
                return candidate;
            }
        }
    }
    PathBuf::from(DEFAULT_DIR)
}

/// What the user asked for, read from the environment once.
#[derive(Clone, Debug)]
pub struct Asked {
    pub dlss: bool,
    /// `VICTORY_DLSS_RR=1`: DLSS Ray Reconstruction (`sl.dlss_d.dll`) when G-buffer
    /// guides are present, with transparent Super Resolution fallback on cutscenes/menus.
    pub dlss_rr: bool,
    pub framegen: bool,
    pub mode: Mode,
    pub preset: u32,
    pub dir: PathBuf,
    /// `VICTORY_DLSS_JITTER` and `VICTORY_DLSS_MV`: sign or scale fixes.
    pub jitter: [f32; 2],
    pub mvec: [f32; 2],
    /// `VICTORY_DLSS_REACTIVE=0`: the reactive mask is not given to DLSS.
    pub reactive: bool,
    /// `VICTORY_STREAMLINE_LOG=<folder>`: Streamline's own log there, verbose.
    pub log_dir: Option<PathBuf>,
    /// `VICTORY_FRAMEGEN_HUDLESS=0`: with frame generation, no colour
    /// without the interface is copied or tagged where the title draws its
    /// interface into the frame (Series X).
    pub hudless: bool,
    /// `VICTORY_STREAMLINE_PRESENT=1`: with DLSS and no frame generation,
    /// our swap chain is Streamline's proxy of it, so that Streamline sees
    /// the presents (its bookkeeping per frame).
    pub present_hook: bool,
    /// `VICTORY_FSR_FRAMEGEN=1`: AMD FSR 3 frame generation where DLSS Frame
    /// Generation does not run ([`fsr`]), from `fidelityfx_dir`
    /// (`VICTORY_FIDELITYFX_DIR`).
    pub fsr_framegen: bool,
    /// `VICTORY_FSR_UPSCALE`: AMD's PC upscaler in DLSS's place ([`fsr_upscale`]).
    pub fsr_upscale: fsr_upscale::Asked,
    pub fidelityfx_dir: PathBuf,
    /// The Series S profile (`VICTORY_CONSOLE=series-s`, set by the runner).
    pub series_s: bool,
}

impl Asked {
    /// The switches; an unknown mode or preset name is an error.
    pub fn from_env() -> Result<Self, String> {
        let var = |name: &str| std::env::var(name).ok();
        let on = |name: &str| var(name).is_some_and(|v| v.trim() == "1");
        let dlss_rr = crate::rr::asked();
        let dlss = on("VICTORY_DLSS") || dlss_rr;
        let framegen = on("VICTORY_FRAMEGEN");
        let fsr_framegen = fsr::asked_from_env();
        let fsr_upscale = fsr_upscale::Asked::from_env();
        let mode = match var("VICTORY_DLSS_MODE") {
            Some(name) => Mode::from_name(&name).ok_or_else(|| {
                format!("VICTORY_DLSS_MODE={name}: not one of dlaa, quality, balanced, performance, ultraperformance")
            })?,
            // Frame generation alone keeps the scene at the output's size.
            None if (framegen || fsr_framegen) && !dlss && fsr_upscale == fsr_upscale::Asked::Off => Mode::Dlaa,
            None => Mode::Quality,
        };
        let preset = match var("VICTORY_DLSS_PRESET") {
            Some(name) => plan::preset(&name)
                .ok_or_else(|| format!("VICTORY_DLSS_PRESET={name}: not one of default, e, f, j, k, l, m"))?,
            None => 0,
        };
        Ok(Asked {
            dlss,
            dlss_rr,
            framegen,
            mode,
            preset,
            dir: var("VICTORY_STREAMLINE_DIR")
                .filter(|v| !v.trim().is_empty())
                .map_or_else(default_dir, PathBuf::from),
            jitter: plan::pair(var("VICTORY_DLSS_JITTER").as_deref()),
            mvec: plan::pair(var("VICTORY_DLSS_MV").as_deref()),
            reactive: var("VICTORY_DLSS_REACTIVE").is_none_or(|v| v.trim() != "0"),
            log_dir: var("VICTORY_STREAMLINE_LOG").filter(|v| !v.trim().is_empty() && v.trim() != "0").map(PathBuf::from),
            hudless: var("VICTORY_FRAMEGEN_HUDLESS").is_none_or(|v| v.trim() != "0"),
            present_hook: on("VICTORY_STREAMLINE_PRESENT"),
            fsr_framegen,
            fsr_upscale,
            fidelityfx_dir: fsr::dir_from_env(),
            series_s: crate::console::current() == crate::console::Console::SeriesS,
        })
    }

    pub fn any(&self) -> bool {
        self.dlss || self.dlss_rr || self.framegen || self.fsr_upscale != fsr_upscale::Asked::Off || self.fsr_framegen
    }
}

/// What [`init`] made available: the upscaling (the title's renderer may be
/// patched to the FidelityFX path for it) and frame generation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Available {
    pub dlss: bool,
    pub dlss_rr: bool,
    pub framegen: bool,
    /// AMD's DLLs for FSR 3/4 frame generation are in (it runs if DLSS Frame
    /// Generation does not).
    pub fsr_framegen: bool,
    /// AMD's PC upscaler takes the title's upscalings where DLSS does not ([`fsr_upscale`],
    /// `VICTORY_FSR_UPSCALE`): the title renders through its FidelityFX path, as for DLSS.
    pub fsr_upscale: bool,
}

/// One upscaling the title asked for: a FidelityFX `ffxDispatch` of an
/// upscale, in its own terms (`victory_hle::modules::fidelityfx` reads it).
#[derive(Clone, Copy, Debug)]
pub struct Upscale {
    /// The FidelityFX context.
    pub context: usize,
    /// The title's command list.
    pub list: *const Object,
    /// Colour, depth, motion vectors, exposure, reactive mask, transparency
    /// and composition mask, output: the title's resource (null if none) and
    /// the FidelityFX state it is in.
    pub resources: [(*const Object, u32); 7],
    pub camera: plan::Camera,
    pub pre_exposure: f32,
    pub frame_ms: f32,
}

// SAFETY: pointers to title objects that live until the list has run (the
// title's part, as on the console); nothing else is shared.
unsafe impl Send for Upscale {}

pub const COLOUR: usize = 0;
pub const DEPTH: usize = 1;
pub const MOTION: usize = 2;
pub const EXPOSURE: usize = 3;
pub const REACTIVE: usize = 4;
pub const OUTPUT: usize = 6;

/// What became of an upscaling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Taken {
    /// DLSS (or AMD PC FSR) does it: the title's own must not run.
    Dlss,
    /// Only noted for frame generation: the title's own runs.
    Noted,
    /// Neither: the title's own runs. Why, for the log.
    No(&'static str),
}

macro_rules! once {
    ($level:ident, $($arg:tt)*) => {{
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::$level!($($arg)*));
    }};
}

pub(crate) mod fg_rect;
pub(crate) mod fsr;
pub mod fsr_upscale;
pub(crate) mod gate;
pub(crate) mod stretch;

/// FSR upscaling was asked and its DLL is there ([`init`]); loaded on first use, with the host
/// device ([`fsr_upscaling`]).
static FSR_UP_WANTED: AtomicBool = AtomicBool::new(false);
static FSR_UP_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Whether AMD's PC upscaler takes the title's upscalings: asked, and loaded for the host device
/// (the first call loads it; the title has made its device by the time it makes its upscaler).
fn fsr_upscaling() -> bool {
    static READY: OnceLock<bool> = OnceLock::new();
    if !FSR_UP_WANTED.load(Acquire) {
        return false;
    }
    // (Not decided before the host device exists: asked again then.)
    let (Some(dir), Some(host)) = (FSR_UP_DIR.get(), crate::host::host()) else { return false };
    *READY.get_or_init(|| {
        let ready = fsr_upscale::init(dir, &host.device);
        if !ready {
            fsr_could_not_start();
        }
        ready
    })
}

/// The name of the marker left beside the executable when FSR upscaling passed its check at
/// the start but could not start on the host device; the launcher shows the advice once at its
/// next start and deletes it.
pub const FSR_FAILED_MARKER: &str = "fsr-could-not-start.txt";

/// FSR upscaling was checked at the start but did not start with the host device (a driver's
/// refusal): a plain stretch takes its place ([`stretch`]), softer. Said once, plainly, and left
/// for the launcher.
fn fsr_could_not_start() {
    const ADVICE: &str = "FSR could not start on this driver; the picture is stretched from the lower internal size instead (softer). Turn FSR off in the launcher or update the driver.";
    tracing::error!("{ADVICE}");
    if let Some(dir) = std::env::current_exe().ok().and_then(|exe| exe.parent().map(std::path::Path::to_path_buf)) {
        let _ = std::fs::write(dir.join(FSR_FAILED_MARKER), ADVICE);
    }
}

struct Library(windows_sys::Win32::Foundation::HMODULE);

impl Drop for Library {
    fn drop(&mut self) {
        // SAFETY: this owns the reference LoadLibraryExW took.
        unsafe { windows_sys::Win32::Foundation::FreeLibrary(self.0) };
    }
}

// SAFETY: a module handle.
unsafe impl Send for Library {}
// SAFETY: as above.
unsafe impl Sync for Library {}

/// The library's exported functions.
struct Sl {
    _library: Library,
    init: abi::SlInit,
    is_feature_supported: abi::SlIsFeatureSupported,
    evaluate_feature: abi::SlEvaluateFeature,
    allocate_resources: Option<abi::SlAllocateResources>,
    free_resources: abi::SlFreeResources,
    set_tag_for_frame: abi::SlSetTagForFrame,
    get_feature_requirements: abi::SlGetFeatureRequirements,
    get_feature_version: abi::SlGetFeatureVersion,
    upgrade_interface: abi::SlUpgradeInterface,
    set_constants: abi::SlSetConstants,
    get_native_interface: abi::SlGetNativeInterface,
    get_feature_function: abi::SlGetFeatureFunction,
    get_new_frame_token: abi::SlGetNewFrameToken,
    set_d3d_device: abi::SlSetD3DDevice,
    shutdown: abi::SlShutdown,
}

static SL: OnceLock<Sl> = OnceLock::new();

/// What is on once the library is in: the switches and the features found.
struct Plan {
    asked: Asked,
    dlss: bool,
    dlss_rr: bool,
    framegen: bool,
}

static PLAN: OnceLock<Plan> = OnceLock::new();

/// The per-feature functions, once the device is set.
#[derive(Default)]
struct Functions {
    dlss_optimal: Option<abi::SlDlssGetOptimalSettings>,
    dlss_set_options: Option<abi::SlDlssSetOptions>,
    dlssd_optimal: Option<abi::SlDlssdGetOptimalSettings>,
    dlssd_set_options: Option<abi::SlDlssdSetOptions>,
    dlssd_get_state: Option<abi::SlDlssdGetState>,
    dlssg_set_options: Option<abi::SlDlssgSetOptions>,
    dlssg_get_state: Option<abi::SlDlssgGetState>,
    reflex_set_options: Option<abi::SlReflexSetOptions>,
    reflex_sleep: Option<abi::SlReflexSleep>,
    pcl_set_marker: Option<abi::SlPclSetMarker>,
}

static FUNCTIONS: OnceLock<Functions> = OnceLock::new();
static DLSS_READY: AtomicBool = AtomicBool::new(false);
static DLSS_RR_READY: AtomicBool = AtomicBool::new(false);
static FG_READY: AtomicBool = AtomicBool::new(false);
/// Single-atomic fast-path flag checked in `draw.rs` compute dispatch hooks to
/// capture the title camera (`71883e40620a567a`) for Streamline DLSS-G (#3838).
static FG_CAMERA_WANTED: AtomicBool = AtomicBool::new(false);

/// `VICTORY_SLFG_NO_CAMERA=1`: escape hatch giving Streamline DLSS-G identity
/// clip-to-clip transforms and origin camera axes instead of the title's camera (#3838).
fn slfg_no_camera() -> bool {
    static OFF: OnceLock<bool> = OnceLock::new();
    *OFF.get_or_init(|| {
        let on = std::env::var("VICTORY_SLFG_NO_CAMERA").ok().is_some_and(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "on" | "true" | "yes"
            )
        });
        if on {
            tracing::info!(
                "Streamline: the title's camera is not given to frame generation (VICTORY_SLFG_NO_CAMERA)"
            );
        }
        on
    })
}

fn refresh_fg_camera_wanted() {
    FG_CAMERA_WANTED.store(FG_READY.load(Acquire) && !slfg_no_camera(), Release);
}

/// Fast single-atomic check for `draw.rs`: whether Streamline DLSS-G wants the
/// title camera captured from `TemporalResolve2_Opaque_FrameStatistics` (#3838).
#[inline]
pub(crate) fn fg_camera_wanted() -> bool {
    FG_CAMERA_WANTED.load(Relaxed)
}
/// Last upscaler render & output sizes packed as `[rw<<32|rh, ow<<32|oh]` for the F9 overlay.
static DISPATCH_SIZES: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

fn note_dispatch_sizes(render: [u32; 2], output: [u32; 2]) {
    DISPATCH_SIZES[0].store((u64::from(render[0]) << 32) | u64::from(render[1]), Relaxed);
    DISPATCH_SIZES[1].store((u64::from(output[0]) << 32) | u64::from(output[1]), Relaxed);
}

/// Last upscaler `[render_w, render_h, output_w, output_h]` for the F9 overlay.
pub(crate) fn dispatch_sizes() -> Option<[u32; 4]> {
    let r = DISPATCH_SIZES[0].load(Relaxed);
    let o = DISPATCH_SIZES[1].load(Relaxed);
    if r == 0 || o == 0 {
        return None;
    }
    Some([(r >> 32) as u32, r as u32, (o >> 32) as u32, o as u32])
}

/// Whether Streamline DLSS Ray Reconstruction (`sl.dlss_d.dll`) is ready on the device.
pub(crate) fn rr_available() -> bool {
    DLSS_RR_READY.load(Acquire)
}

/// Total upscalings evaluated so far (used by `rr/gbuffer` probe diagnostics).
pub(crate) fn evaluated_count() -> u64 {
    EVALUATED_ALL.load(Relaxed)
}

/// Frame generation state for the F9 performance overlay: `(dlssg_active, fsr_shown_each)`.
pub(crate) fn fg_overlay_state() -> (bool, Option<u32>) {
    let dlssg = FG_ACTIVE.load(Acquire)
        && FG_READY.load(Acquire)
        && SWAP_CHAIN_PROXIED.load(Acquire)
        && FG_FRAMES_ASKED.load(Relaxed) > 0;
    let fsr_each = (!dlssg).then(fsr::shown_per_frame).flatten();
    (dlssg, fsr_each)
}
/// Reflex low latency was asked for (frame generation's setup): it stays on
/// for the process.
static REFLEX_ON: AtomicBool = AtomicBool::new(false);

/// Whether Reflex paces this process (set up with frame generation).
#[allow(dead_code)] // Phase 2 wiring
pub(crate) fn reflex_on() -> bool {
    REFLEX_ON.load(Acquire)
}

/// Whether Streamline DLSS Frame Generation is active on a proxied swap chain.
pub(crate) fn fg_ready() -> bool {
    FG_READY.load(Acquire) && SWAP_CHAIN_PROXIED.load(Acquire)
}

/// Whether Streamline Reflex (`slReflexSetOptions` + `slReflexSleep` + PCL) is loaded.
pub(crate) fn reflex_available() -> bool {
    SL.get().is_some()
        && FUNCTIONS.get().is_some_and(|f| {
            f.reflex_set_options.is_some()
                && f.reflex_sleep.is_some()
                && f.pcl_set_marker.is_some()
        })
}

/// Sets Streamline Reflex mode (`0` off, `1` low latency, `2` low latency + boost).
pub(crate) fn reflex_set_mode(mode: u32) -> bool {
    let Some(set) = FUNCTIONS.get().and_then(|f| f.reflex_set_options) else {
        return false;
    };
    let options = abi::ReflexOptions {
        base: abi::BaseStructure::new(abi::REFLEX_OPTIONS, 1),
        mode,
        frame_limit_us: 0,
        use_markers_to_optimize: true,
        virtual_key: 0,
        id_thread: 0,
    };
    // SAFETY: filled options alive through the call.
    let code = unsafe { set(&options) };
    if code == 0 {
        REFLEX_ON.store(mode != abi::REFLEX_OFF, Release);
        true
    } else {
        once!(warn, code, result = abi::result_name(code), "Streamline: slReflexSetOptions failed");
        false
    }
}

/// Calls `slReflexSleep` for `frame` when Streamline Reflex is loaded.
pub(crate) fn reflex_sleep(frame: u64) -> bool {
    let (Some(sl), Some(sleep)) = (SL.get(), FUNCTIONS.get().and_then(|f| f.reflex_sleep)) else {
        return false;
    };
    let Some(token) = frame_token(sl, (frame as u32).max(1)) else {
        return false;
    };
    // SAFETY: valid Streamline frame token.
    let code = unsafe { sleep(token) };
    if code != 0 {
        once!(warn, code, result = abi::result_name(code), "Streamline: slReflexSleep failed");
    }
    code == 0
}

/// Calls `slPCLSetMarker` for `kind` (`0..=5`) and `frame`.
pub(crate) fn reflex_marker(kind: u32, frame: u64) -> bool {
    let (Some(sl), Some(marker)) = (SL.get(), FUNCTIONS.get().and_then(|f| f.pcl_set_marker))
    else {
        return false;
    };
    let Some(token) = frame_token(sl, (frame as u32).max(1)) else {
        return false;
    };
    // SAFETY: valid Streamline frame token and PCL marker kind.
    unsafe { marker(kind, token) == 0 }
}

/// Streamline's proxies kept for frame generation: the device that made the
/// direct queue and the queue the swap chain is made on.
struct Proxies {
    _device: ID3D12Device,
    queue: ID3D12CommandQueue,
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Proxies {}
// SAFETY: as above.
unsafe impl Sync for Proxies {}

static PROXIES: OnceLock<Proxies> = OnceLock::new();
/// Our present goes through Streamline's swap chain.
static SWAP_CHAIN_PROXIED: AtomicBool = AtomicBool::new(false);
/// Our swap chain is Streamline's proxy of it ([`present_hooked`]).
static PRESENT_HOOKED: AtomicBool = AtomicBool::new(false);

/// Library calls that are not thread safe, and what the upscaling keeps
/// between frames, one caller at a time.
#[derive(Default)]
struct Calls {
    /// Optimal render sizes by output size and mode (SR).
    optimal: Vec<([u32; 2], u32, Option<[u32; 2]>)>,
    /// Optimal render sizes by output size and mode (RR).
    optimal_rr: Vec<([u32; 2], u32, Option<[u32; 2]>)>,
    /// The mode and sizes the last SR options named.
    last: Option<(u32, [u32; 2], [u32; 2])>,
    /// The mode, sizes, and normal/roughness packing the last RR options named.
    last_rr: Option<(u32, [u32; 2], [u32; 2], bool)>,
    /// Whether Streamline currently holds allocated resources for SR / RR.
    sr_allocated: bool,
    rr_allocated: bool,
    /// Whether SR prewarming alongside active RR has already been attempted.
    rr_prewarmed_sr: bool,
    /// Frame generation: on, and the frame whose simulation began.
    framegen_on: bool,
    simulating: Option<u32>,
}

static CALLS: Mutex<Calls> = Mutex::new(Calls {
    optimal: Vec::new(),
    optimal_rr: Vec::new(),
    last: None,
    last_rr: None,
    sr_allocated: false,
    rr_allocated: false,
    rr_prewarmed_sr: false,
    framegen_on: false,
    simulating: None,
});

fn calls() -> std::sync::MutexGuard<'static, Calls> {
    CALLS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Latency markers set where the title does what they name
/// (`VICTORY_FRAMEGEN_MARKERS`, on unless `0`), for frame generation's and
/// Reflex's pacing: the simulation begins when the title's frame does (its
/// wait for the frame's tick returns), it ends and the render submission
/// begins at the title's first submission after its last present, and the
/// submission ends at its present. Off, or where one was not seen, the
/// marker is set at our present of the frame, as all four were before: the
/// title's thread had then gone on for most of a frame, and our present
/// runs on the line's thread after its submissions.
///
/// A frame is its present's number ([`crate::queue`]): the title's next
/// present is the frame its markers are set for.
fn title_markers() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_FRAMEGEN_MARKERS").is_none_or(|v| v != "0"))
}

/// Of [`MARKED`], by the marker they keep.
const M_SIMULATION_START: usize = 0;
const M_SIMULATION_END: usize = 1;
const M_RENDER_SUBMIT_START: usize = 2;
const M_RENDER_SUBMIT_END: usize = 3;

/// The frames each marker of the title's ([`title_markers`]) was set for, the
/// last [`RING`] of them by frame: the title runs a frame or two ahead of our
/// present on the line's thread, which looks its frame up here.
const RING: usize = 8;
static MARKED: [[std::sync::atomic::AtomicU32; RING]; 4] =
    [const { [const { std::sync::atomic::AtomicU32::new(0) }; RING] }; 4];

fn marked(slot: usize, frame: u32) -> bool {
    MARKED[slot][frame as usize % RING].load(Relaxed) == frame
}

/// Since the last frame-rate line: markers of the end of the simulation and
/// of the render submission set at our present for want of the title's, and
/// all of them.
static TITLE_MARKERS_MISSED: AtomicU64 = AtomicU64::new(0);
/// Since the last frame-rate line: upscalings by DLSS whose jitter was not
/// zero.
static JITTERED: AtomicU64 = AtomicU64::new(0);
static TITLE_MARKERS_ALL: AtomicU64 = AtomicU64::new(0);

/// Frames frame generation makes for each rendered one, as asked for when it
/// was switched on last ([`frames_to_generate`]).
static FG_FRAMES_ASKED: AtomicU32 = AtomicU32::new(0);

/// Frame generation is to be switched on again with more generated frames:
/// when it was switched on, the most it could make was not known yet
/// (`slDLSSGGetState` said 1 before the feature had run), and a later state
/// says more, up to what `VICTORY_FRAMEGEN_FRAMES` asks. Without this, 3x to
/// 6x picked in the launcher while frame generation had been off gave 2x
/// (user report, 2026-11-28: it only applied when chosen with the game open
/// and restarted).
static FG_RAISE: AtomicBool = AtomicBool::new(false);

/// Whether frame generation was last told a part of the back buffer to work
/// on (black bars, `picture`): a null tag ends it.
static SUBRECT_TAGGED: AtomicBool = AtomicBool::new(false);

/// The back buffer's size frame generation was last told (width in the high
/// half): told again when it changes, as when the bars end.
static FG_COLOR: AtomicU64 = AtomicU64::new(0);

/// Frames shown for each rendered one with frame generation
/// (`VICTORY_FRAMEGEN_FRAMES`, 2 to 6; 2 when unset): 3 to 6 are DLSS
/// Multi Frame Generation, which RTX 50 cards offer. Asked for as frames to
/// generate (one less), and no more than frame generation says it can (on a
/// card or driver that reports fewer, that many).
fn frames_to_generate(most: u32) -> u32 {
    static SHOWN: OnceLock<u32> = OnceLock::new();
    let shown = *SHOWN.get_or_init(|| {
        let shown = std::env::var("VICTORY_FRAMEGEN_FRAMES").ok().and_then(|v| v.trim().parse::<u32>().ok()).unwrap_or(2);
        if !(2..=6).contains(&shown) {
            tracing::warn!(shown, "VICTORY_FRAMEGEN_FRAMES: 2 to 6 frames shown for each rendered one; 2 is taken");
            return 2;
        }
        shown
    });
    (shown - 1).min(most.max(1))
}

/// What of a `budget` (bytes) of the card's memory is left free while frame generation runs and
/// no limit is given (`VICTORY_VRAM_BUDGET_MB`): a sixteenth, 256 MB at least and 512 MB at
/// most (`VICTORY_FRAMEGEN_RESERVE_MB=<n>` says another, 0: none). Frame generation makes its own
/// textures at its first present and the system lowers the budget then (15,209 MB to 13,691 MB
/// on a 16 GB card, foxhound#153's log); planned up to the whole budget, the card was full some
/// 20 to 30 minutes in, DLSS answered "out of VRAM" for every upscaling and no generated frame
/// was shown (foxhound#106, #169, #202).
///
/// Phase 2 subtracts `framegen_reserve(own.Budget)` and `dlss_shed_bytes()` in `host::Host::video_memory`.
#[allow(dead_code)] // Phase 2 wires host.rs::video_memory
pub(crate) fn framegen_reserve(budget: u64) -> u64 {
    static ASKED: OnceLock<Option<u64>> = OnceLock::new();
    let asked = *ASKED.get_or_init(|| {
        let mb = std::env::var("VICTORY_FRAMEGEN_RESERVE_MB").ok()?.trim().parse::<u64>().ok()?;
        tracing::info!(mb, "the card's memory left free for frame generation (VICTORY_FRAMEGEN_RESERVE_MB)");
        Some(mb << 20)
    });
    if !framegen_planned() {
        return 0;
    }
    let reserve = asked.unwrap_or_else(|| framegen_reserve_of(budget));
    static SAID: AtomicBool = AtomicBool::new(false);
    if reserve != 0 && !SAID.swap(true, Relaxed) {
        tracing::info!(
            "frame generation is on: {} MB of the card's {} MB budget are left free for it (VICTORY_FRAMEGEN_RESERVE_MB=0: none; VICTORY_VRAM_BUDGET_MB sets the budget itself)",
            reserve >> 20,
            budget >> 20
        );
    }
    // (Never more than half: a small budget still plans with something.)
    reserve.min(budget / 2)
}

/// [`framegen_reserve`]'s own rule for a `budget` in bytes.
pub(crate) fn framegen_reserve_of(budget: u64) -> u64 {
    (budget / 16).clamp(256 << 20, 512 << 20)
}

/// Bytes taken off the budget of the card's memory since DLSS ran out of it ([`dlss_out_of_memory`]).
static DLSS_SHED: AtomicU64 = AtomicU64::new(0);
/// Upscalings in a row that DLSS did without running out of memory, while
/// some of the budget is taken off ([`DLSS_SHED`]).
static DLSS_FINE: AtomicU64 = AtomicU64::new(0);

/// One step of [`DLSS_SHED`], the most it comes to, and how many consecutive
/// good upscalings give one step back (about a minute at 30 fps).
const DLSS_SHED_STEP: u64 = 512 << 20;
const DLSS_SHED_MOST: u64 = 2048 << 20;
const DLSS_GIVE_BACK_AFTER: u64 = 1800;

/// Bytes currently taken off the VRAM budget by DLSS out-of-VRAM shedding.
#[allow(dead_code)] // Phase 2 wires host.rs::video_memory
pub(crate) fn dlss_shed_bytes() -> u64 {
    DLSS_SHED.load(Relaxed)
}

/// DLSS answered "out of VRAM" for a run of upscalings: the budget is taken
/// a step lower from now on, to 2,048 MB lower at most, so the texture queue's
/// line comes down and textures leave the card until DLSS has its memory again
/// (`VICTORY_DLSS_SHED=0`: the failures are only logged, as before).
pub(crate) fn dlss_out_of_memory() {
    static ON: OnceLock<bool> = OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_DLSS_SHED").is_none_or(|v| v != "0")) {
        return;
    }
    DLSS_FINE.store(0, Relaxed);
    let stepped = DLSS_SHED.fetch_update(Relaxed, Relaxed, dlss_shed_next);
    match stepped {
        Ok(was) => tracing::warn!(
            "DLSS is out of the card's memory: the budget is taken {} MB lower from now on (VICTORY_DLSS_SHED=0: not)",
            (was + DLSS_SHED_STEP) >> 20
        ),
        Err(_) => {
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Relaxed) {
                tracing::warn!(
                    "DLSS is still out of the card's memory with the budget {} MB lower: no further step; a lower VRAM limit, DLSS mode or resolution is needed",
                    DLSS_SHED_MOST >> 20
                );
            }
        }
    }
}

/// [`DLSS_SHED`] after one more step, `None` at the most.
fn dlss_shed_next(shed: u64) -> Option<u64> {
    (shed < DLSS_SHED_MOST).then_some(shed + DLSS_SHED_STEP)
}

/// DLSS did an upscaling: after [`DLSS_GIVE_BACK_AFTER`] of them in a row
/// with some of the budget taken off, a step of it is given back.
pub(crate) fn dlss_memory_fine() {
    if DLSS_SHED.load(Relaxed) == 0 {
        return;
    }
    if DLSS_FINE.fetch_add(1, Relaxed) + 1 < DLSS_GIVE_BACK_AFTER {
        return;
    }
    DLSS_FINE.store(0, Relaxed);
    if let Ok(was) = DLSS_SHED.fetch_update(Relaxed, Relaxed, |s| s.checked_sub(DLSS_SHED_STEP)) {
        tracing::info!(
            "DLSS has had its memory for {DLSS_GIVE_BACK_AFTER} upscalings: {} MB of the budget given back, {} MB still taken off",
            DLSS_SHED_STEP >> 20,
            (was - DLSS_SHED_STEP) >> 20
        );
    }
}

/// Sets `marker` for `frame` on the title's thread unless it is set for that
/// frame already; whether it is set now (or was).
fn mark_title(slot: usize, marker: u32, frame: u32) -> bool {
    if !title_markers() || !FG_READY.load(Acquire) || !SWAP_CHAIN_PROXIED.load(Acquire) {
        return false;
    }
    if marked(slot, frame) {
        return true;
    }
    let (Some(sl), Some(set)) = (SL.get(), FUNCTIONS.get().and_then(|f| f.pcl_set_marker)) else {
        return false;
    };
    let Some(token) = frame_token(sl, frame) else {
        return false;
    };
    let began = std::time::Instant::now();
    // SAFETY: a marker for a token of ours.
    unsafe { set(marker, token) };
    spent(T_MARKERS, began);
    MARKED[slot][frame as usize % RING].store(frame, Relaxed);
    true
}

/// The title's frame begins: its simulation does, for its next present
/// (`presented`: the presents so far).
pub(crate) fn title_frame_begins(presented: u64) {
    mark_title(M_SIMULATION_START, abi::SIMULATION_START, presented.wrapping_add(1) as u32);
}

/// The title submits lists: at the first since its last present its
/// simulation ends and the frame's render submission begins.
pub(crate) fn title_submits(presented: u64) {
    let frame = presented.wrapping_add(1) as u32;
    if marked(M_RENDER_SUBMIT_START, frame) {
        return;
    }
    // (In order: the simulation's start first, if the frame's begin was not
    // seen.)
    mark_title(M_SIMULATION_START, abi::SIMULATION_START, frame);
    mark_title(M_SIMULATION_END, abi::SIMULATION_END, frame);
    mark_title(M_RENDER_SUBMIT_START, abi::RENDER_SUBMIT_START, frame);
}

/// The title presents frame `frame`: its render submission ends.
pub(crate) fn title_presents(frame: u64) {
    let frame = frame as u32;
    if marked(M_RENDER_SUBMIT_START, frame) {
        mark_title(M_RENDER_SUBMIT_END, abi::RENDER_SUBMIT_END, frame);
    }
}

// Counters since the last frame-rate line: upscalings done by DLSS, failed,
// left to the title; presents with frame generation on and off, frames it
// reported shown; and in all.
static EVALUATED: AtomicU64 = AtomicU64::new(0);
/// Upscalings in a row that DLSS answered "out of VRAM" (back to 0 with one that worked), and
/// how many of them take the budget a step down ([`dlss_out_of_memory`]): a second's worth at 30 fps.
static OUT_OF_VRAM_RUN: AtomicU64 = AtomicU64::new(0);
const OUT_OF_VRAM_RUN_STEP: u64 = 30;
static FAILED: AtomicU64 = AtomicU64::new(0);
static FORWARDED: AtomicU64 = AtomicU64::new(0);
static FG_ON: AtomicU64 = AtomicU64::new(0);
static FG_OFF: AtomicU64 = AtomicU64::new(0);
static FG_SHOWN: AtomicU64 = AtomicU64::new(0);
static EVALUATED_ALL: AtomicU64 = AtomicU64::new(0);
static FG_STATUS: AtomicU32 = AtomicU32::new(0);
/// Presents with frame generation on, and frames it showed, in all.
static FG_ON_ALL: AtomicU64 = AtomicU64::new(0);
static FG_SHOWN_ALL: AtomicU64 = AtomicU64::new(0);
static FG_ACTIVE: AtomicBool = AtomicBool::new(false);
/// Upscalings noted so far (their ids).
static NEXT_ID: AtomicU64 = AtomicU64::new(0);
/// [`check`] presents from its one thread, with nothing else submitting.
static CHECKING: AtomicBool = AtomicBool::new(false);

/// Cumulative generated frames while a frame-generation feature is active.
#[allow(dead_code)] // Phase 2 wiring
pub(crate) fn generated_frames() -> Option<u64> {
    if FG_ACTIVE.load(Acquire) && FG_READY.load(Acquire) && SWAP_CHAIN_PROXIED.load(Acquire) {
        Some(FG_SHOWN_ALL.load(Relaxed))
    } else {
        fsr::generated_frames()
    }
}

/// Loads Streamline from `asked.dir` and asks for what `asked` names; call
/// once, before the host device is made (`crate::host::host`) and before the
/// title's imports are bound. Fails soft: what is not there is logged and
/// left off.
pub fn init(asked: &Asked) -> Available {
    let available = if !(asked.dlss || asked.framegen) {
        Available::default()
    } else {
        match load_and_init(asked, true) {
            Ok(available) => available,
            Err(why) => {
                tracing::warn!(
                    folder = %asked.dir.display(),
                    "Streamline: {why}; DLSS and frame generation stay off, the title's own upscaling and our present run"
                );
                Available::default()
            }
        }
    };
    // AMD's PC upscaler in DLSS's place (VIctibard, game6coder): always when asked so, else where DLSS
    // upscaling is not available. Its DLL is probed now; it is loaded with the host device at first use.
    let fsr_upscale = match asked.fsr_upscale {
        fsr_upscale::Asked::On => true,
        fsr_upscale::Asked::Auto => !available.dlss,
        fsr_upscale::Asked::Off => false,
    } && {
        // Decided by a real load (signature, exports, an upscaler offered), before the title's
        // image is set up for an upscaling of ours: a DLL that fails later would leave the title
        // on a path it cannot run alone.
        match fsr_upscale::probe(&asked.fidelityfx_dir) {
            Ok(provider) => {
                tracing::info!(folder = %asked.fidelityfx_dir.display(), provider, "FSR upscaling: AMD's PC upscaler loads here");
                true
            }
            Err(why) => {
                tracing::warn!(folder = %asked.fidelityfx_dir.display(), "FSR upscaling: {why}; it stays off");
                false
            }
        }
    };
    if fsr_upscale {
        let _ = FSR_UP_DIR.set(asked.fidelityfx_dir.clone());
        FSR_UP_WANTED.store(true, Release);
        tracing::info!(
            mode = asked.mode.name(),
            "FSR upscaling: AMD's PC upscaler takes the title's upscalings in DLSS's place, the scene at the mode's scale"
        );
    }
    // On both profiles: on Series S without an upscaling of ours the title runs its own upscaler beside
    // frame generation, and it stopped on its own check there (VIctibard's finding; its issues #272,
    // #308, #331). Off then, with the reason said; the launcher asks the player to choose an upscaler.
    let fsr_needs_dlss = asked.fsr_framegen && !fsr_upscale && (!available.dlss || asked.mode == Mode::Dlaa);
    if fsr_needs_dlss {
        tracing::warn!(
            "FSR frame generation stays off: it needs DLSS upscaling (Quality, Balanced or Performance, not DLAA) or FSR upscaling (VICTORY_FSR_UPSCALE), on either profile; without one the title can stop on its own check"
        );
    }
    let fsr_framegen = asked.fsr_framegen && !fsr_needs_dlss && fsr::init(&asked.fidelityfx_dir);
    Available { fsr_framegen, fsr_upscale, ..available }
}

fn load_and_init(asked: &Asked, require_line: bool) -> Result<Available, String> {
    let path = std::path::absolute(asked.dir.join(INTERPOSER)).map_err(|e| e.to_string())?;
    if !path.is_file() {
        return Err(format!("no {INTERPOSER} in that folder (VICTORY_STREAMLINE_DIR)"));
    }
    verify_signature(&path)?;
    let sl = load(&path)?;
    let sl = SL.get_or_init(|| sl);
    let dir_wide: Vec<u16> = wide(&asked.dir);
    let paths = [dir_wide.as_ptr()];
    let log_wide = asked.log_dir.as_deref().map(wide);
    // Frame generation presents from the line's thread, in order with the
    // submissions: without the line it is not loaded at all.
    let framegen_asked = asked.framegen && (!require_line || line_asked());
    if asked.framegen && !framegen_asked {
        tracing::warn!(
            "DLSS Frame Generation needs the line of submissions (VICTORY_THIN=1 or VICTORY_ASYNC_SUBMIT=1): frame generation stays off"
        );
    }
    let mut features = Vec::new();
    if asked.dlss {
        features.push(abi::FEATURE_DLSS);
    }
    let rr_plugin_ok = if asked.dlss_rr {
        let plugin = asked.dir.join(DLSS_RR_PLUGIN);
        if !plugin.is_file() {
            tracing::warn!(
                path = %plugin.display(),
                "DLSS Ray Reconstruction: missing {DLSS_RR_PLUGIN} in Streamline folder; staying on Super Resolution"
            );
            false
        } else if let Err(why) = verify_signature(&plugin) {
            tracing::warn!("DLSS Ray Reconstruction: {why}; staying on Super Resolution");
            false
        } else {
            let ngx = asked.dir.join(NVNGX_DLSSD);
            if ngx.is_file()
                && let Err(why) = verify_signature(&ngx)
            {
                tracing::warn!("DLSS Ray Reconstruction: {why}; staying on Super Resolution");
                false
            } else {
                features.push(abi::FEATURE_DLSS_RR);
                true
            }
        }
    } else {
        false
    };
    if framegen_asked {
        features.extend([abi::FEATURE_DLSS_G, abi::FEATURE_REFLEX, abi::FEATURE_PCL]);
    }
    let preferences = abi::Preferences {
        base: abi::BaseStructure::new(abi::PREFERENCES, 1),
        show_console: false,
        log_level: if asked.log_dir.is_some() { abi::LOG_VERBOSE } else { abi::LOG_DEFAULT },
        paths_to_plugins: paths.as_ptr(),
        num_paths_to_plugins: 1,
        path_to_logs_and_data: log_wide.as_ref().map_or(std::ptr::null(), |w| w.as_ptr()),
        allocate_callback: std::ptr::null(),
        release_callback: std::ptr::null(),
        log_message_callback: Some(log_message),
        // No downloads (OTA): only what is in the folder runs.
        flags: abi::DISABLE_CL_STATE_TRACKING
            | abi::DISABLE_DEBUG_TEXT
            | abi::USE_MANUAL_HOOKING
            | abi::USE_DXGI_FACTORY_PROXY
            | abi::USE_FRAME_BASED_RESOURCE_TAGGING,
        features_to_load: features.as_ptr(),
        num_features_to_load: features.len() as u32,
        application_id: 0,
        engine: abi::ENGINE_CUSTOM,
        engine_version: ENGINE_VERSION.as_ptr(),
        project_id: PROJECT_ID.as_ptr(),
        render_api: abi::RENDER_API_D3D12,
    };
    // SAFETY: a filled preferences structure; the library copies what it keeps.
    let code = unsafe { (sl.init)(&preferences, abi::SDK_VERSION) };
    if code != 0 {
        return Err(format!("slInit failed: {} ({code})", abi::result_name(code)));
    }
    let adapter = default_adapter();
    let luid = adapter.as_ref().map(|a| a.1);
    let supported = |feature: u32| -> Result<(), String> {
        let Some(luid) = luid else { return Err("no adapter".into()) };
        let info = abi::AdapterInfo {
            base: abi::BaseStructure::new(abi::ADAPTER_INFO, 1),
            device_luid: std::ptr::from_ref(&luid).cast(),
            device_luid_size: size_of_val(&luid) as u32,
            vk_physical_device: std::ptr::null_mut(),
        };
        // SAFETY: an adapter description that lives through the call.
        let code = unsafe { (sl.is_feature_supported)(feature, &info) };
        if code == 0 { Ok(()) } else { Err(format!("{} ({code})", abi::result_name(code))) }
    };
    let dlss = asked.dlss && report("DLSS Super Resolution", abi::FEATURE_DLSS, supported(abi::FEATURE_DLSS), sl);
    let dlss_rr = rr_plugin_ok && report("DLSS Ray Reconstruction", abi::FEATURE_DLSS_RR, supported(abi::FEATURE_DLSS_RR), sl);
    let framegen = framegen_asked
        && report("DLSS Frame Generation", abi::FEATURE_DLSS_G, supported(abi::FEATURE_DLSS_G), sl)
        && report("Reflex", abi::FEATURE_REFLEX, supported(abi::FEATURE_REFLEX), sl);
    tracing::info!(
        library = %path.display(),
        sdk = "2.14.16",
        adapter = adapter.as_ref().map_or("?", |a| a.0.as_str()),
        dlss,
        dlss_rr,
        framegen,
        mode = asked.mode.name(),
        preset = asked.preset,
        "Streamline loaded (manual hooking, no downloads)"
    );
    let _ = PLAN.set(Plan { asked: asked.clone(), dlss, dlss_rr, framegen });
    Ok(Available { dlss, dlss_rr, framegen, fsr_framegen: false, fsr_upscale: false })
}

/// Logs whether a feature is supported, with its requirements; whether it is.
fn report(name: &str, feature: u32, supported: Result<(), String>, sl: &Sl) -> bool {
    let mut requirements: abi::FeatureRequirements = unsafe_zeroed_requirements();
    // SAFETY: a structure to fill.
    let asked = unsafe { (sl.get_feature_requirements)(feature, &mut requirements) };
    let needs = (asked == 0).then(|| {
        format!(
            "OS {} (needs {}), driver {} (needs {}){}{}",
            requirements.os_version_detected,
            requirements.os_version_required,
            requirements.driver_version_detected,
            requirements.driver_version_required,
            if requirements.flags & abi::REQUIRES_HARDWARE_SCHEDULING != 0 { ", hardware GPU scheduling" } else { "" },
            if requirements.flags & abi::REQUIRES_VSYNC_OFF != 0 { ", v-sync off" } else { "" },
        )
    });
    match supported {
        Ok(()) => {
            tracing::info!(requirements = needs.as_deref().unwrap_or("?"), "Streamline: {name} is supported on this GPU");
            true
        }
        Err(why) => {
            tracing::warn!(requirements = needs.as_deref().unwrap_or("?"), "Streamline: {name} is not supported here: {why}");
            false
        }
    }
}

fn unsafe_zeroed_requirements() -> abi::FeatureRequirements {
    // SAFETY: plain data; pointers null, counts zero.
    let mut r: abi::FeatureRequirements = unsafe { std::mem::zeroed() };
    r.base = abi::BaseStructure::new(abi::FEATURE_REQUIREMENTS, 2);
    r
}

/// Whether the switches turn the line of submissions on (frame generation
/// presents from its thread, in order with the submissions).
fn line_asked() -> bool {
    let on = |name: &str| std::env::var_os(name).is_some_and(|v| v == "1");
    on("VICTORY_THIN") || on("VICTORY_ASYNC_SUBMIT")
}

unsafe extern "C" fn log_message(kind: u32, message: *const c_char) {
    if message.is_null() {
        return;
    }
    // SAFETY: a NUL-terminated message for the call.
    let text = unsafe { CStr::from_ptr(message) }.to_string_lossy();
    let text = text.trim_end();
    // (Every plugin in the folder that was not asked for says so.)
    let noise = text.contains("since it is was not requested by the host");
    match kind {
        abi::LOG_ERROR => tracing::error!(target: "streamline", "{text}"),
        abi::LOG_WARN if !noise => tracing::warn!(target: "streamline", "{text}"),
        _ => tracing::debug!(target: "streamline", "{text}"),
    }
}

fn wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain([0]).collect()
}

/// The card the host device is made on (`hardware_adapter`; else the first
/// adapter, where a device made with no adapter named is), its name and LUID.
fn default_adapter() -> Option<(String, windows::Win32::Foundation::LUID)> {
    if let Some((adapter, name, _)) = victory_shader::emit::host::hardware_adapter() {
        // SAFETY: a plain DXGI query.
        return unsafe { adapter.GetDesc1() }.ok().map(|d| (name, d.AdapterLuid));
    }
    // SAFETY: plain DXGI queries.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let adapter = factory.EnumAdapters1(0).ok()?;
        let desc = adapter.GetDesc1().ok()?;
        let len = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
        Some((String::from_utf16_lossy(&desc.Description[..len]), desc.AdapterLuid))
    }
}

/// The folder of AMD's FidelityFX DLLs (`VICTORY_FIDELITYFX_DIR`, else `fidelityfx` beside the
/// executable), for a host library.
pub fn fidelityfx_dir() -> PathBuf {
    fsr::dir_from_env()
}

/// [`verify_signature`], for a host library's DLL (AMD's FidelityFX upscaler,
/// a host library).
pub fn signed(path: &Path) -> Result<(), String> {
    verify_signature(path)
}

/// The Authenticode signature of `path` (NVIDIA and AMD sign their DLLs), checked
/// without going online.
fn verify_signature(path: &Path) -> Result<(), String> {
    use windows_sys::Win32::Security::WinTrust::*;
    let file = wide(path);
    let mut info = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: file.as_ptr(),
        hFile: std::ptr::null_mut(),
        pgKnownSubject: std::ptr::null_mut(),
    };
    let mut data = WINTRUST_DATA {
        cbStruct: size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 { pFile: &mut info },
        dwStateAction: WTD_STATEACTION_VERIFY,
        dwProvFlags: WTD_CACHE_ONLY_URL_RETRIEVAL | WTD_REVOCATION_CHECK_NONE,
        ..Default::default()
    };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // SAFETY: filled structures that live through both calls.
    let code = unsafe { WinVerifyTrust(std::ptr::null_mut(), &mut action, (&raw mut data).cast()) };
    data.dwStateAction = WTD_STATEACTION_CLOSE;
    // SAFETY: as above; closes the state the first call opened.
    unsafe { WinVerifyTrust(std::ptr::null_mut(), &mut action, (&raw mut data).cast()) };
    if code == 0 {
        Ok(())
    } else {
        Err(format!("{} is not validly signed ({:#x})", path.display(), code as u32))
    }
}

fn load(path: &Path) -> Result<Sl, String> {
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    let file = wide(path);
    // Its own folder and System32 only, never the current folder.
    // SAFETY: a NUL-terminated full path.
    let module =
        unsafe { LoadLibraryExW(file.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32) };
    if module.is_null() {
        return Err(format!("{INTERPOSER} did not load ({})", std::io::Error::last_os_error()));
    }
    let library = Library(module);
    let find = |name: &CStr| {
        // SAFETY: a loaded module and a NUL-terminated name.
        unsafe { GetProcAddress(module, name.as_ptr().cast()) }
            .map(|f| f as *const c_void)
            .ok_or_else(|| format!("{INTERPOSER} has no {}", name.to_string_lossy()))
    };
    macro_rules! get {
        ($name:literal, $t:ty) => {
            // SAFETY: the export of that name has the header's signature.
            unsafe { std::mem::transmute::<*const c_void, $t>(find($name)?) }
        };
    }
    let allocate_resources = find(c"slAllocateResources").ok().map(|p| {
        // SAFETY: the export of that name has the header's signature.
        unsafe { std::mem::transmute::<*const c_void, abi::SlAllocateResources>(p) }
    });
    Ok(Sl {
        init: get!(c"slInit", abi::SlInit),
        is_feature_supported: get!(c"slIsFeatureSupported", abi::SlIsFeatureSupported),
        evaluate_feature: get!(c"slEvaluateFeature", abi::SlEvaluateFeature),
        allocate_resources,
        free_resources: get!(c"slFreeResources", abi::SlFreeResources),
        set_tag_for_frame: get!(c"slSetTagForFrame", abi::SlSetTagForFrame),
        get_feature_requirements: get!(c"slGetFeatureRequirements", abi::SlGetFeatureRequirements),
        get_feature_version: get!(c"slGetFeatureVersion", abi::SlGetFeatureVersion),
        upgrade_interface: get!(c"slUpgradeInterface", abi::SlUpgradeInterface),
        set_constants: get!(c"slSetConstants", abi::SlSetConstants),
        get_native_interface: get!(c"slGetNativeInterface", abi::SlGetNativeInterface),
        get_feature_function: get!(c"slGetFeatureFunction", abi::SlGetFeatureFunction),
        get_new_frame_token: get!(c"slGetNewFrameToken", abi::SlGetNewFrameToken),
        set_d3d_device: get!(c"slSetD3DDevice", abi::SlSetD3DDevice),
        shutdown: get!(c"slShutdown", abi::SlShutdown),
        _library: library,
    })
}

/// Whether a window of this process is the one in front now (for the frame
/// generation line: a second with one frame shown a present is then told
/// from one in which another program's window was in front).
fn window_in_front() -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    let mut process = 0;
    // SAFETY: plain queries; room for the answer.
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &mut process) };
    process == std::process::id()
}

/// Whether frame generation runs on the presents (DLSS's, or FSR 3's): it
/// takes card memory of its own, which the budget leaves free
/// ([`framegen_reserve`]).
pub(crate) fn framegen_planned() -> bool {
    PLAN.get().is_some_and(|p| p.framegen) || fsr::noting()
}

/// Whether the title's FidelityFX calls are to be served (DLSS, FSR upscaling,
/// or frame generation is on): `victory_hle` then puts its own in front of them.
pub fn serving() -> bool {
    PLAN.get().is_some_and(|p| p.dlss || p.framegen) || fsr::noting() || FSR_UP_WANTED.load(Acquire)
}

/// Whether DLSS or AMD's PC FSR upscaler takes the title's upscale dispatches.
pub fn upscaling() -> bool {
    PLAN.get().is_some_and(|p| p.dlss) || FSR_UP_WANTED.load(Acquire)
}

/// The host device is made: Streamline is given it (`slSetD3DDevice`), the
/// feature functions are fetched, and, for frame generation, the direct
/// queue is made through Streamline's device proxy. The native queue to use
/// for everything, if it was made here.
pub(crate) fn device_made(device: &ID3D12Device) -> Option<ID3D12CommandQueue> {
    let plan = PLAN.get()?;
    let sl = SL.get()?;
    // SAFETY: the native device.
    let code = unsafe { (sl.set_d3d_device)(device.as_raw()) };
    if code != 0 {
        tracing::warn!(
            "Streamline: slSetD3DDevice failed: {} ({code}); DLSS and frame generation stay off",
            abi::result_name(code)
        );
        return None;
    }
    let function = |feature: u32, name: &CStr| -> Option<*mut c_void> {
        let mut f = std::ptr::null_mut();
        // SAFETY: a NUL-terminated name and an out pointer.
        let code = unsafe { (sl.get_feature_function)(feature, name.as_ptr(), &mut f) };
        if code != 0 || f.is_null() {
            tracing::warn!(
                "Streamline: no {} ({}, {code})",
                name.to_string_lossy(),
                abi::result_name(code)
            );
            return None;
        }
        Some(f)
    };
    macro_rules! f {
        ($feature:expr, $name:literal, $t:ty) => {
            // SAFETY: the function of that name has the header's signature.
            function($feature, $name).map(|f| unsafe { std::mem::transmute::<*mut c_void, $t>(f) })
        };
    }
    let mut functions = Functions::default();
    if plan.dlss {
        functions.dlss_optimal = f!(abi::FEATURE_DLSS, c"slDLSSGetOptimalSettings", abi::SlDlssGetOptimalSettings);
        functions.dlss_set_options = f!(abi::FEATURE_DLSS, c"slDLSSSetOptions", abi::SlDlssSetOptions);
        let ready = functions.dlss_optimal.is_some() && functions.dlss_set_options.is_some();
        log_version(sl, abi::FEATURE_DLSS, "DLSS Super Resolution");
        DLSS_READY.store(ready, Release);
    }
    if plan.dlss_rr {
        functions.dlssd_optimal = f!(abi::FEATURE_DLSS_RR, c"slDLSSDGetOptimalSettings", abi::SlDlssdGetOptimalSettings);
        functions.dlssd_set_options = f!(abi::FEATURE_DLSS_RR, c"slDLSSDSetOptions", abi::SlDlssdSetOptions);
        functions.dlssd_get_state = f!(abi::FEATURE_DLSS_RR, c"slDLSSDGetState", abi::SlDlssdGetState);
        let ready = functions.dlssd_optimal.is_some() && functions.dlssd_set_options.is_some();
        log_version(sl, abi::FEATURE_DLSS_RR, "DLSS Ray Reconstruction");
        DLSS_RR_READY.store(ready, Release);
        crate::rr::refresh_enabled();
    }
    let mut queue = None;
    if plan.framegen {
        functions.dlssg_set_options = f!(abi::FEATURE_DLSS_G, c"slDLSSGSetOptions", abi::SlDlssgSetOptions);
        functions.dlssg_get_state = f!(abi::FEATURE_DLSS_G, c"slDLSSGGetState", abi::SlDlssgGetState);
        functions.reflex_set_options = f!(abi::FEATURE_REFLEX, c"slReflexSetOptions", abi::SlReflexSetOptions);
        functions.reflex_sleep = f!(abi::FEATURE_REFLEX, c"slReflexSleep", abi::SlReflexSleep);
        functions.pcl_set_marker = f!(abi::FEATURE_PCL, c"slPCLSetMarker", abi::SlPclSetMarker);
        log_version(sl, abi::FEATURE_DLSS_G, "DLSS Frame Generation");
        log_version(sl, abi::FEATURE_REFLEX, "Reflex");
        let have = functions.dlssg_set_options.is_some()
            && functions.dlssg_get_state.is_some()
            && functions.reflex_set_options.is_some()
            && functions.pcl_set_marker.is_some();
        if have {
            if let Some(reflex) = functions.reflex_set_options {
                let options = abi::ReflexOptions {
                    base: abi::BaseStructure::new(abi::REFLEX_OPTIONS, 1),
                    mode: abi::REFLEX_LOW_LATENCY,
                    frame_limit_us: 0,
                    use_markers_to_optimize: false,
                    virtual_key: 0,
                    id_thread: 0,
                };
                // SAFETY: filled options.
                let code = unsafe { reflex(&options) };
                REFLEX_ON.store(true, Release);
                tracing::info!(code, result = abi::result_name(code), "Streamline: Reflex low latency on (needed by frame generation)");
            }
            queue = proxied_queue(sl, device);
        }
        FG_READY.store(have && queue.is_some(), Release);
        refresh_fg_camera_wanted();
        if !(have && queue.is_some()) {
            tracing::warn!("DLSS Frame Generation stays off: the device hand-over to Streamline did not complete");
        }
    }
    let _ = FUNCTIONS.set(functions);
    queue
}

fn log_version(sl: &Sl, feature: u32, name: &str) {
    let mut version = abi::FeatureVersion {
        base: abi::BaseStructure::new(abi::FEATURE_VERSION, 1),
        version_sl: abi::Version::default(),
        version_ngx: abi::Version::default(),
    };
    // SAFETY: a structure to fill.
    let code = unsafe { (sl.get_feature_version)(feature, &mut version) };
    if code == 0 {
        tracing::info!(streamline = %version.version_sl, ngx = %version.version_ngx, "Streamline: {name} loaded");
    } else {
        tracing::warn!("Streamline: {name} has no version: {} ({code})", abi::result_name(code));
    }
}

/// The direct queue, made through Streamline's proxy of `device` (frame
/// generation hooks queue creation); the native queue is returned for our
/// use and the proxy kept for the swap chain.
fn proxied_queue(sl: &Sl, device: &ID3D12Device) -> Option<ID3D12CommandQueue> {
    let mut raw = device.as_raw();
    // SAFETY: an owned reference of ours; on success `raw` is a new proxy
    // that holds its own reference to the device.
    let code = unsafe { (sl.upgrade_interface)(&mut raw) };
    if code != 0 || raw.is_null() || raw == device.as_raw() {
        tracing::warn!("Streamline: the device was not upgraded: {} ({code})", abi::result_name(code));
        return None;
    }
    // SAFETY: the proxy's one reference, now ours.
    let proxy_device = unsafe { ID3D12Device::from_raw(raw) };
    let desc = D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() };
    // SAFETY: plain queue creation through the proxy.
    let proxy_queue: ID3D12CommandQueue = match unsafe { proxy_device.CreateCommandQueue(&desc) } {
        Ok(q) => q,
        Err(e) => {
            tracing::warn!(error = %e, "Streamline: no queue from the device proxy");
            return None;
        }
    };
    let mut native = std::ptr::null_mut();
    // SAFETY: a proxy queue; the native one comes back with a reference.
    let code = unsafe { (sl.get_native_interface)(proxy_queue.as_raw(), &mut native) };
    if code != 0 || native.is_null() {
        tracing::warn!("Streamline: no native queue behind the proxy: {} ({code})", abi::result_name(code));
        return None;
    }
    // SAFETY: the reference slGetNativeInterface added.
    let native = unsafe { ID3D12CommandQueue::from_raw(native) };
    tracing::info!("Streamline: the direct queue was made through the device proxy (frame generation)");
    let _ = PROXIES.set(Proxies { _device: proxy_device, queue: proxy_queue });
    Some(native)
}

/// For frame generation: Streamline's proxy of `factory` and the queue
/// proxy to make the swap chain with; `None` to make it as before.
pub(crate) fn swap_chain_factory(factory: &IDXGIFactory2) -> Option<(IDXGIFactory2, ID3D12CommandQueue)> {
    if !FG_READY.load(Acquire) {
        return None;
    }
    let sl = SL.get()?;
    let queue = PROXIES.get()?.queue.clone();
    let mut raw = factory.as_raw();
    // SAFETY: as for the device: a new proxy with its own reference.
    let code = unsafe { (sl.upgrade_interface)(&mut raw) };
    if code != 0 || raw.is_null() || raw == factory.as_raw() {
        tracing::warn!("Streamline: the DXGI factory was not upgraded: {} ({code})", abi::result_name(code));
        FG_READY.store(false, Release);
        refresh_fg_camera_wanted();
        return None;
    }
    // SAFETY: the proxy's reference, now ours.
    let proxy = unsafe { IDXGIFactory2::from_raw(raw) };
    Some((proxy, queue))
}

/// The swap chain was made through the proxy (or not, after all: then
/// frame generation stays off).
pub(crate) fn swap_chain_made(proxied: bool, error: Option<&windows::core::Error>) {
    SWAP_CHAIN_PROXIED.store(proxied, Release);
    HUDLESS_WANTED.store(proxied && FG_READY.load(Acquire) && PLAN.get().is_some_and(|p| p.asked.hudless), Release);
    if proxied {
        tracing::info!("Streamline: our swap chain is Streamline's proxy; DLSS Frame Generation can run on its presents");
    } else {
        FG_READY.store(false, Release);
        refresh_fg_camera_wanted();
        tracing::warn!(
            error = error.map(|e| e.to_string()).unwrap_or_default(),
            "Streamline: the swap chain could not be made through the proxy; made as before, frame generation off"
        );
    }
}

/// `VICTORY_STREAMLINE_PRESENT=1`, DLSS without frame generation: Streamline's
/// proxy of `swap_chain`, whose Present, ResizeBuffers and GetBuffer run
/// Streamline's hooks first (its common plugin frees what it retired and
/// keeps its video memory budget at each present; without it, it logs
/// "presentCommon() was not observed" after 60 upscalings and frees nothing
/// it retired). `swap_chain` itself if the switch is off, frame generation
/// owns the swap chain, or the upgrade fails.
pub(crate) fn present_hooked(swap_chain: IDXGISwapChain3) -> IDXGISwapChain3 {
    let (Some(plan), Some(sl)) = (PLAN.get(), SL.get()) else { return swap_chain };
    if !plan.asked.present_hook || !plan.dlss || !DLSS_READY.load(Acquire) || SWAP_CHAIN_PROXIED.load(Acquire) {
        return swap_chain;
    }
    let mut raw = swap_chain.as_raw();
    // SAFETY: an owned reference of ours; on success `raw` is a new proxy
    // that holds its own reference to the swap chain.
    let code = unsafe { (sl.upgrade_interface)(&mut raw) };
    if code != 0 || raw.is_null() || raw == swap_chain.as_raw() {
        tracing::warn!(
            "Streamline: the swap chain was not upgraded: {} ({code}); presents stay unseen by Streamline",
            abi::result_name(code)
        );
        return swap_chain;
    }
    tracing::info!("Streamline: our swap chain is Streamline's proxy of it (VICTORY_STREAMLINE_PRESENT=1): it sees every present");
    PRESENT_HOOKED.store(true, Release);
    // SAFETY: the proxy's one reference, now ours; it implements the swap
    // chain interfaces up to IDXGISwapChain4 and holds the swap chain.
    unsafe { IDXGISwapChain3::from_raw(raw) }
}

fn frame_token(sl: &Sl, index: u32) -> Option<*mut abi::FrameToken> {
    let mut token = std::ptr::null_mut();
    // SAFETY: an out pointer and an index.
    let code = unsafe { (sl.get_new_frame_token)(&mut token, &index) };
    (code == 0 && !token.is_null()).then_some(token)
}

/// The upscaling `up` asked for on the title's thread: DLSS (or AMD's PC FSR
/// upscaler) records it at this place of the title's list instead (or, with
/// frame generation alone, its inputs are noted there for the present); the
/// title's own runs otherwise.
pub fn upscale(up: &Upscale) -> Taken {
    let plan = PLAN.get();
    let dlss = plan.is_some_and(|p| p.dlss) && DLSS_READY.load(Acquire);
    // AMD's PC upscaler where DLSS does not take it (`VICTORY_FSR_UPSCALE`).
    let fsr_up = !dlss && fsr_upscaling();
    // FSR asked for and checked at the start, but it did not start with the device: a plain
    // stretch fills the output the title's image is set up for ([`stretch`]).
    let stretch_up = !dlss && !fsr_up && FSR_UP_WANTED.load(Acquire);
    let native_fg = plan.is_some_and(|p| p.framegen) && FG_READY.load(Acquire);
    // (FSR 3 frame generation reads the same inputs at the present.)
    let framegen = native_fg || fsr::noting();
    if !dlss && !fsr_up && !stretch_up && !framegen {
        return Taken::No(if plan.is_none() {
            "Streamline is not loaded"
        } else {
            "Streamline has no device yet, or its features did not start"
        });
    }
    if [COLOUR, DEPTH, MOTION, OUTPUT].iter().any(|&i| up.resources[i].0.is_null()) {
        return Taken::No("a required texture (colour, depth, motion vectors, output) is missing");
    }
    if up.camera.render.contains(&0) || up.camera.output.contains(&0) {
        return Taken::No("an empty render or output size");
    }
    if (dlss || fsr_up) && let Err(why) = validate(up) {
        return Taken::No(why);
    }
    let id = NEXT_ID.fetch_add(1, Relaxed) + 1;
    let snapshot = native_fg && dlss && fg_snapshots_enabled();
    let up = *up;
    let asked = crate::list::external(
        up.list,
        Box::new(move |host| {
            if up.camera.reset {
                crate::rr::reset_guides(Some(crate::frame::current() + 1));
            }
            if framegen && !snapshot {
                note(host, &up, id, false);
            }
            if fsr_up {
                return fsr_evaluate(host, &up, id);
            }
            if stretch_up {
                return stretch_evaluate(host, &up);
            }
            let evaluated = dlss && evaluate(host, &up, id);
            if snapshot && evaluated {
                note(host, &up, id, true);
            }
            evaluated
        }),
    );
    if !asked {
        return Taken::No("the title's list records nowhere (no host list)");
    }
    if dlss || fsr_up || stretch_up { Taken::Dlss } else { Taken::Noted }
}

/// The title's own upscaling ran for this reason.
pub fn forwarded() {
    FORWARDED.fetch_add(1, Relaxed);
}

/// What an upscaling's textures must be for DLSS, checked on the title's
/// thread (the title's own runs if not): host textures, in states they can
/// be in.
fn validate(up: &Upscale) -> Result<(), &'static str> {
    for (i, &(resource, state)) in up.resources.iter().enumerate() {
        if resource.is_null() || i == 5 {
            continue;
        }
        if !crate::resource::is_resource(resource) {
            return Err("a texture of the upscaling is no resource of ours");
        }
        let Some(copy) = crate::resource::host_copy(resource) else {
            return Err("a texture of the upscaling has no host copy (a buffer?)");
        };
        let wanted = if i == OUTPUT { plan::output_state(state) } else { plan::input_state(state) };
        if crate::host::legal_state(&copy.texture, wanted) != wanted {
            return Err(if i == OUTPUT {
                "the output cannot be written by a shader (no unordered access)"
            } else {
                "an input cannot be read by a shader"
            });
        }
    }
    Ok(())
}

/// Frame generation: what the present after this list's submission tags,
/// noted on the host list ([`submitted`] then makes it the latest).
fn note(host: &crate::host::HostList, up: &Upscale, id: u64, snapshot: bool) {
    let (Some(depth), Some(motion)) =
        (crate::resource::host_copy(up.resources[DEPTH].0), crate::resource::host_copy(up.resources[MOTION].0))
    else {
        return;
    };
    let (depth, motion) = if snapshot {
        let Some(copy) = snapshot_fg_inputs(host, up, [&depth.texture, &motion.texture]) else {
            return;
        };
        (Source::Snapshot(copy.clone(), 0), Source::Snapshot(copy, 1))
    } else {
        (Source::Host(depth), Source::Host(motion))
    };
    let view = (!slfg_no_camera()).then(crate::rr::latest_view).flatten();
    let mut pending = pending();
    pending.retain(|n| id.saturating_sub(n.id) < 16);
    pending.push(Noted { id, depth, motion, camera: up.camera, view, frame_ms: up.frame_ms });
    drop(pending);
    host.mark_upscale(id);
}

/// `VICTORY_FRAMEGEN_SNAPSHOT=1`: copy depth and motion immediately after DLSS
/// evaluates so later passes in the frame cannot overwrite them before Present.
fn fg_snapshots_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("VICTORY_FRAMEGEN_SNAPSHOT").is_ok_and(|v| v.trim() == "1"))
}

/// Depth and motion as DLSS saw them, before another title pass can reuse the textures.
pub(crate) struct FgSnapshot {
    descriptions: [D3D12_RESOURCE_DESC; 2],
    textures: [ID3D12Resource; 2],
    retire_after: AtomicU64,
}

// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for FgSnapshot {}
// SAFETY: as above.
unsafe impl Sync for FgSnapshot {}

static FG_SNAPSHOT_FENCE: OnceLock<ID3D12Fence> = OnceLock::new();
static FG_SNAPSHOT_NEXT_PRESENT: AtomicU64 = AtomicU64::new(0);
static FG_SNAPSHOT_SIGNALLED: AtomicU64 = AtomicU64::new(0);

fn snapshot_presented(snapshot: Option<&FgSnapshot>) {
    // The presenter serializes these calls. One successful signal covers
    // every earlier read on the same queue, including after a failed signal.
    if let Some(snapshot) = snapshot {
        let value = FG_SNAPSHOT_NEXT_PRESENT.fetch_add(1, Relaxed) + 1;
        snapshot.retire_after.store(value, Release);
    }
    let value = FG_SNAPSHOT_NEXT_PRESENT.load(Relaxed);
    if value == FG_SNAPSHOT_SIGNALLED.load(Relaxed) {
        return;
    }
    let Some(host) = crate::host::host() else { return };
    let fence = FG_SNAPSHOT_FENCE.get().or_else(|| {
        // SAFETY: the host device is live.
        let fence = unsafe { host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.ok()?;
        let _ = FG_SNAPSHOT_FENCE.set(fence);
        FG_SNAPSHOT_FENCE.get()
    });
    // DLSS-G blocks this queue until it finishes reading the tagged inputs.
    // SAFETY: the queue and fence are live and this is after Present.
    if fence.is_some_and(|fence| unsafe { host.queue().Signal(fence, value) }.is_ok()) {
        FG_SNAPSHOT_SIGNALLED.store(value, Relaxed);
    } else {
        once!(warn, "DLSS Frame Generation: could not signal the input snapshot fence");
    }
}

fn snapshot_fg_inputs(
    list: &crate::host::HostList,
    up: &Upscale,
    sources: [&ID3D12Resource; 2],
) -> Option<Arc<FgSnapshot>> {
    let device = &crate::host::host()?.device;
    let snapshot = fg_snapshot(device, sources)?;
    for (index, input) in [DEPTH, MOTION].into_iter().enumerate() {
        let (resource, state) = up.resources[input];
        crate::list::ensure_state(list, resource, D3D12_RESOURCE_STATE_COPY_SOURCE.0 as u32);
        // SAFETY: the source is in COPY_SOURCE and the matching snapshot is in COPY_DEST.
        unsafe { list.list.CopyResource(&snapshot.textures[index], sources[index]) };
        crate::list::ensure_state(list, resource, plan::input_state(state));
    }
    // Keep the snapshot textures alive until this recording is reset (Phase 2 can also
    // call `list.keep_fg_snapshot(snapshot.clone())` to hold the `Arc` directly).
    list.keep(&snapshot.textures[0]);
    list.keep(&snapshot.textures[1]);
    Some(snapshot)
}

fn fg_snapshot(device: &ID3D12Device, sources: [&ID3D12Resource; 2]) -> Option<Arc<FgSnapshot>> {
    static POOL: Mutex<Vec<Arc<FgSnapshot>>> = Mutex::new(Vec::new());
    const MAX_SNAPSHOTS: usize = 12;
    // SAFETY: both resources are live.
    let descriptions = sources.map(|source| unsafe { source.GetDesc() });
    if descriptions.iter().any(|d| {
        d.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
            || d.DepthOrArraySize != 1
            || d.MipLevels != 1
            || d.SampleDesc.Count != 1
    }) {
        once!(warn, ?descriptions, "DLSS Frame Generation: cannot snapshot these depth and motion textures");
        return None;
    }
    let finished = FG_SNAPSHOT_FENCE.get().map_or(0, |fence| {
        // SAFETY: the fence is live.
        unsafe { fence.GetCompletedValue() }
    });
    let mut pool = lock(&POOL);
    if let Some(free) = pool
        .iter()
        .find(|s| Arc::strong_count(s) == 1 && s.descriptions == descriptions && s.retire_after.load(Acquire) <= finished)
    {
        return Some(free.clone());
    }
    // The queue orders writes to reused textures behind frame generation.
    // Releasing a texture when its description changes also needs GPU completion.
    pool.retain(|s| Arc::strong_count(s) > 1 || s.descriptions == descriptions || s.retire_after.load(Acquire) > finished);
    if pool.len() >= MAX_SNAPSHOTS {
        once!(warn, "DLSS Frame Generation: all input snapshots are in flight");
        return None;
    }
    let make = |d: D3D12_RESOURCE_DESC| {
        texture(
            device,
            [d.Width as u32, d.Height],
            d.Format,
            d.Flags & D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL,
            COPY_DEST,
        )
    };
    let (depth, motion) = match (make(descriptions[0]), make(descriptions[1])) {
        (Ok(depth), Ok(motion)) => (depth, motion),
        (Err(error), _) | (_, Err(error)) => {
            once!(warn, %error, "DLSS Frame Generation: could not allocate an input snapshot");
            return None;
        }
    };
    let snapshot = Arc::new(FgSnapshot { descriptions, textures: [depth, motion], retire_after: AtomicU64::new(0) });
    pool.push(snapshot.clone());
    once!(info, "DLSS Frame Generation: using snapshots of depth and motion from the upscaling pass");
    Some(snapshot)
}

/// The inputs of an upscaling for frame generation.
struct Noted {
    id: u64,
    depth: Source,
    motion: Source,
    camera: plan::Camera,
    view: Option<crate::rr::View>,
    frame_ms: f32,
}

/// What FSR 3 frame generation reads at a present ([`fresh_inputs`]): depth
/// and motion vectors with the D3D12 states they are in then.
#[allow(dead_code)] // Phase 2 wires fsr::before_present
pub(crate) struct Inputs {
    pub(crate) depth: (ID3D12Resource, u32),
    pub(crate) motion: (ID3D12Resource, u32),
    pub(crate) camera: plan::Camera,
    pub(crate) frame_ms: f32,
}

/// The latest upscaling submitted since the last present that took one, if
/// any (and from now on the last taken).
#[allow(dead_code)] // Phase 2 wires fsr::before_present
pub(crate) fn fresh_inputs() -> Option<Inputs> {
    let latest = SUBMITTED.lock().unwrap_or_else(|e| e.into_inner());
    let n = latest.as_ref().filter(|n| n.id > PRESENTED_ID.load(Relaxed))?;
    PRESENTED_ID.store(n.id, Relaxed);
    Some(Inputs { depth: n.depth.current(), motion: n.motion.current(), camera: n.camera, frame_ms: n.frame_ms })
}

/// A texture frame generation reads at the present, and the state it is in
/// then: a title texture's host copy (in the state the lists submitted so
/// far left it in), a snapshot copied right after DLSS, or one of the
/// check's ([`check`]) in a fixed state.
#[derive(Clone)]
enum Source {
    Host(Arc<crate::resource::HostTexture>),
    Snapshot(Arc<FgSnapshot>, usize),
    Fixed(ID3D12Resource, u32),
}

impl Source {
    #[allow(dead_code)] // Phase 2 wires fsr::before_present (and unit tests)
    fn current(&self) -> (ID3D12Resource, u32) {
        match self {
            Source::Host(t) => (t.texture.clone(), t.state.load(Relaxed)),
            Source::Snapshot(s, index) => (s.textures[*index].clone(), COPY_DEST),
            Source::Fixed(t, state) => (t.clone(), *state),
        }
    }

    fn tagged(&self) -> abi::Resource {
        match self {
            Source::Host(t) => abi::Resource::texture(t.texture.as_raw(), t.state.load(Relaxed)),
            Source::Snapshot(s, index) => abi::Resource::texture(s.textures[*index].as_raw(), COPY_DEST),
            Source::Fixed(t, state) => abi::Resource::texture(t.as_raw(), *state),
        }
    }
}

// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for Source {}

static PENDING: Mutex<Vec<Noted>> = Mutex::new(Vec::new());
/// The latest upscaling submitted, and the one the last present tagged.
static SUBMITTED: Mutex<Option<Noted>> = Mutex::new(None);
static PRESENTED_ID: AtomicU64 = AtomicU64::new(0);

fn pending() -> std::sync::MutexGuard<'static, Vec<Noted>> {
    PENDING.lock().unwrap_or_else(|e| e.into_inner())
}

fn take_pending(id: u64) -> Option<Noted> {
    if id == 0 {
        return None;
    }
    let mut pending = pending();
    let at = pending.iter().position(|n| n.id == id)?;
    Some(pending.swap_remove(at))
}

/// Releases a pending frame-generation note for a recording that was reset or dropped without submission.
#[allow(dead_code)] // Phase 2 wires HostList reset/drop
pub(crate) fn discard_pending(id: u64) {
    let _ = take_pending(id);
}

/// A host list that recorded upscaling `id` is submitted (in submission
/// order, before the present that follows it).
pub(crate) fn submitted(id: u64) {
    if let Some(noted) = take_pending(id) {
        let mut latest = SUBMITTED.lock().unwrap_or_else(|e| e.into_inner());
        if latest.as_ref().is_none_or(|l| l.id < noted.id) {
            *latest = Some(noted);
        }
    }
}

/// DLSS in place of the title's upscaling, recorded into `host` (where the
/// title's list is now). Whether it recorded anything.
fn evaluate(host: &crate::host::HostList, up: &Upscale, id: u64) -> bool {
    let Some(plan) = PLAN.get() else { return false };
    let camera = up.camera;
    let fail = |why: &str| {
        FAILED.fetch_add(1, Relaxed);
        tracing::warn!(id, "DLSS: the upscaling was not recorded: {why} (the output keeps what it had)");
        false
    };
    // The inputs as a compute shader's would be (aliased views, uploads of
    // title-written textures, depth twins), then in the states DLSS is told.
    let used = |i: usize| {
        !up.resources[i].0.is_null()
            && (i != REACTIVE || plan.asked.reactive)
            && (i != EXPOSURE || camera.flags & plan::FFX_AUTO_EXPOSURE == 0)
    };
    let mut textures: Textures = Default::default();
    for i in [COLOUR, DEPTH, MOTION, EXPOSURE, REACTIVE, OUTPUT] {
        if !used(i) {
            continue;
        }
        let (resource, state) = up.resources[i];
        if i != OUTPUT && crate::external::prepare_input(host, resource).is_none() {
            return fail("an input could not be prepared");
        }
        let wanted = if i == OUTPUT { plan::output_state(state) } else { plan::input_state(state) };
        let Some((texture, legal)) = crate::external::host_texture(host, resource, wanted) else {
            return fail("a texture has no host copy");
        };
        if legal != wanted {
            return fail("a texture cannot be in the state DLSS needs");
        }
        textures[i] = Some((texture, legal));
    }
    note_dispatch_sizes(camera.render, camera.output);
    crate::mip_bias::set_scale(Some(
        camera.render[0] as f32 / camera.output[0].max(1) as f32,
    ));
    let hdr = camera.flags & plan::FFX_HIGH_DYNAMIC_RANGE != 0;
    let sharpen_target = textures[OUTPUT]
        .as_ref()
        .and_then(|(out, _)| crate::sharpen::prepare_dlss_target(out, hdr));
    let title_output = if let Some((ref src, ..)) = sharpen_target {
        let prev = textures[OUTPUT].replace((src.clone(), D3D12_RESOURCE_STATE_UNORDERED_ACCESS.0 as u32));
        prev.map(|(t, _)| t)
    } else {
        None
    };
    if camera.reset {
        crate::rr::reset_guides(Some(crate::frame::current() + 1));
    }
    let rr_recorded = if crate::rr::ready() {
        if let Some(guides) = crate::rr::capture_frame(
            host,
            camera.render,
            camera.flags,
            textures[COLOUR].as_ref().map(|(t, _)| t),
        ) {
            match record_rr(host.list.as_raw(), &textures, &guides, &camera, up.pre_exposure, id) {
                Ok(recorded) => {
                    crate::rr::eval_succeeded();
                    crate::rr::took(true);
                    Some(recorded)
                }
                Err((code, why)) => {
                    crate::rr::eval_failed(code);
                    once!(
                        warn,
                        code,
                        %why,
                        "DLSS Ray Reconstruction: evaluation failed; falling back to Super Resolution"
                    );
                    None
                }
            }
        } else {
            None
        }
    } else {
        release_rr_if_allocated();
        crate::rr::release_guides();
        None
    };
    let recorded = match rr_recorded {
        Some(recorded) => recorded,
        None => match record(
            host.list.as_raw(),
            &textures,
            &camera,
            up.pre_exposure,
            id,
            crate::rr::switching(false),
        ) {
            Ok(recorded) => {
                if crate::rr::asked() {
                    crate::rr::took(false);
                }
                recorded
            }
            Err(why) => return fail(&why),
        },
    };
    if let (Some((src, strength, mode)), Some(dst)) = (sharpen_target, title_output) {
        crate::sharpen::record_from(host, &src, &dst, hdr, strength, mode);
    }
    crate::external::output_written(up.resources[OUTPUT].0);
    EVALUATED.fetch_add(1, Relaxed);
    let all = EVALUATED_ALL.fetch_add(1, Relaxed) + 1;
    if all == 1 || recorded.changed {
        tracing::info!(
            render = ?camera.render,
            output = ?camera.output,
            mode = plan::sl_mode_name(recorded.mode),
            asked = plan.asked.mode.name(),
            preset = plan.asked.preset,
            optimal = ?recorded.optimal,
            hdr = camera.flags & plan::FFX_HIGH_DYNAMIC_RANGE != 0,
            depth_inverted = camera.depth_inverted(),
            auto_exposure = textures[EXPOSURE].is_none(),
            reactive = textures[REACTIVE].is_some(),
            display_motion_vectors = camera.display_motion_vectors(),
            jitter = ?recorded.jitter,
            mvec_scale = ?recorded.mvec_scale,
            near = camera.near,
            far = camera.far,
            fov = camera.fov_y,
            formats = ?formats(&textures),
            evaluations = all,
            "DLSS: upscaling recorded in place of the title's FidelityFX"
        );
    }
    true
}

/// The upscaling `up` by AMD's PC upscaler, recorded at its place of `host` in place of the title's
/// FidelityFX: the textures prepared as for DLSS. (VIctibard, game6coder.)
fn fsr_evaluate(host: &crate::host::HostList, up: &Upscale, id: u64) -> bool {
    let camera = up.camera;
    let fail = |why: &str| {
        FAILED.fetch_add(1, Relaxed);
        tracing::warn!(id, "FSR upscaling: the upscaling was not recorded: {why} (the output keeps what it had)");
        false
    };
    let auto_exposure =
        camera.flags & plan::FFX_AUTO_EXPOSURE != 0 && !fsr_upscale::without_auto_exposure();
    let used = |i: usize| !up.resources[i].0.is_null() && (i != EXPOSURE || !auto_exposure);
    let mut textures: Textures = Default::default();
    for i in [COLOUR, DEPTH, MOTION, EXPOSURE, REACTIVE, 5, OUTPUT] {
        if !used(i) {
            continue;
        }
        let (resource, state) = up.resources[i];
        // The transparency mask (slot 5) is optional for FSR: one that is no texture of ours, or
        // cannot be made ready, is left out rather than the upscaling failing on it every frame.
        let optional = i == 5 && !crate::resource::is_resource(resource);
        if optional {
            continue;
        }
        if i != OUTPUT && crate::external::prepare_input(host, resource).is_none() {
            if i == 5 {
                continue;
            }
            return fail("an input could not be prepared");
        }
        let wanted = if i == OUTPUT { plan::output_state(state) } else { plan::input_state(state) };
        let Some((texture, legal)) = crate::external::host_texture(host, resource, wanted) else {
            if i == 5 {
                continue;
            }
            return fail("a texture has no host copy");
        };
        if legal != wanted {
            if i == 5 {
                continue;
            }
            return fail("a texture cannot be in the state FSR needs");
        }
        textures[i] = Some((texture, legal));
    }
    note_dispatch_sizes(camera.render, camera.output);
    crate::mip_bias::set_scale(Some(
        camera.render[0] as f32 / camera.output[0].max(1) as f32,
    ));
    if let Err(why) = fsr_upscale::record(&host.list, &textures, up.context, &camera, up.pre_exposure, up.frame_ms) {
        return fail(&why);
    }
    crate::external::output_written(up.resources[OUTPUT].0);
    EVALUATED.fetch_add(1, Relaxed);
    let all = EVALUATED_ALL.fetch_add(1, Relaxed) + 1;
    if all == 1 {
        tracing::info!(
            render = ?camera.render,
            output = ?camera.output,
            flags = format_args!("{:#x}", camera.flags),
            jitter = ?camera.jitter,
            mvec_scale = ?camera.motion_scale,
            "FSR upscaling: the first upscaling recorded in place of the title's FidelityFX"
        );
    }
    true
}

/// The plain stretch of `up`'s colour over its output ([`stretch`]), in AMD's upscaler's place.
fn stretch_evaluate(host: &crate::host::HostList, up: &Upscale) -> bool {
    let fail = |why: &str| {
        once!(warn, "FSR fallback: the plain stretch was not recorded: {why} (the output keeps what it had)");
        false
    };
    let (colour, _) = up.resources[COLOUR];
    let (output, output_state) = up.resources[OUTPUT];
    if crate::external::prepare_input(host, colour).is_none() {
        return fail("the scene could not be prepared");
    }
    // Read by a compute shader: the scene where non-pixel shaders read it (and pixel ones, as the
    // title's later uses may expect), the output in unordered access.
    let (Some((scene, readable)), Some((target, legal))) = (
        crate::external::host_texture(host, colour, 0xc0),
        crate::external::host_texture(host, output, plan::output_state(output_state)),
    ) else {
        return fail("a texture has no host copy");
    };
    if readable & 0x40 == 0 {
        return fail("the scene cannot be read by a compute shader");
    }
    if legal != 0x8 {
        return fail("the output cannot be in unordered access");
    }
    if let Err(why) = stretch::record(&host.list, &scene, &target, up.camera.render, up.camera.output) {
        return fail(why);
    }
    crate::external::output_written(output);
    true
}

/// Colour, depth, motion vectors, exposure, reactive mask, (transparency),
/// output: the host textures DLSS is given and the states they are in.
type Textures = [Option<(ID3D12Resource, u32)>; 7];

fn formats(textures: &Textures) -> Vec<i32> {
    textures
        .iter()
        .flatten()
        .map(|(t, _)| {
            // SAFETY: a live texture.
            unsafe { t.GetDesc() }.Format.0
        })
        .collect()
}

/// What [`record`] recorded.
struct Recorded {
    mode: u32,
    optimal: Option<[u32; 2]>,
    /// Another mode or size than the last time.
    changed: bool,
    jitter: [f32; 2],
    mvec_scale: [f32; 2],
}

/// Right-handed perspective projection matching `rr::View` (camera looks down
/// `-back`, row-vector convention).
fn view_to_clip_rh(
    planes: [f32; 2],
    fov: f32,
    aspect: f32,
    depth_inverted: bool,
) -> Option<abi::Float4x4> {
    let near = planes[0].min(planes[1]);
    let far = planes[0].max(planes[1]);
    if !(near > 0.0
        && far > near
        && far.is_finite()
        && fov > 0.01
        && fov < 3.1
        && aspect > 0.1
        && aspect < 10.0)
    {
        return None;
    }
    let sx = 1.0 / ((fov / 2.0).tan() * aspect);
    let sy = 1.0 / (fov / 2.0).tan();
    let (a, b) = if depth_inverted {
        (near / (far - near), near * far / (far - near))
    } else {
        (far / (near - far), near * far / (near - far))
    };
    Some([
        [sx, 0.0, 0.0, 0.0],
        [0.0, sy, 0.0, 0.0],
        [0.0, 0.0, a, -1.0],
        [0.0, 0.0, b, 0.0],
    ])
}

/// Sanitizes title pre-exposure so a NaN, infinity, zero, or negative value
/// cannot blank DLSS output.
fn sanitize_pre_exposure(pre_exposure: f32) -> f32 {
    if pre_exposure.is_finite() && pre_exposure > 0.0 {
        pre_exposure
    } else {
        1.0
    }
}

/// Releases DLSS Ray Reconstruction resources if allocated while RR is no
/// longer ready.
fn release_rr_if_allocated() {
    let Some(sl) = SL.get() else { return };
    let mut calls = calls();
    if !calls.rr_allocated {
        return;
    }
    let viewport = abi::ViewportHandle::new(VIEWPORT_DLSS_RR);
    // SAFETY: our RR viewport; releasing resources after RR was turned off.
    let _ = unsafe { (sl.free_resources)(abi::FEATURE_DLSS_RR, &viewport) };
    calls.rr_allocated = false;
    calls.last_rr = None;
}

/// DLSS Ray Reconstruction evaluation (`FEATURE_DLSS_RR`) recorded into `list`
/// using converted G-buffer guides from `crate::rr`.
fn record_rr(
    list: *mut c_void,
    textures: &Textures,
    guides: &crate::rr::Guides,
    camera: &plan::Camera,
    pre_exposure: f32,
    id: u64,
) -> Result<Recorded, (i32, String)> {
    let (Some(plan), Some(sl), Some(functions)) = (PLAN.get(), SL.get(), FUNCTIONS.get()) else {
        return Err((-1, "Streamline is not ready".into()));
    };
    let (Some(optimal_of), Some(set_options)) = (functions.dlssd_optimal, functions.dlssd_set_options) else {
        return Err((-1, "no DLSS-RR functions".into()));
    };
    let began = plan.framegen.then(std::time::Instant::now);
    let mut calls = calls();
    if let Some(began) = began {
        spent(T_UPSCALE_LOCK, began);
    }
    let output = camera.output;
    let rr_preset = crate::rr::preset();
    let optimal = |calls: &mut Calls, mode: u32| -> Option<[u32; 2]> {
        if let Some(&(_, _, size)) = calls.optimal_rr.iter().find(|(o, m, _)| *o == output && *m == mode) {
            return size;
        }
        let options = abi::DlssdOptions::new(mode, output, rr_preset, guides.packed);
        let mut settings = abi::DlssdOptimalSettings::default();
        // SAFETY: filled options and a structure to fill.
        let code = unsafe { optimal_of(&options, &mut settings) };
        let size = (code == 0 && settings.optimal_render_width > 0)
            .then_some([settings.optimal_render_width, settings.optimal_render_height]);
        calls.optimal_rr.push((output, mode, size));
        size
    };
    let sizes: Vec<(u32, Option<[u32; 2]>)> =
        plan::MODES.iter().map(|&m| (m, optimal(&mut calls, m))).collect();
    let optimal_of_mode = |m: u32| sizes.iter().find(|s| s.0 == m).and_then(|s| s.1);
    let mode = plan::pick_mode_by(camera.render, output, &optimal_of_mode)
        .or_else(|| plan::pick_mode(camera.render, output, |_| None))
        .ok_or_else(|| {
            (-1, format!("no DLSS-RR mode takes a {:?} render for a {output:?} output", camera.render))
        })?;
    let sl_mode = if mode == abi::DLSS_ULTRA_QUALITY {
        abi::DLSS_MAX_QUALITY
    } else {
        mode
    };
    let hdr = camera.flags & plan::FFX_HIGH_DYNAMIC_RANGE != 0;
    let auto_exposure = textures[EXPOSURE].is_none();
    let pre_exposure = sanitize_pre_exposure(pre_exposure);
    let mut options = abi::DlssdOptions::new(sl_mode, output, rr_preset, guides.packed);
    options.color_buffers_hdr = abi::boolean(hdr);
    options.pre_exposure = pre_exposure;
    if let Some(view) = guides.view {
        options.world_to_camera_view = view.world_to_view;
        options.camera_view_to_world = view.view_to_world;
    }
    let viewport = abi::ViewportHandle::new(VIEWPORT_DLSS_RR);
    // SAFETY: filled options for our RR viewport.
    let code = unsafe { set_options(&viewport, &options) };
    if code != 0 {
        return Err((code, format!("slDLSSDSetOptions: {} ({code})", abi::result_name(code))));
    }
    let changed = calls.last_rr != Some((mode, camera.render, output, guides.packed));
    calls.last_rr = Some((mode, camera.render, output, guides.packed));
    let token = frame_token(sl, id as u32).ok_or((-1, "no frame token".into()))?;
    let ordered = camera.planes_in_order();
    let mut constants = ordered.constants(plan.asked.jitter, plan.asked.mvec);
    constants.reset = abi::boolean(camera.reset || crate::rr::switching(true));
    if let Some(view) = guides.view {
        let aspect = camera.render[0].max(1) as f32 / camera.render[1].max(1) as f32;
        if let Some(proj) =
            view_to_clip_rh([ordered.near, ordered.far], ordered.fov_y, aspect, ordered.depth_inverted())
        {
            constants.camera_view_to_clip = proj;
            constants.clip_to_camera_view = plan::invert(&proj).unwrap_or(plan::IDENTITY);
        }
        let v2w = view.view_to_world;
        constants.camera_right = [v2w[0][0], v2w[0][1], v2w[0][2]];
        constants.camera_up = [v2w[1][0], v2w[1][1], v2w[1][2]];
        constants.camera_fwd = [-v2w[2][0], -v2w[2][1], -v2w[2][2]];
        constants.camera_pos = [v2w[3][0], v2w[3][1], v2w[3][2]];
    }
    // SAFETY: constants for this frame and RR viewport.
    let code = unsafe { (sl.set_constants)(&constants, token, &viewport) };
    if code != 0 {
        return Err((code, format!("slSetConstants (RR): {} ({code})", abi::result_name(code))));
    }
    if constants.jitter_offset != [0.0, 0.0] {
        JITTERED.fetch_add(1, Relaxed);
    }
    let mut resources: Vec<(abi::Resource, u32, [u32; 2])> = Vec::with_capacity(14);
    for &(i, kind, size) in &[
        (COLOUR, abi::BUFFER_SCALING_INPUT_COLOR, camera.render),
        (DEPTH, abi::BUFFER_DEPTH, camera.render),
        (MOTION, abi::BUFFER_MOTION_VECTORS, camera.motion_size()),
        (EXPOSURE, abi::BUFFER_EXPOSURE, [1, 1]),
        (OUTPUT, abi::BUFFER_SCALING_OUTPUT_COLOR, output),
    ] {
        if let Some((t, state)) = &textures[i] {
            resources.push((abi::Resource::texture(t.as_raw(), *state), kind, size));
        }
    }
    // Prefer title reactive mask when provided, else converted RR reactive bias mask.
    if let Some((t, state)) = &textures[REACTIVE] {
        resources.push((
            abi::Resource::texture(t.as_raw(), *state),
            abi::BUFFER_BIAS_CURRENT_COLOR_HINT,
            camera.render,
        ));
    } else if let Some((t, state)) = &guides.reactive {
        resources.push((
            abi::Resource::texture(t.as_raw(), *state),
            abi::BUFFER_BIAS_CURRENT_COLOR_HINT,
            camera.render,
        ));
    }
    resources.push((
        abi::Resource::texture(guides.albedo.0.as_raw(), guides.albedo.1),
        abi::BUFFER_ALBEDO,
        camera.render,
    ));
    resources.push((
        abi::Resource::texture(guides.specular.0.as_raw(), guides.specular.1),
        abi::BUFFER_SPECULAR_ALBEDO,
        camera.render,
    ));
    if guides.packed {
        resources.push((
            abi::Resource::texture(guides.normals.0.as_raw(), guides.normals.1),
            abi::BUFFER_NORMAL_ROUGHNESS,
            camera.render,
        ));
    } else {
        resources.push((
            abi::Resource::texture(guides.normals.0.as_raw(), guides.normals.1),
            abi::BUFFER_NORMALS,
            camera.render,
        ));
        if let Some((t, state)) = &guides.roughness {
            resources.push((
                abi::Resource::texture(t.as_raw(), *state),
                abi::BUFFER_ROUGHNESS,
                camera.render,
            ));
        }
    }
    if let Some((t, state)) = &guides.hit {
        resources.push((
            abi::Resource::texture(t.as_raw(), *state),
            abi::BUFFER_SPECULAR_HIT_DISTANCE,
            camera.render,
        ));
    }
    if let Some((t, state)) = &guides.specular_mv {
        resources.push((
            abi::Resource::texture(t.as_raw(), *state),
            abi::BUFFER_SPECULAR_MOTION_VECTORS,
            camera.render,
        ));
    }
    let mut tags: Vec<abi::ResourceTag> = resources
        .iter_mut()
        .map(|(r, kind, size)| {
            abi::ResourceTag::new(r, *kind, abi::VALID_UNTIL_EVALUATE, abi::Extent::sized(*size))
        })
        .collect();
    let mut inputs: Vec<*const abi::BaseStructure> = vec![std::ptr::from_ref(&viewport.base)];
    inputs.extend(tags.iter_mut().map(|t| std::ptr::from_ref(&t.base)));
    // SAFETY: an open command list; inputs live through the call.
    let code = unsafe {
        (sl.evaluate_feature)(abi::FEATURE_DLSS_RR, token, inputs.as_ptr(), inputs.len() as u32, list)
    };
    if code != 0 {
        if code == abi::RESULT_OUT_OF_VRAM
            && (OUT_OF_VRAM_RUN.fetch_add(1, Relaxed) + 1).is_multiple_of(OUT_OF_VRAM_RUN_STEP)
        {
            dlss_out_of_memory();
        }
        return Err((code, format!("slEvaluateFeature (RR): {} ({code})", abi::result_name(code))));
    }
    calls.rr_allocated = true;
    OUT_OF_VRAM_RUN.store(0, Relaxed);
    dlss_memory_fine();
    // Honor `VICTORY_DLSS_KEEP_SR` (default ON for 0 ms cutscene fallback; when
    // disabled, release SR VRAM while RR is running).
    if !crate::rr::keep_sr_with_rr() && calls.sr_allocated {
        let sr_vp = abi::ViewportHandle::new(VIEWPORT_DLSS);
        // SAFETY: freeing idle SR viewport while RR runs.
        let _ = unsafe { (sl.free_resources)(abi::FEATURE_DLSS, &sr_vp) };
        calls.sr_allocated = false;
        calls.last = None;
    }
    // Auto-prewarm SR once alongside the first RR frame on cards with >= 10 GiB
    // VRAM budget and >= 2 GiB free (`VICTORY_RR_PREWARM_SR`, default ON).
    if !calls.sr_allocated
        && !calls.rr_prewarmed_sr
        && crate::rr::prewarm_sr()
        && let (Some(alloc), Some(set_sr)) = (sl.allocate_resources, functions.dlss_set_options)
    {
        calls.rr_prewarmed_sr = true;
        let sr_vp = abi::ViewportHandle::new(VIEWPORT_DLSS);
        let mut sr_opts = abi::DlssOptions::new(sl_mode, output, plan.asked.preset);
        sr_opts.pre_exposure = pre_exposure;
        sr_opts.color_buffers_hdr = abi::boolean(hdr);
        sr_opts.use_auto_exposure = abi::boolean(auto_exposure);
        // SAFETY: pre-allocating SR resources on its own viewport during an open command list.
        let opt_code = unsafe { set_sr(&sr_vp, &sr_opts) };
        if opt_code == 0 {
            let alloc_code = unsafe { alloc(list, abi::FEATURE_DLSS, &sr_vp) };
            if alloc_code == 0 {
                calls.sr_allocated = true;
                tracing::info!(
                    render = ?camera.render,
                    ?output,
                    mode = plan::sl_mode_name(mode),
                    "DLSS Ray Reconstruction: prewarmed Super Resolution fallback for instant cutscene transitions"
                );
            } else {
                tracing::debug!(
                    code = alloc_code,
                    result = abi::result_name(alloc_code),
                    "DLSS Ray Reconstruction: SR prewarm slAllocateResources skipped"
                );
            }
        }
    }
    if let Some(began) = began {
        spent(T_UPSCALE, began);
    }
    Ok(Recorded {
        mode,
        optimal: optimal_of_mode(mode),
        changed,
        jitter: constants.jitter_offset,
        mvec_scale: constants.mvec_scale,
    })
}

/// The DLSS evaluation of `textures` recorded into the open command list
/// `list`: the mode whose render size holds the title's, the options, the
/// frame's constants (frame `id` of the upscaling's viewport), the textures
/// as local tags. The textures are left in the states given.
fn record(
    list: *mut c_void,
    textures: &Textures,
    camera: &plan::Camera,
    pre_exposure: f32,
    id: u64,
    force_reset: bool,
) -> Result<Recorded, String> {
    let (Some(plan), Some(sl), Some(functions)) = (PLAN.get(), SL.get(), FUNCTIONS.get()) else {
        return Err("Streamline is not ready".into());
    };
    let (Some(optimal_of), Some(set_options)) = (functions.dlss_optimal, functions.dlss_set_options) else {
        return Err("no DLSS functions".into());
    };
    // (Timed with frame generation: its present shares this lock and
    // Streamline with the upscaling.)
    let began = plan.framegen.then(std::time::Instant::now);
    let mut calls = calls();
    if let Some(began) = began {
        spent(T_UPSCALE_LOCK, began);
    }
    let output = camera.output;
    let optimal = |calls: &mut Calls, mode: u32| -> Option<[u32; 2]> {
        if let Some(&(_, _, size)) = calls.optimal.iter().find(|(o, m, _)| *o == output && *m == mode) {
            return size;
        }
        let options = abi::DlssOptions::new(mode, output, plan.asked.preset);
        let mut settings = abi::DlssOptimalSettings::default();
        // SAFETY: filled options and a structure to fill.
        let code = unsafe { optimal_of(&options, &mut settings) };
        let size = (code == 0 && settings.optimal_render_width > 0)
            .then_some([settings.optimal_render_width, settings.optimal_render_height]);
        calls.optimal.push((output, mode, size));
        size
    };
    let sizes: Vec<(u32, Option<[u32; 2]>)> = plan::MODES.iter().map(|&m| (m, optimal(&mut calls, m))).collect();
    let optimal_of_mode = |m: u32| sizes.iter().find(|s| s.0 == m).and_then(|s| s.1);
    let by_plugin = plan::pick_mode_by(camera.render, output, &optimal_of_mode);
    if by_plugin.is_none() {
        // Once: the plugin's sizes hold no mode for this render (a driver-side
        // DLSS override, foxhound#10); DLSS's scale factors choose instead.
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            let answered: Vec<(&str, Option<[u32; 2]>)> = sizes.iter().map(|&(m, size)| (plan::sl_mode_name(m), size)).collect();
            tracing::warn!(
                render = ?camera.render,
                ?output,
                ?answered,
                "DLSS's sizes hold no mode for the render; the mode is chosen by DLSS's scale factors"
            );
        }
    }
    let mode = by_plugin
        .or_else(|| plan::pick_mode(camera.render, output, |_| None))
        .ok_or_else(|| format!("no DLSS mode takes a {:?} render for a {output:?} output", camera.render))?;
    // NGX/Streamline 310 rejects `DLSS_ULTRA_QUALITY` (0xBAD00010); map fallback to `DLSS_MAX_QUALITY`.
    let sl_mode = if mode == abi::DLSS_ULTRA_QUALITY {
        abi::DLSS_MAX_QUALITY
    } else {
        mode
    };
    let mut options = abi::DlssOptions::new(sl_mode, output, plan.asked.preset);
    options.pre_exposure = sanitize_pre_exposure(pre_exposure);
    options.color_buffers_hdr = abi::boolean(camera.flags & plan::FFX_HIGH_DYNAMIC_RANGE != 0);
    options.use_auto_exposure = abi::boolean(textures[EXPOSURE].is_none());
    let viewport = abi::ViewportHandle::new(VIEWPORT_DLSS);
    // SAFETY: filled options for our viewport.
    let code = unsafe { set_options(&viewport, &options) };
    if code != 0 {
        return Err(format!("slDLSSSetOptions: {} ({code})", abi::result_name(code)));
    }
    let changed = calls.last != Some((mode, camera.render, output));
    calls.last = Some((mode, camera.render, output));
    let token = frame_token(sl, id as u32).ok_or("no frame token")?;
    let mut constants = camera.constants(plan.asked.jitter, plan.asked.mvec);
    if force_reset {
        constants.reset = abi::TRUE;
    }
    // SAFETY: constants for this frame and viewport.
    let code = unsafe { (sl.set_constants)(&constants, token, &viewport) };
    if code != 0 {
        return Err(format!("slSetConstants: {} ({code})", abi::result_name(code)));
    }
    // (DLSS adds detail from frame to frame only out of a jittered scene.)
    if constants.jitter_offset != [0.0, 0.0] {
        JITTERED.fetch_add(1, Relaxed);
    }
    let kinds = [
        (COLOUR, abi::BUFFER_SCALING_INPUT_COLOR, camera.render),
        (DEPTH, abi::BUFFER_DEPTH, camera.render),
        (MOTION, abi::BUFFER_MOTION_VECTORS, camera.motion_size()),
        (EXPOSURE, abi::BUFFER_EXPOSURE, [1, 1]),
        (REACTIVE, abi::BUFFER_BIAS_CURRENT_COLOR_HINT, camera.render),
        (OUTPUT, abi::BUFFER_SCALING_OUTPUT_COLOR, output),
    ];
    let mut resources: Vec<(abi::Resource, u32, [u32; 2])> = kinds
        .iter()
        .filter_map(|&(i, kind, size)| {
            textures[i].as_ref().map(|(t, state)| (abi::Resource::texture(t.as_raw(), *state), kind, size))
        })
        .collect();
    let mut tags: Vec<abi::ResourceTag> = resources
        .iter_mut()
        .map(|(r, kind, size)| abi::ResourceTag::new(r, *kind, abi::VALID_UNTIL_EVALUATE, abi::Extent::sized(*size)))
        .collect();
    let mut inputs: Vec<*const abi::BaseStructure> = vec![std::ptr::from_ref(&viewport.base)];
    inputs.extend(tags.iter_mut().map(|t| std::ptr::from_ref(&t.base)));
    // SAFETY: an open command list; inputs that live through the call.
    let code = unsafe { (sl.evaluate_feature)(abi::FEATURE_DLSS, token, inputs.as_ptr(), inputs.len() as u32, list) };
    if code != 0 {
        // Out of the card's memory, a second's worth of upscalings in a row: the budget comes
        // down a step (and again after as many more, up to the host's most).
        if code == abi::RESULT_OUT_OF_VRAM && (OUT_OF_VRAM_RUN.fetch_add(1, Relaxed) + 1).is_multiple_of(OUT_OF_VRAM_RUN_STEP) {
            dlss_out_of_memory();
        }
        return Err(format!("slEvaluateFeature: {} ({code})", abi::result_name(code)));
    }
    calls.sr_allocated = true;
    OUT_OF_VRAM_RUN.store(0, Relaxed);
    dlss_memory_fine();
    if let Some(began) = began {
        spent(T_UPSCALE, began);
    }
    Ok(Recorded { mode, optimal: optimal_of_mode(mode), changed, jitter: constants.jitter_offset, mvec_scale: constants.mvec_scale })
}

/// The title's FidelityFX upscaler `context` is destroyed: what DLSS or AMD's
/// PC FSR upscaler made for it goes once submitted work has run.
pub fn upscaler_destroyed(context: usize) {
    crate::mip_bias::set_scale(None);
    if fsr_upscale::loaded() {
        crate::external::finish_submitted();
        fsr_upscale::destroyed(context);
    }
    let (Some(sl), true) = (SL.get(), DLSS_READY.load(Acquire)) else { return };
    let _ = context;
    crate::external::finish_submitted();
    let viewport = abi::ViewportHandle::new(VIEWPORT_DLSS);
    let mut calls = calls();
    // SAFETY: our viewport; nothing that names it is in flight.
    let code = unsafe { (sl.free_resources)(abi::FEATURE_DLSS, &viewport) };
    calls.last = None;
    calls.sr_allocated = false;
    calls.rr_prewarmed_sr = false;
    if calls.rr_allocated || DLSS_RR_READY.load(Acquire) {
        let rr_vp = abi::ViewportHandle::new(VIEWPORT_DLSS_RR);
        // SAFETY: our RR viewport; nothing that names it is in flight.
        let _ = unsafe { (sl.free_resources)(abi::FEATURE_DLSS_RR, &rr_vp) };
        calls.last_rr = None;
        calls.rr_allocated = false;
    }
    drop(calls);
    crate::rr::release_guides();
    tracing::info!(code, result = abi::result_name(code), "DLSS: the title's upscaler was destroyed; DLSS let go of its resources");
}

/// The title's interface composite where the interface is no plane of the
/// present (Series X): one triangle that blends the interface target
/// (3840x2160, premultiplied) over the frame's colour, with these vertex and
/// pixel shaders, the frame's last draw into the texture it presents. Seen
/// in every frame listing of 2026-11-26 (stock 3840x2160 output: once a
/// frame, after the scene's composite into the same texture) and bound from
/// frame 3 on in the 1440p runs with DLSS; `draw::State::native_frontend_viewport`
/// (DexNom's) names the same draw.
const INTERFACE_COMPOSITE: [&str; 2] = ["0602c2384acbb3b2", "a78d088fa55aa495"];

/// Whether `pipeline` is the title's interface composite ([`INTERFACE_COMPOSITE`]).
pub(crate) fn interface_composite(pipeline: &crate::pipeline::host::HostPipeline) -> bool {
    INTERFACE_COMPOSITE.iter().all(|hash| pipeline.stages.iter().any(|s| s.shader.hash == *hash))
}

/// Whether draws are looked at for the colour without the interface: frame
/// generation runs on our swap chain and `VICTORY_FRAMEGEN_HUDLESS` is not 0.
#[inline]
pub(crate) fn hudless_wanted() -> bool {
    HUDLESS_WANTED.load(Relaxed)
}

static HUDLESS_WANTED: AtomicBool = AtomicBool::new(false);

/// The host textures of the last presents (their addresses): the textures
/// the title presents (it has two, in turn).
static SHOWN: [std::sync::atomic::AtomicUsize; 4] = [const { std::sync::atomic::AtomicUsize::new(0) }; 4];
static SHOWN_NEXT: AtomicU32 = AtomicU32::new(0);

/// A copy of a presented texture taken in front of the interface composite.
struct Copied {
    id: u64,
    /// The host texture copied (its address).
    target: usize,
    texture: ID3D12Resource,
}

// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for Copied {}

/// The copies recorded in lists not submitted yet, and those submitted and
/// not presented yet, in submission order.
static HUD_PENDING: Mutex<Vec<Copied>> = Mutex::new(Vec::new());
static HUD_SUBMITTED: Mutex<Vec<Copied>> = Mutex::new(Vec::new());
static HUD_NEXT_ID: AtomicU64 = AtomicU64::new(0);

/// The two textures the copies go to in turn (a present reads one while the
/// next frame's lists may already be recorded), with their size and format.
struct HudlessTextures {
    size: [u32; 2],
    format: i32,
    textures: [ID3D12Resource; 2],
}

// SAFETY: as above.
unsafe impl Send for HudlessTextures {}

static HUD_TEXTURES: Mutex<Option<HudlessTextures>> = Mutex::new(None);

// Since the last line about it (every ten seconds): copies recorded, presents
// tagged with one, presents with frame generation on that had none, composite
// draws, those after a copy in their list, draws of other pipelines into a
// presented texture.
static HUD_COUNTS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
const HUD_COPIES: usize = 0;
const HUD_TAGGED: usize = 1;
const HUD_MISSING: usize = 2;
const HUD_COMPOSITES: usize = 3;
const HUD_AGAIN: usize = 4;
const HUD_OTHERS: usize = 5;

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Before a draw of `pipeline` into `target` alone (no depth), with frame
/// generation: if `target` is a texture the title presents and the draw is
/// the title's interface composite ([`INTERFACE_COMPOSITE`]; `triangle`: one
/// triangle, one instance), the target as it is now, the frame without the
/// interface, is copied into a texture of ours, recorded into `list` in
/// front of the draw; the present after the list's submission tags it as
/// the colour without the interface. One copy a list. Other pipelines that
/// draw into a presented texture are named in the log once each: the
/// interface is in the copy if one of them draws it before the composite.
pub(crate) fn before_target_draw(
    list: &crate::host::HostList,
    target: crate::object::This,
    pipeline: &crate::pipeline::host::HostPipeline,
    triangle: bool,
) {
    let Some(texture) = crate::resource::host_resource(target) else { return };
    let shown = texture.as_raw() as usize;
    if !SHOWN.iter().any(|s| s.load(Relaxed) == shown) {
        return;
    }
    let composite = triangle && interface_composite(pipeline);
    if !composite {
        HUD_COUNTS[HUD_OTHERS].fetch_add(1, Relaxed);
        static SEEN: Mutex<Vec<usize>> = Mutex::new(Vec::new());
        let key = std::ptr::from_ref(pipeline) as usize;
        let mut seen = lock(&SEEN);
        if !seen.contains(&key) && seen.len() < 24 {
            seen.push(key);
            tracing::info!(
                pipeline = %pipeline.name,
                state = %pipeline.state,
                triangle,
                after_the_copy_in_its_list = list.hudless() != 0,
                "DLSS Frame Generation: this pipeline draws into the texture the title presents (the scene's composite does; an interface drawn here before the interface composite would be in the colour without the interface)"
            );
        }
        return;
    }
    HUD_COUNTS[HUD_COMPOSITES].fetch_add(1, Relaxed);
    if list.hudless() != 0 {
        HUD_COUNTS[HUD_AGAIN].fetch_add(1, Relaxed);
        return;
    }
    let began = std::time::Instant::now();
    let id = HUD_NEXT_ID.fetch_add(1, Relaxed) + 1;
    let Some(copy) = hudless_texture(texture, id) else { return };
    // The target as a copy's source: the composite's own preparation makes
    // it a render target again.
    const COPY_SOURCE: u32 = 0x800;
    crate::list::ensure_state(list, target, COPY_SOURCE);
    // SAFETY: an open list; the source is in the copy source state in it,
    // ours stays a copy's destination; same size, one level, formats of one
    // family.
    unsafe { list.list.CopyResource(&copy, texture) };
    list.keep(&copy);
    list.keep(texture);
    let mut pending = lock(&HUD_PENDING);
    pending.retain(|c| id.saturating_sub(c.id) < 16);
    pending.push(Copied { id, target: shown, texture: copy });
    drop(pending);
    list.mark_hudless(id);
    HUD_COUNTS[HUD_COPIES].fetch_add(1, Relaxed);
    spent(T_COPY, began);
    // SAFETY: a live texture.
    let desc = unsafe { texture.GetDesc() };
    once!(
        info,
        width = desc.Width,
        height = desc.Height,
        format = desc.Format.0,
        pipeline = %pipeline.name,
        state = %pipeline.state,
        "DLSS Frame Generation: the colour without the interface is copied in front of the title's interface composite (first time)"
    );
}

/// One of the two textures the colour without the interface is copied to
/// (copy `id`'s), made like `target` in the swap chain's format; `None` if
/// `target` is no plain 2D texture of a format that is shown.
fn hudless_texture(target: &ID3D12Resource, id: u64) -> Option<ID3D12Resource> {
    // SAFETY: a live texture.
    let desc = unsafe { target.GetDesc() };
    let plain = desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
        && desc.DepthOrArraySize == 1
        && desc.MipLevels == 1
        && desc.SampleDesc.Count == 1;
    let format = crate::host::swap_format(desc.Format).filter(|_| plain);
    let Some(format) = format else {
        once!(
            warn,
            format = desc.Format.0,
            levels = desc.MipLevels,
            samples = desc.SampleDesc.Count,
            "DLSS Frame Generation: the presented texture cannot be copied for the colour without the interface; none is tagged"
        );
        return None;
    };
    let size = [desc.Width as u32, desc.Height];
    let mut textures = lock(&HUD_TEXTURES);
    if textures.as_ref().is_none_or(|t| t.size != size || t.format != format.0) {
        let device = &crate::host::host()?.device;
        let make = || texture(device, size, format, D3D12_RESOURCE_FLAG_NONE, COPY_DEST);
        match (make(), make()) {
            (Ok(a), Ok(b)) => *textures = Some(HudlessTextures { size, format: format.0, textures: [a, b] }),
            (Err(e), _) | (_, Err(e)) => {
                once!(warn, error = %e, "DLSS Frame Generation: no texture for the colour without the interface; none is tagged");
                return None;
            }
        }
    }
    textures.as_ref().map(|t| t.textures[(id % 2) as usize].clone())
}

/// A host list that recorded copy `id` of the colour without the interface
/// is submitted (in submission order, before the present that follows it).
pub(crate) fn hudless_submitted(id: u64) {
    let copied = {
        let mut pending = lock(&HUD_PENDING);
        let at = pending.iter().position(|c| c.id == id);
        at.map(|i| pending.swap_remove(i))
    };
    if let Some(copied) = copied {
        let mut submitted = lock(&HUD_SUBMITTED);
        if submitted.len() >= 8 {
            submitted.remove(0);
        }
        submitted.push(copied);
    }
}

/// At a present of host texture `shown`: it is one the title presents
/// ([`SHOWN`]), and the first copy of it submitted since its last present,
/// if any, is the frame's colour without the interface.
fn hudless_for(shown: &ID3D12Resource) -> Option<ID3D12Resource> {
    let shown = shown.as_raw() as usize;
    if !SHOWN.iter().any(|s| s.load(Relaxed) == shown) {
        SHOWN[SHOWN_NEXT.fetch_add(1, Relaxed) as usize % SHOWN.len()].store(shown, Relaxed);
    }
    let mut submitted = lock(&HUD_SUBMITTED);
    let first = submitted.iter().position(|c| c.target == shown).map(|i| submitted.remove(i));
    submitted.retain(|c| c.target != shown);
    first.map(|c| c.texture)
}

/// The planes a present shows (Series S: the scene and the interface over
/// it), the host states they are in, and the back buffer's size.
pub(crate) struct Planes<'a> {
    pub base: (&'a ID3D12Resource, u32),
    pub overlay: Option<(&'a ID3D12Resource, u32)>,
    pub size: [u32; 2],
}

/// Double-precision 4x4 row-vector matrix for DLSS-G clip-to-clip transforms (#3838).
type M4 = [[f64; 4]; 4];

fn mul_m4(a: &M4, b: &M4) -> M4 {
    std::array::from_fn(|i| {
        std::array::from_fn(|j| (0..4).map(|k| a[i][k] * b[k][j]).sum())
    })
}

fn single_m4(m: &M4) -> abi::Float4x4 {
    std::array::from_fn(|i| std::array::from_fn(|j| m[i][j] as f32))
}

/// A title camera in `f64` for Streamline DLSS-G (#3838). Row-vector
/// convention: translation in row 3, camera looks down its negative z axis.
#[derive(Clone, Copy)]
struct FgView {
    to_world: M4,
    from_world: M4,
    to_clip: M4,
    from_clip: M4,
    near: f32,
    far: f32,
    fov: f32,
    aspect: f32,
}

impl FgView {
    /// Builds an [`FgView`] from the title's captured [`crate::rr::View`] and
    /// the upscaler's ordered [`plan::Camera`], validating finite unit
    /// orthogonal axes and a valid perspective frustum.
    fn of_rr_view(rr_view: &crate::rr::View, camera: &plan::Camera) -> Option<FgView> {
        let m = rr_view.view_to_world;
        let axis = |i: usize| [f64::from(m[i][0]), f64::from(m[i][1]), f64::from(m[i][2])];
        let (right, up, back, at) = (axis(0), axis(1), axis(2), axis(3));
        let dot = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
        if ![right, up, back, at].iter().flatten().all(|v| v.is_finite()) {
            return None;
        }
        let unit = |a: [f64; 3]| (dot(a, a) - 1.0).abs() < 0.02;
        let square = |a: [f64; 3], b: [f64; 3]| dot(a, b).abs() < 0.02;
        if !(unit(right)
            && unit(up)
            && unit(back)
            && square(right, up)
            && square(up, back)
            && square(back, right))
        {
            return None;
        }
        if camera.render[0] == 0 || camera.render[1] == 0 {
            return None;
        }
        let (near, far) = (
            f64::from(camera.near.min(camera.far)),
            f64::from(camera.near.max(camera.far)),
        );
        let fov = f64::from(camera.fov_y);
        let aspect = f64::from(camera.render[0]) / f64::from(camera.render[1]);
        if !(near > 0.0
            && far > near
            && far.is_finite()
            && fov > 0.01
            && fov < 3.1
            && aspect > 0.1
            && aspect < 10.0)
        {
            return None;
        }
        let to_world = [
            [right[0], right[1], right[2], 0.0],
            [up[0], up[1], up[2], 0.0],
            [back[0], back[1], back[2], 0.0],
            [at[0], at[1], at[2], 1.0],
        ];
        let from_world = [
            [right[0], up[0], back[0], 0.0],
            [right[1], up[1], back[1], 0.0],
            [right[2], up[2], back[2], 0.0],
            [-dot(at, right), -dot(at, up), -dot(at, back), 1.0],
        ];
        let (sx, sy) = (1.0 / ((fov / 2.0).tan() * aspect), 1.0 / (fov / 2.0).tan());
        let (a, b) = if camera.depth_inverted() {
            (near / (far - near), near * far / (far - near))
        } else {
            (far / (near - far), near * far / (near - far))
        };
        let to_clip = [
            [sx, 0.0, 0.0, 0.0],
            [0.0, sy, 0.0, 0.0],
            [0.0, 0.0, a, -1.0],
            [0.0, 0.0, b, 0.0],
        ];
        let from_clip = [
            [1.0 / sx, 0.0, 0.0, 0.0],
            [0.0, 1.0 / sy, 0.0, 0.0],
            [0.0, 0.0, 0.0, 1.0 / b],
            [0.0, 0.0, -1.0, a / b],
        ];
        Some(FgView {
            to_world,
            from_world,
            to_clip,
            from_clip,
            near: near as f32,
            far: far as f32,
            fov: fov as f32,
            aspect: aspect as f32,
        })
    }

    /// This camera's clip space to `other`'s (`from_clip * to_world * other.from_world * other.to_clip`).
    fn clip_to_clip_of(&self, other: &FgView) -> M4 {
        mul_m4(
            &mul_m4(&mul_m4(&self.from_clip, &self.to_world), &other.from_world),
            &other.to_clip,
        )
    }

    /// World-space `[right, up, forward, position]`.
    fn axes(&self) -> [[f32; 3]; 4] {
        let row = |i: usize, sign: f64| [0, 1, 2].map(|j| (self.to_world[i][j] * sign) as f32);
        [row(0, 1.0), row(1, 1.0), row(2, -1.0), row(3, 1.0)]
    }
}

#[derive(Clone, Copy)]
struct FgCamera {
    view: FgView,
    earlier: Option<FgView>,
}

/// The camera of the last frame given to Streamline DLSS-G: `None` when the
/// previous present had no usable frame or was reset, `Some(None)` when the
/// previous frame had no captured camera (#3838).
static SL_EARLIER: Mutex<Option<Option<FgView>>> = Mutex::new(None);

/// Advances the Streamline DLSS-G camera history and reports whether history
/// must start anew (`anew`: first frame, or transition between `Some` and `None`).
fn fg_camera_step(
    previous: Option<Option<FgView>>,
    now: Option<FgView>,
) -> (Option<FgCamera>, bool) {
    let anew = previous.map(|earlier| earlier.is_some()) != Some(now.is_some());
    (
        now.map(|view| FgCamera {
            view,
            earlier: previous.flatten(),
        }),
        anew,
    )
}

/// Applies real camera matrices and world axes to Streamline `constants` when
/// finite (#3838), falling back cleanly to the dispatch projection + identity
/// transforms otherwise. Returns whether real camera constants were populated.
fn apply_fg_camera(
    constants: &mut abi::Constants,
    fg_camera: Option<&FgCamera>,
    anew: bool,
) -> bool {
    if anew {
        constants.reset = abi::TRUE;
    }
    let Some(fg_camera) = fg_camera else {
        return false;
    };
    let view = &fg_camera.view;
    let to_clip = single_m4(&view.to_clip);
    let from_clip = single_m4(&view.from_clip);
    let (clip_to_prev_clip, prev_clip_to_clip) = match fg_camera.earlier.as_ref() {
        Some(earlier) => (
            single_m4(&view.clip_to_clip_of(earlier)),
            single_m4(&earlier.clip_to_clip_of(view)),
        ),
        None => (plan::IDENTITY, plan::IDENTITY),
    };
    let axes = view.axes();
    let finite = [to_clip, from_clip, clip_to_prev_clip, prev_clip_to_clip]
        .iter()
        .flatten()
        .flatten()
        .chain(axes.iter().flatten())
        .all(|v| v.is_finite());
    if !finite {
        return false;
    }
    let [right, up, forward, pos] = axes;
    constants.camera_view_to_clip = to_clip;
    constants.clip_to_camera_view = from_clip;
    constants.clip_to_prev_clip = clip_to_prev_clip;
    constants.prev_clip_to_clip = prev_clip_to_clip;
    constants.camera_right = right;
    constants.camera_up = up;
    constants.camera_fwd = forward;
    constants.camera_pos = pos;
    constants.camera_near = view.near;
    constants.camera_far = view.far;
    constants.camera_fov = view.fov;
    constants.camera_aspect_ratio = view.aspect;
    true
}

/// What [`present_begins`] began, for [`present_ends`].
pub(crate) struct Presenting {
    token: *mut abi::FrameToken,
    frame: u32,
    snapshot: Option<Arc<FgSnapshot>>,
    continuous: bool,
}

/// Accepts `SL_RESULT_OK` (0) and `eWarnOutOfVRAM` (39) for DLSS-G calls: under
/// VRAM pressure Streamline returns warning 39 while still applying options and
/// populating `DlssgState`.
#[inline]
fn dlssg_result_ok(code: i32) -> bool {
    code == 0 || code == abi::RESULT_OUT_OF_VRAM
}

/// Whether Streamline reported DLSS-G VSync support (`is_vsync_support_available`):
/// `0` unknown (not yet queried), `1` unsupported, `2` supported.
static VSYNC_SUPPORTED: AtomicU32 = AtomicU32::new(0);

/// Whether Streamline's `slDLSSGGetState` reported `is_vsync_support_available`.
pub(crate) fn dlssg_vsync_supported() -> Option<bool> {
    match VSYNC_SUPPORTED.load(Relaxed) {
        1 => Some(false),
        2 => Some(true),
        _ => None,
    }
}

/// Requests a clean 2-frame `DLSSG_OFF` (frame N) -> `DLSSG_ON` (frame N+1)
/// rearm cycle without calling `slDLSSGSetOptions` twice in one frame (#227).
static REARM_PENDING: AtomicBool = AtomicBool::new(false);
/// Brief post-rearm grace window (5 presents) so Alt-Tab recovery does not
/// flicker the F9 overlay to 1x while Streamline restarts generation (#157).
static REARM_GRACE: AtomicU32 = AtomicU32::new(0);
/// Sliding window of the last 8 valid Streamline `num_frames_actually_presented`
/// counts, one per byte, so status readouts need no extra SDK call or lock.
static SL_PRESENTS: AtomicU64 = AtomicU64::new(0);
/// Tracks whether the previous present had a reset/transition so [`SL_PRESENTS`]
/// discards the transitional interval.
static SL_SKIP_PREVIOUS: AtomicBool = AtomicBool::new(true);
/// Consecutive active FG frames where `num_frames_actually_presented == 1`.
static STUCK_1X_RUN: AtomicU32 = AtomicU32::new(0);
/// Number of consecutive active stuck-1x frames before scheduling a rearm.
const STUCK_1X_THRESHOLD: u32 = 120;

/// Streamline reports the preceding present. Clear the old history on a reset
/// and discard the reset present itself when its count arrives.
fn continuous_interval(skip_previous: &AtomicBool, reset: bool) -> bool {
    !skip_previous.swap(reset, Relaxed) && !reset
}

fn recent_presents(previous: u64, continuous: bool, state: Option<(u32, u32)>) -> u64 {
    match state {
        Some((0, n @ 1..=255)) if continuous => (previous << 8) | u64::from(n),
        _ => 0,
    }
}

/// Recent Streamline `num_frames_actually_presented` average across up to the
/// last 8 continuous frames (`None` while waiting for samples).
#[allow(dead_code)] // Exposed for diagnostics/settings readouts
pub(crate) fn dlssg_recent_presents() -> u64 {
    SL_PRESENTS.load(Relaxed)
}

/// Notifies Streamline DLSS-G that the game window regained focus (`WM_ACTIVATE`
/// active), scheduling a clean 2-frame off -> on rearm on the next present if
/// DLSS-G is active.
pub fn notify_focus_gained() {
    dlssg_rearm();
}

/// Records `is_vsync_support_available` from `slDLSSGGetState` and logs changes.
fn record_vsync_support(available: u8) {
    let vsync_ok = available != 0;
    let encoded = if vsync_ok { 2 } else { 1 };
    if VSYNC_SUPPORTED.swap(encoded, Relaxed) != encoded {
        tracing::info!(
            dlssg_vsync_supported = vsync_ok,
            vsync_requested = crate::host::vsync_requested(),
            "Streamline: DLSS-G VSync support reported"
        );
    }
}

/// Tracks stuck-at-1x frames (`presented == 1` while FG is enabled with ok status).
/// Returns `true` when the threshold is reached and a rearm should be scheduled.
fn track_stuck_1x(presented: u32, status: u32) -> bool {
    if presented == 1 && status == 0 {
        let run = STUCK_1X_RUN.fetch_add(1, Relaxed) + 1;
        if run == STUCK_1X_THRESHOLD {
            STUCK_1X_RUN.store(0, Relaxed);
            return true;
        }
    } else if presented > 1 {
        STUCK_1X_RUN.store(0, Relaxed);
    }
    false
}

/// Schedules a clean 2-frame off -> on DLSS-G rearm cycle.
pub(crate) fn dlssg_rearm() {
    if fg_ready() {
        REARM_PENDING.store(true, Release);
        REARM_GRACE.store(5, Relaxed);
        *PACE_LAST.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// Before our swap chain's Present of title frame `frame`: with frame
/// generation, the frame's latency markers, constants and tags, and whether
/// frame generation runs on it (it does when an upscaling was submitted
/// since the last present).
pub(crate) fn present_begins(frame: u64, planes: Planes<'_>) -> Option<Presenting> {
    let source_size = planes.size;
    present_begins_with(frame, planes, source_size, None)
}

/// [`present_begins`] with optional letterbox/pillarbox sub-rectangle
/// (`picture = Some([top, left, width, height])`) and `source_size` (which
/// differs from `planes.size` when the presenter adds bars).
pub(crate) fn present_begins_with(
    frame: u64,
    planes: Planes<'_>,
    source_size: [u32; 2],
    picture: Option<[u32; 4]>,
) -> Option<Presenting> {
    if !FG_READY.load(Acquire) || !SWAP_CHAIN_PROXIED.load(Acquire) {
        return None;
    }
    // The tagged textures' states are those the submissions before this
    // present left: only the line of submissions orders the two.
    if !crate::queue::line_on() && !CHECKING.load(Relaxed) {
        HUDLESS_WANTED.store(false, Relaxed);
        once!(warn, "DLSS Frame Generation: the line of submissions did not start; frame generation stays off");
        return None;
    }
    // Where the interface is no plane of its own (Series X): the copy of
    // this texture taken in front of the title's interface composite.
    let hudless = if planes.overlay.is_none() && hudless_wanted() { hudless_for(planes.base.0) } else { None };
    let (sl, functions) = (SL.get()?, FUNCTIONS.get()?);
    let (set_options, marker) = (functions.dlssg_set_options?, functions.pcl_set_marker?);
    let began = std::time::Instant::now();
    let frame = frame as u32;
    let token = frame_token(sl, frame)?;
    let mark = |m: u32| {
        let began = std::time::Instant::now();
        // SAFETY: a marker for a token of ours.
        unsafe { marker(m, token) };
        spent(T_MARKERS, began);
    };
    let mut calls = calls();
    // Those the title's threads did not set ([`title_markers`]), here.
    let set = |slot: usize| title_markers() && marked(slot, frame);
    if calls.simulating != Some(frame) && !set(M_SIMULATION_START) {
        mark(abi::SIMULATION_START);
    }
    calls.simulating = None;
    for (slot, marker) in [
        (M_SIMULATION_END, abi::SIMULATION_END),
        (M_RENDER_SUBMIT_START, abi::RENDER_SUBMIT_START),
        (M_RENDER_SUBMIT_END, abi::RENDER_SUBMIT_END),
    ] {
        if !set(slot) {
            mark(marker);
            TITLE_MARKERS_MISSED.fetch_add(1, Relaxed);
        }
    }
    TITLE_MARKERS_ALL.fetch_add(3, Relaxed);
    let fresh = {
        let latest = SUBMITTED.lock().unwrap_or_else(|e| e.into_inner());
        latest
            .as_ref()
            .filter(|n| n.id > PRESENTED_ID.load(Relaxed))
            .map(|n| (n.id, n.depth.clone(), n.motion.clone(), n.camera, n.view))
    };
    let viewport = abi::ViewportHandle::new(VIEWPORT_FG);
    let mut snapshot = None;
    let mut constants_reset = false;
    let on = if let Some((id, depth, motion, camera, rr_view)) = fresh {
        PRESENTED_ID.store(id, Relaxed);
        if let Source::Snapshot(copy, _) = &depth {
            snapshot = Some(copy.clone());
        }
        let plan = PLAN.get()?;
        // (Frame generation reads the camera's planes and matrices: the
        // nearer plane is the near one, whichever way the title names them.)
        let camera = camera.planes_in_order();
        let fg_view = if slfg_no_camera() {
            None
        } else {
            rr_view.as_ref().and_then(|v| FgView::of_rr_view(v, &camera))
        };
        let previous = {
            let mut earlier = SL_EARLIER.lock().unwrap_or_else(|e| e.into_inner());
            let prev = if camera.reset { None } else { *earlier };
            *earlier = Some(fg_view);
            prev
        };
        let (fg_camera, anew) = fg_camera_step(previous, fg_view);
        let mut constants = camera.constants(plan.asked.jitter, plan.asked.mvec);
        let has_camera = apply_fg_camera(&mut constants, fg_camera.as_ref(), anew);
        constants_reset = constants.reset != abi::FALSE;
        // SAFETY: constants for this frame and viewport.
        let code = unsafe { (sl.set_constants)(&constants, token, &viewport) };
        if code != 0 {
            once!(warn, "frame generation: slSetConstants: {} ({code})", abi::result_name(code));
        }
        let mut resources = vec![
            (depth.tagged(), abi::BUFFER_DEPTH, camera.render),
            (motion.tagged(), abi::BUFFER_MOTION_VECTORS, camera.motion_size()),
        ];
        // With bars the interface-free and interface planes must be the size
        // of the picture's part of the back buffer (Streamline's DLSS-G guide,
        // "Final Color Subrect"); a picture scaled into the bars' frame is not,
        // and goes without them (frame generation still runs; the interface
        // interpolates less well).
        let planes_fit = picture.is_none_or(|[_, _, w, h]| [w, h] == source_size);
        if !planes_fit {
            once!(
                info,
                "frame generation with black bars: the picture is scaled into them, so the interface-free and interface planes are not tagged"
            );
        }
        if !planes_fit {
        } else if let Some((over, over_state)) = planes.overlay {
            resources.push((abi::Resource::texture(planes.base.0.as_raw(), planes.base.1), abi::BUFFER_HUDLESS_COLOR, source_size));
            resources.push((abi::Resource::texture(over.as_raw(), over_state), abi::BUFFER_UI_COLOR_AND_ALPHA, source_size));
        } else if let Some(copy) = &hudless {
            // One plane with the interface drawn into it: the copy taken in
            // front of the interface composite (ours, always a copy's
            // destination; Streamline holds it until the tags of the frame
            // go).
            resources.push((abi::Resource::texture(copy.as_raw(), COPY_DEST), abi::BUFFER_HUDLESS_COLOR, source_size));
            HUD_COUNTS[HUD_TAGGED].fetch_add(1, Relaxed);
        } else if hudless_wanted() {
            HUD_COUNTS[HUD_MISSING].fetch_add(1, Relaxed);
        }
        let mut tags: Vec<abi::ResourceTag> = resources
            .iter_mut()
            .map(|(r, kind, size)| abi::ResourceTag::new(r, *kind, abi::VALID_UNTIL_PRESENT, abi::Extent::sized(*size)))
            .collect();
        // With bars: the back buffer, with no resource, for its part that
        // holds the picture.
        if let Some([top, left, width, height]) = picture {
            tags.push(abi::ResourceTag::new(
                std::ptr::null_mut(),
                abi::BUFFER_BACKBUFFER,
                abi::VALID_UNTIL_PRESENT,
                abi::Extent { top, left, width, height },
            ));
            SUBRECT_TAGGED.store(true, Relaxed);
        } else if SUBRECT_TAGGED.swap(false, Relaxed) {
            // The bars ended: Streamline keeps a tag until a null one is set
            // (DLSS-G guide, 5.2 and 17.0), so the old rectangle would go on
            // being the part frame generation works on.
            tags.push(abi::ResourceTag::new(
                std::ptr::null_mut(),
                abi::BUFFER_BACKBUFFER,
                abi::VALID_UNTIL_PRESENT,
                abi::Extent::default(),
            ));
        }
        // SAFETY: tags of live textures in the states they are in at the
        // present (the line of submissions sends the present after them).
        let code = unsafe { (sl.set_tag_for_frame)(token, &viewport, tags.as_ptr(), tags.len() as u32, std::ptr::null_mut()) };
        if code != 0 {
            once!(warn, "frame generation: slSetTagForFrame: {} ({code})", abi::result_name(code));
        }
        once!(
            info,
            render = ?camera.render,
            output = ?camera.output,
            back_buffer = ?planes.size,
            interface_plane = planes.overlay.is_some(),
            interface_free_copy = hudless.is_some(),
            camera = has_camera,
            depth_state = format_args!("{:#x}", resources[0].0.state),
            motion_state = format_args!("{:#x}", resources[1].0.state),
            near = constants.camera_near,
            far = constants.camera_far,
            fov = constants.camera_fov,
            depth_inverted = camera.depth_inverted(),
            jitter = ?constants.jitter_offset,
            mvec_scale = ?constants.mvec_scale,
            "DLSS Frame Generation: first frame with depth and motion vectors tagged"
        );
        code == 0
    } else {
        *SL_EARLIER.lock().unwrap_or_else(|e| e.into_inner()) = None;
        if calls.framegen_on {
            // No upscaling this frame (a menu, a load): what was tagged may
            // no longer hold what it did.
            let subrect = SUBRECT_TAGGED.swap(false, Relaxed);
            let tags: Vec<abi::ResourceTag> = [
                abi::BUFFER_DEPTH,
                abi::BUFFER_MOTION_VECTORS,
                abi::BUFFER_HUDLESS_COLOR,
                abi::BUFFER_UI_COLOR_AND_ALPHA,
            ]
            .into_iter()
            .chain(subrect.then_some(abi::BUFFER_BACKBUFFER))
            .map(|kind| abi::ResourceTag::new(std::ptr::null_mut(), kind, abi::VALID_UNTIL_PRESENT, abi::Extent::default()))
            .collect();
            // SAFETY: null tags.
            unsafe { (sl.set_tag_for_frame)(token, &viewport, tags.as_ptr(), tags.len() as u32, std::ptr::null_mut()) };
        }
        false
    };
    // Only while the title's own frames hold their rate ([`gate`]); asked on every title present.
    let mut on = gate::allow("DLSS Frame Generation") && on;
    // Two-frame rearm (#227): if focus regained or stuck-at-1x triggered rearm
    // while FG is active, send `DLSSG_OFF` for this frame only; the next frame
    // sees `on != calls.framegen_on` and cleanly sends `DLSSG_ON`.
    let rearming = on && calls.framegen_on && REARM_PENDING.swap(false, AcqRel);
    if rearming {
        on = false;
        tracing::info!(frame, "DLSS Frame Generation: 2-frame rearm (turning off for this frame)");
    }
    if !on {
        *SL_EARLIER.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
    // (Switched on again with more generated frames: [`FG_RAISE`].)
    let raise = on && calls.framegen_on && FG_RAISE.swap(false, Relaxed);
    // (And when the back buffer's size changed since frame generation was
    // told it: after the bars end it is the picture's, no longer the monitor's.)
    let color = (u64::from(planes.size[0]) << 32) | u64::from(planes.size[1]);
    let resized = on && calls.framegen_on && FG_COLOR.load(Relaxed) != color;
    if resized {
        tracing::info!(size = ?planes.size, "DLSS Frame Generation: the back buffer's size changed; told again");
    }
    let switched = on != calls.framegen_on || raise || resized;
    if switched {
        let mut options = abi::DlssgOptions::new(if on { abi::DLSSG_ON } else { abi::DLSSG_OFF });
        if on {
            // How many it can make (1 without Multi Frame Generation).
            let mut most = 1;
            if let Some(get_state) = functions.dlssg_get_state {
                let mut state = abi::DlssgState::default();
                // SAFETY: a structure to fill, no options.
                let scode = unsafe { get_state(&viewport, &mut state, std::ptr::null()) };
                if dlssg_result_ok(scode) {
                    most = state.num_frames_to_generate_max.max(1);
                    record_vsync_support(state.is_vsync_support_available);
                    if scode == abi::RESULT_OUT_OF_VRAM {
                        dlss_out_of_memory();
                    }
                }
            }
            options.num_frames_to_generate = frames_to_generate(most);
            if FG_FRAMES_ASKED.swap(options.num_frames_to_generate, Relaxed) != options.num_frames_to_generate {
                tracing::info!(
                    generated = options.num_frames_to_generate,
                    most,
                    "DLSS Frame Generation: frames generated for each rendered one (VICTORY_FRAMEGEN_FRAMES)"
                );
            }
        }
        options.flags = abi::DLSSG_RETAIN_RESOURCES_WHEN_OFF;
        options.num_back_buffers = 2;
        options.color_width = planes.size[0];
        options.color_height = planes.size[1];
        options.on_error_callback = Some(present_error);
        // SAFETY: filled options for viewport 0, on the presenting thread.
        let code = unsafe { set_options(&viewport, &options) };
        tracing::info!(frame, on, raise, code, result = abi::result_name(code), "DLSS Frame Generation switched");
        if dlssg_result_ok(code) {
            if code == abi::RESULT_OUT_OF_VRAM {
                once!(
                    info,
                    "Streamline: slDLSSGSetOptions returned eWarnOutOfVRAM (39); keeping DLSS-G active and shedding VRAM"
                );
                dlss_out_of_memory();
            }
            calls.framegen_on = on;
            FG_COLOR.store(color, Relaxed);
            if !on {
                STUCK_1X_RUN.store(0, Relaxed);
                SL_PRESENTS.store(0, Relaxed);
                SL_SKIP_PREVIOUS.store(true, Relaxed);
            }
        }
    }
    let continuous = continuous_interval(
        &SL_SKIP_PREVIOUS,
        !calls.framegen_on || switched || constants_reset,
    );
    if calls.framegen_on {
        FG_ON.fetch_add(1, Relaxed);
        // What it takes of the card's memory: before its first present and
        // some seconds of presents later.
        let presents = FG_ON_ALL.fetch_add(1, Relaxed) + 1;
        if (presents == 1 || presents == 240)
            && !CHECKING.load(Relaxed)
            && let Some(host) = crate::host::host()
        {
            host.log_video_memory(if presents == 1 {
                "right before the first present with frame generation on"
            } else {
                "240 presents with frame generation on later"
            });
        }
    } else {
        FG_OFF.fetch_add(1, Relaxed);
    }
    FG_ACTIVE.store(calls.framegen_on, Release);
    drop(calls);
    mark(abi::PRESENT_START);
    spent(T_BEFORE, began);
    Some(Presenting {
        token,
        frame,
        snapshot,
        continuous,
    })
}

// Since the last frame-rate line, microseconds: on the presenting thread
// before the present (of them in the latency markers), in the present call
// (and the longest), after it (of them asking frame generation's state); on
// the threads that record upscalings, recording one (of them waiting for our
// lock); recording the copy of the colour without the interface.
static TIMES: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];
const T_BEFORE: usize = 0;
const T_MARKERS: usize = 1;
const T_PRESENT: usize = 2;
const T_PRESENT_LONGEST: usize = 3;
const T_AFTER: usize = 4;
const T_STATE: usize = 5;
const T_UPSCALE: usize = 6;
const T_UPSCALE_LOCK: usize = 7;
const T_COPY: usize = 8;

fn spent(slot: usize, since: std::time::Instant) {
    TIMES[slot].fetch_add(since.elapsed().as_micros() as u64, Relaxed);
}

/// Whether the steps between shown pictures start when the card has made the
/// first generated one (`VICTORY_FG_PACE_MADE`, on unless `0`) or at the
/// title's present, as before (N23). Our frame generation's own pacing waits
/// inside Streamline's proxy `Present`; this aligns the next present's call
/// with the card's readiness, so the intervals do not alternate short and long
/// (judder at an even multiplier). `=0` is the rollback: no fence, no wait.
fn pace_from_made() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| pace_from_made_value(std::env::var("VICTORY_FG_PACE_MADE").ok().as_deref()))
}

/// Whether `VICTORY_FG_PACE_MADE`, given as the environment would return it,
/// leaves the pacing on: on unless `0` (trimmed), as the reference does.
fn pace_from_made_value(var: Option<&str>) -> bool {
    var.is_none_or(|v| v.trim() != "0")
}

/// The title's present interval, smoothed (N23): half the last step and half
/// the one before, so one long frame does not double the next frame's steps.
static PACE_INTERVAL: Mutex<std::time::Duration> = Mutex::new(std::time::Duration::from_micros(33_333));
static PACE_LAST: Mutex<Option<std::time::Instant>> = Mutex::new(None);

/// A fence signalled after each frame-generation present, behind the work
/// Streamline sent in it: its completion means the card has made that frame's
/// generated pictures (N23's anchor).
static FG_PACE_FENCE: OnceLock<ID3D12Fence> = OnceLock::new();
static FG_PACE_NEXT: AtomicU64 = AtomicU64::new(0);
static FG_PACE_SIGNALLED: AtomicU64 = AtomicU64::new(0);

/// Signals the pacing fence after a present whose frame generation ran (the
/// queue orders it behind Streamline's work). Called from [`present_ends`].
fn pace_signal() {
    let Some(host) = crate::host::host() else { return };
    let fence = FG_PACE_FENCE.get().or_else(|| {
        // SAFETY: the host device is live.
        let fence = unsafe { host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.ok()?;
        let _ = FG_PACE_FENCE.set(fence);
        FG_PACE_FENCE.get()
    });
    let value = FG_PACE_NEXT.fetch_add(1, Relaxed) + 1;
    // SAFETY: the queue and fence are live; this is after Present.
    if fence.is_some_and(|fence| unsafe { host.queue().Signal(fence, value) }.is_ok()) {
        FG_PACE_SIGNALLED.store(value, Relaxed);
    }
}

/// Persistent Win32 auto-reset event handle for event-driven [`FG_PACE_FENCE`] waits.
struct PaceEvent(windows::Win32::Foundation::HANDLE);

// SAFETY: Win32 event HANDLE is free-threaded and kept for process lifetime in OnceLock.
unsafe impl Send for PaceEvent {}
// SAFETY: as above.
unsafe impl Sync for PaceEvent {}

static FG_PACE_EVENT: OnceLock<Option<PaceEvent>> = OnceLock::new();

fn pace_event() -> Option<windows::Win32::Foundation::HANDLE> {
    FG_PACE_EVENT
        .get_or_init(|| {
            // SAFETY: unnamed auto-reset event initially non-signaled.
            unsafe { windows::Win32::System::Threading::CreateEventW(None, false, false, None) }
                .ok()
                .filter(|h| !h.is_invalid())
                .map(PaceEvent)
        })
        .as_ref()
        .map(|e| e.0)
}

/// Whole-millisecond timeout for the event-driven pacer wait, capped at 250 ms.
/// Returns `None` for sub-millisecond remainders (< 1 ms) so we never force a
/// >= 1 ms blocking kernel wait that overshoots the deadline.
fn pacer_wait_ms(remaining: std::time::Duration) -> Option<u32> {
    let ms = remaining.as_millis();
    if ms == 0 {
        None
    } else {
        Some(ms.min(250) as u32)
    }
}

/// Waits for the card to have made the previous present's generated work
/// before this present's steps start (N23), bounded by [`plan::anchor_wait_cap`]
/// so the title's own picture stays strictly ahead of its next present at 2x,
/// 3x, 4x. Only while frame generation is on; the interval is smoothed from the
/// title's present steps ([`plan::clamp_step`]).
fn pace_present() {
    if !calls().framegen_on {
        return;
    }
    let now = std::time::Instant::now();
    let interval = {
        let mut last = PACE_LAST.lock().unwrap_or_else(|e| e.into_inner());
        let mut interval = PACE_INTERVAL.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(last) = last.replace(now) {
            let step = plan::clamp_step(now.duration_since(last));
            *interval = (*interval + step) / 2;
        }
        *interval
    };
    let Some(fence) = FG_PACE_FENCE.get() else { return };
    let value = FG_PACE_SIGNALLED.load(Relaxed);
    if value == 0 {
        return;
    }
    let each = FG_FRAMES_ASKED.load(Relaxed).max(1);
    let cap = plan::anchor_wait_cap(interval, each);
    let since = std::time::Instant::now();
    let event = pace_event();
    let mut armed = false;
    loop {
        // SAFETY: the fence is live.
        if unsafe { fence.GetCompletedValue() } >= value {
            break;
        }
        let Some(remaining) = cap.checked_sub(since.elapsed()) else {
            break;
        };
        if remaining.is_zero() {
            break;
        }
        if let Some(ms) = pacer_wait_ms(remaining) {
            if let Some(ev) = event {
                if !armed {
                    // Clear any stale signal left by an earlier timed-out wait before arming.
                    // SAFETY: valid Win32 auto-reset event handle and live fence.
                    let _ = unsafe { windows::Win32::System::Threading::ResetEvent(ev) };
                    armed = unsafe { fence.SetEventOnCompletion(value, ev) }.is_ok();
                }
                if armed {
                    // SAFETY: live fence.
                    if unsafe { fence.GetCompletedValue() } >= value {
                        break;
                    }
                    // SAFETY: valid Win32 event handle.
                    unsafe { windows::Win32::System::Threading::WaitForSingleObject(ev, ms) };
                    continue;
                }
            }
            std::thread::sleep(std::time::Duration::from_micros(500));
        } else {
            std::hint::spin_loop();
        }
    }
}

/// When the present call of a frame [`present_begins`] began begins: `None`
/// without frame generation (nothing is timed then).
pub(crate) fn present_called(presenting: &Option<Presenting>) -> Option<std::time::Instant> {
    if presenting.is_some() && pace_from_made() {
        pace_present();
    }
    presenting.is_some().then(std::time::Instant::now)
}

/// The present call that began at `called` returned.
pub(crate) fn present_returned(called: Option<std::time::Instant>) {
    if let Some(called) = called {
        let took = called.elapsed().as_micros() as u64;
        TIMES[T_PRESENT].fetch_add(took, Relaxed);
        TIMES[T_PRESENT_LONGEST].fetch_max(took, Relaxed);
    }
}

unsafe extern "C" fn present_error(error: *const i32) {
    // SAFETY: the error for the call.
    let code = unsafe { error.as_ref() }.copied().unwrap_or(0);
    once!(warn, hresult = format_args!("{:#x}", code as u32), "DLSS Frame Generation: a present failed");
}

/// After our swap chain's Present: the frame's last marker, the next
/// frame's first, and what frame generation reports.
pub(crate) fn present_ends(presenting: Option<Presenting>) {
    let Some(Presenting { token, frame, snapshot, continuous }) = presenting else { return };
    snapshot_presented(snapshot.as_deref());
    let (Some(sl), Some(functions)) = (SL.get(), FUNCTIONS.get()) else { return };
    let (Some(marker), Some(get_state)) = (functions.pcl_set_marker, functions.dlssg_get_state) else { return };
    let began = std::time::Instant::now();
    // SAFETY: a marker for this frame's token.
    unsafe { marker(abi::PRESENT_END, token) };
    let mut calls = calls();
    // (With the title's markers its frame's begin sets the next one's, unless
    // it began already: then the present of this one is too late for it.)
    if !title_markers()
        && let Some(next) = frame_token(sl, frame.wrapping_add(1))
    {
        // SAFETY: as above, for the next frame.
        unsafe { marker(abi::SIMULATION_START, next) };
        calls.simulating = Some(frame.wrapping_add(1));
    }
    spent(T_MARKERS, began);
    if calls.framegen_on {
        let mut state = abi::DlssgState::default();
        let viewport = abi::ViewportHandle::new(VIEWPORT_FG);
        let asked = std::time::Instant::now();
        // SAFETY: a structure to fill, no options (no estimate asked).
        let code = unsafe { get_state(&viewport, &mut state, std::ptr::null()) };
        spent(T_STATE, asked);
        let state_sample =
            dlssg_result_ok(code).then_some((state.status, state.num_frames_actually_presented));
        SL_PRESENTS.store(
            recent_presents(SL_PRESENTS.load(Relaxed), continuous, state_sample),
            Relaxed,
        );
        if dlssg_result_ok(code) {
            if code == abi::RESULT_OUT_OF_VRAM {
                once!(
                    info,
                    estimated_vram_mb = state.estimated_vram_usage_in_bytes >> 20,
                    status = format_args!("{:#x}", state.status),
                    presented = state.num_frames_actually_presented,
                    "Streamline: slDLSSGGetState returned eWarnOutOfVRAM (39); keeping DLSS-G active with reported state"
                );
                dlss_out_of_memory();
            }
            record_vsync_support(state.is_vsync_support_available);
            FG_SHOWN.fetch_add(u64::from(state.num_frames_actually_presented), Relaxed);
            FG_SHOWN_ALL.fetch_add(u64::from(state.num_frames_actually_presented), Relaxed);
            // Count only frames Streamline actually generated, with a brief 5-present
            // post-rearm grace window so Alt-Tab recovery does not flicker to 1x (#157).
            let grace = REARM_GRACE
                .fetch_update(Relaxed, Relaxed, |n| Some(n.saturating_sub(1)))
                .unwrap_or(0);
            let extra = if state.num_frames_actually_presented >= 2 {
                REARM_GRACE.store(0, Relaxed);
                state.num_frames_actually_presented - 1
            } else if state.status == 0 && grace > 0 {
                FG_FRAMES_ASKED.load(Relaxed)
            } else {
                0
            };
            if extra > 0 {
                crate::overlay::perf::presented_more(u64::from(extra));
            }
            if track_stuck_1x(state.num_frames_actually_presented, state.status) {
                tracing::warn!(
                    threshold = STUCK_1X_THRESHOLD,
                    "DLSS Frame Generation: stuck at 1x for {} consecutive frames; scheduling 2-frame rearm",
                    STUCK_1X_THRESHOLD
                );
                dlssg_rearm();
            }
            // More generated frames possible than were asked for when it was
            // switched on, and more wanted: asked for at the next present.
            let generating = FG_FRAMES_ASKED.load(Relaxed);
            if generating > 0 && generating < frames_to_generate(u32::MAX) && state.num_frames_to_generate_max > generating {
                FG_RAISE.store(true, Relaxed);
            }
            let before = FG_STATUS.swap(state.status, Relaxed);
            if state.status != before {
                tracing::warn!(
                    status = format_args!("{:#x}", state.status),
                    "DLSS Frame Generation status changed (0 ok, 1 output too small, 2 Reflex not seen, 4 HDR format, 8 constants invalid, 16 back buffer index not asked)"
                );
            }
        }
        // The anchor for the next present's steps (N23): the card has made
        // this frame's generated work once this fence completes.
        if pace_from_made() {
            pace_signal();
        }
    }
    spent(T_AFTER, began);
}

/// Our swap chain's buffers are about to be made again: frame generation is
/// off until the next present with an upscaling (Streamline asks so).
pub(crate) fn resizing() {
    *SL_EARLIER.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *PACE_LAST.lock().unwrap_or_else(|e| e.into_inner()) = None;
    SL_PRESENTS.store(0, Relaxed);
    SL_SKIP_PREVIOUS.store(true, Relaxed);
    if !FG_READY.load(Acquire) || !SWAP_CHAIN_PROXIED.load(Acquire) {
        return;
    }
    let Some(set_options) = FUNCTIONS.get().and_then(|f| f.dlssg_set_options) else { return };
    let mut calls = calls();
    if calls.framegen_on {
        let options = abi::DlssgOptions::new(abi::DLSSG_OFF);
        let viewport = abi::ViewportHandle::new(VIEWPORT_FG);
        // SAFETY: filled options.
        unsafe { set_options(&viewport, &options) };
        calls.framegen_on = false;
        FG_ACTIVE.store(false, Release);
    }
}

/// `victory upscaler-check`: Streamline, DLSS and DLSS Frame Generation on
/// this PC, without the title. Always: the library loads (signature,
/// `slInit`) and says what this GPU supports. With `device`: the host device
/// is made and handed over (versions, the queue through the device proxy
/// for frame generation), DLSS's render sizes for `output` are listed, and
/// DLSS runs three times on stand-in textures of the sizes `mode` gives.
/// With `present` too: three seconds of presents in a window of ours, with
/// stand-in depth and motion vectors tagged, frame generation on. The lines
/// say what happened.
pub fn check(output: [u32; 2], device: bool, present: bool) -> Vec<String> {
    let mut lines = check_run(output, device, present);
    lines.extend(shut_down());
    lines
}

/// The host device was made for [`check`].
static CHECK_DEVICE: AtomicBool = AtomicBool::new(false);

/// The end of [`check`] with a device: frame generation off, our swap chain
/// let go, Streamline shut down (`slShutdown`), before the process ends.
/// Streamline's guide asks for the shutdown before the devices go. Without
/// it the process failed fast at its exit after `--present` (exit code
/// 0xC0000409, which some shells show as 9), with frame generation on and
/// its swap chain still up; with it the exit code is 0 (2026-11-27, SDK
/// 2.14.16). Nothing of Streamline is called afterwards.
/// `VICTORY_CHECK_TEARDOWN=0`: left out.
fn shut_down() -> Option<String> {
    if !CHECK_DEVICE.load(Relaxed) || std::env::var("VICTORY_CHECK_TEARDOWN").is_ok_and(|v| v.trim() == "0") {
        return None;
    }
    let (sl, host) = (SL.get()?, crate::host::host()?);
    resizing();
    host.drop_presenter();
    for ready in [&FG_READY, &DLSS_READY, &DLSS_RR_READY, &SWAP_CHAIN_PROXIED, &HUDLESS_WANTED] {
        ready.store(false, Release);
    }
    refresh_fg_camera_wanted();
    *SL_EARLIER.lock().unwrap_or_else(|e| e.into_inner()) = None;
    crate::rr::refresh_enabled();
    crate::rr::release_guides();
    *lock(&SUBMITTED) = None;
    lock(&HUD_SUBMITTED).clear();
    // SAFETY: initialised; nothing of it is in use or called from here on.
    let code = unsafe { (sl.shutdown)() };
    Some(format!("Streamline shut down: {} ({code})", abi::result_name(code)))
}

fn check_run(output: [u32; 2], device: bool, present: bool) -> Vec<String> {
    let mut lines = Vec::new();
    let mut asked = match Asked::from_env() {
        Ok(asked) => asked,
        Err(why) => return vec![why],
    };
    asked.dlss = true;
    // (`VICTORY_STREAMLINE_PRESENT=1` is for DLSS without frame generation.)
    asked.framegen = !asked.present_hook;
    let available = match load_and_init(&asked, false) {
        Ok(available) => available,
        Err(why) => return vec![format!("Streamline did not load from {}: {why}", asked.dir.display())],
    };
    lines.push(format!(
        "Streamline loaded from {}: DLSS {}, frame generation {} on this GPU",
        asked.dir.display(),
        if available.dlss { "supported" } else { "NOT supported" },
        if available.framegen {
            "supported"
        } else if asked.framegen {
            "NOT supported"
        } else {
            "not asked for (VICTORY_STREAMLINE_PRESENT=1)"
        }
    ));
    if !device {
        return lines;
    }
    let Some(host) = crate::host::host() else {
        lines.push("no host D3D12 device".into());
        return lines;
    };
    CHECK_DEVICE.store(true, Relaxed);
    let (dlss, framegen) = (DLSS_READY.load(Acquire), FG_READY.load(Acquire));
    lines.push(format!("device handed over: DLSS ready {dlss}, frame generation ready {framegen} (queue through Streamline's device proxy)"));
    let render = asked.mode.render_size(output);
    let camera = plan::Camera {
        jitter: [0.0, 0.0],
        motion_scale: [render[0] as f32, render[1] as f32],
        render,
        output,
        // (The far plane first, as the title names them.)
        near: 10_000.0,
        far: 0.15,
        fov_y: 1.0,
        reset: true,
        flags: plan::FFX_HIGH_DYNAMIC_RANGE | plan::FFX_DEPTH_INVERTED | plan::FFX_AUTO_EXPOSURE,
    };
    let device = &host.device;
    let made = (|| -> windows::core::Result<_> {
        use windows::Win32::Graphics::Dxgi::Common::*;
        let depth = texture(device, render, DXGI_FORMAT_D32_FLOAT, D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL, SHADER_READ)?;
        let motion = texture(device, render, DXGI_FORMAT_R16G16_FLOAT, D3D12_RESOURCE_FLAG_NONE, SHADER_READ)?;
        let colour = texture(device, render, DXGI_FORMAT_R16G16B16A16_FLOAT, D3D12_RESOURCE_FLAG_NONE, SHADER_READ)?;
        let out = texture(device, output, DXGI_FORMAT_R16G16B16A16_FLOAT, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, UNORDERED)?;
        let base = texture(device, output, DXGI_FORMAT_R8G8B8A8_UNORM, D3D12_RESOURCE_FLAG_NONE, 0)?;
        Ok((depth, motion, colour, out, base))
    })();
    let (depth, motion, colour, out, base) = match made {
        Ok(made) => made,
        Err(e) => {
            lines.push(format!("stand-in textures not made: {e}"));
            return lines;
        }
    };
    if dlss {
        // (Known once the first evaluation asked for them.)
        let sizes = || -> String {
            let calls = calls();
            let sizes: Vec<String> = calls
                .optimal
                .iter()
                .filter(|(o, _, _)| *o == output)
                .map(|&(_, m, s)| format!("{} {:?}", plan::sl_mode_name(m), s))
                .collect();
            if sizes.is_empty() { "?".into() } else { sizes.join(", ") }
        };
        let mut textures: Textures = Default::default();
        textures[COLOUR] = Some((colour, SHADER_READ));
        textures[DEPTH] = Some((depth.clone(), SHADER_READ));
        textures[MOTION] = Some((motion.clone(), SHADER_READ));
        textures[OUTPUT] = Some((out, UNORDERED));
        // (`VICTORY_STREAMLINE_PRESENT=1`: DLSS alone, with a present through
        // Streamline's proxy of our swap chain after each upscaling, more of
        // them than Streamline waits for a present.)
        let hooked = present && asked.present_hook && !framegen;
        for round in 0..if hooked { 120 } else { 3 } {
            if hooked && round > 0 {
                host.present_planes(&base, 0, None, round);
            }
            let id = NEXT_ID.fetch_add(1, Relaxed) + 1;
            let list = match host.new_list() {
                Ok(list) => list,
                Err(e) => {
                    lines.push(format!("no command list: {e}"));
                    return lines;
                }
            };
            let recorded = record(list.list.as_raw(), &textures, &camera, 1.0, id, false);
            list.close();
            host.execute_sync_internal(&list);
            // SAFETY: a plain query.
            let removed = unsafe { device.GetDeviceRemovedReason() };
            match (recorded, removed) {
                (Ok(r), Ok(())) if round == 0 => lines.push(format!(
                    "DLSS ran on the GPU: {render:?} -> {output:?} as {} (optimal {:?}); render sizes for {output:?}: {}",
                    plan::sl_mode_name(r.mode),
                    r.optimal,
                    sizes()
                )),
                (Ok(_), Ok(())) => {}
                (Err(why), _) => {
                    lines.push(format!("DLSS did not run: {why}"));
                    return lines;
                }
                (_, Err(e)) => {
                    lines.push(format!("the device was removed after DLSS ran: {e}"));
                    return lines;
                }
            }
        }
        lines.push(if hooked {
            format!(
                "DLSS ran 120 times on stand-in textures with a present after each; our swap chain is {}Streamline's proxy of it (VICTORY_STREAMLINE_PRESENT=1); the device is fine",
                if PRESENT_HOOKED.load(Relaxed) { "" } else { "NOT " }
            )
        } else {
            "DLSS ran three times on stand-in textures; the device is fine".into()
        });
    }
    if present && framegen {
        CHECKING.store(true, Relaxed);
        let (on, shown) = (FG_ON_ALL.load(Relaxed), FG_SHOWN_ALL.load(Relaxed));
        // A stand-in for the colour without the interface, tagged as the
        // copies in front of the title's interface composite are: ours, a
        // copy's destination, of the back buffer's size and format.
        let copy = {
            use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM;
            texture(device, output, DXGI_FORMAT_R8G8B8A8_UNORM, D3D12_RESOURCE_FLAG_NONE, COPY_DEST).ok()
        };
        let tagged = HUD_COUNTS[HUD_TAGGED].load(Relaxed);
        for frame in 1..=180u64 {
            let id = NEXT_ID.fetch_add(1, Relaxed) + 1;
            *SUBMITTED.lock().unwrap_or_else(|e| e.into_inner()) = Some(Noted {
                id,
                depth: Source::Fixed(depth.clone(), SHADER_READ),
                motion: Source::Fixed(motion.clone(), SHADER_READ),
                camera,
                view: None,
                frame_ms: 16.7,
            });
            if let Some(copy) = &copy {
                lock(&HUD_SUBMITTED).push(Copied { id: frame, target: base.as_raw() as usize, texture: copy.clone() });
            }
            host.present_planes(&base, 0, None, frame);
            std::thread::sleep(std::time::Duration::from_millis(16));
        }
        crate::host::settle_for_fence();
        lines.push(format!(
            "frame generation: 180 presents, {} with it on, {} frames shown by it, {} presents tagged with a colour without the interface, status {:#x} (0 is fine){}",
            FG_ON_ALL.load(Relaxed) - on,
            FG_SHOWN_ALL.load(Relaxed) - shown,
            HUD_COUNTS[HUD_TAGGED].load(Relaxed) - tagged,
            FG_STATUS.load(Relaxed),
            if SWAP_CHAIN_PROXIED.load(Relaxed) { "" } else { "; the swap chain is NOT Streamline's proxy" }
        ));
        // SAFETY: a plain query.
        if let Err(e) = unsafe { device.GetDeviceRemovedReason() } {
            lines.push(format!("the device was removed while presenting: {e}"));
        }
    } else if present {
        lines.push("frame generation is not ready: no presents tried".into());
    }
    lines
}

const SHADER_READ: u32 = 0xc0;
const UNORDERED: u32 = 0x8;
const COPY_DEST: u32 = 0x400;

/// A stand-in texture for [`check`] (its contents are whatever the memory held).
fn texture(
    device: &ID3D12Device,
    size: [u32; 2],
    format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
    flags: D3D12_RESOURCE_FLAGS,
    state: u32,
) -> windows::core::Result<ID3D12Resource> {
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Alignment: 0,
        Width: u64::from(size[0]),
        Height: size[1],
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: format,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
        Flags: flags,
    };
    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: plain texture creation.
    unsafe {
        device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATES(state as i32), None, &mut made)?
    };
    made.ok_or_else(windows::core::Error::empty)
}

/// For the frame-rate line.
pub(crate) fn line(frames: f64) {
    let gate_counts = gate::counts();
    if let Some((on, off, failed, hudless)) = fsr::line_counts() {
        tracing::info!(
            "FSR 3 frame generation: {on} presents with it on ({hudless} with the colour without the interface), {off} off, {failed} prepare dispatches failed; by the frame rate {} switches, {} presents held off",
            gate_counts.0,
            gate_counts.1
        );
    }
    let Some(plan) = PLAN.get() else { return };
    let [done, failed, forwarded, on, off, shown] =
        [&EVALUATED, &FAILED, &FORWARDED, &FG_ON, &FG_OFF, &FG_SHOWN].map(|c| c.swap(0, Relaxed));
    if plan.dlss || forwarded > 0 {
        tracing::info!(
            "DLSS per frame: {:.2} upscalings by DLSS ({:.2} of them with the scene jittered), {:.2} failed, {:.2} left to the \
             title's FidelityFX ({} by DLSS so far)",
            done as f64 / frames,
            JITTERED.swap(0, Relaxed) as f64 / frames,
            failed as f64 / frames,
            forwarded as f64 / frames,
            EVALUATED_ALL.load(Relaxed)
        );
    }
    if plan.dlss_rr {
        let (rr_used, rr_fell_back, rr_switches) = crate::rr::line_counts();
        if rr_used + rr_fell_back > 0 {
            tracing::info!(
                "DLSS Ray Reconstruction: {rr_used} evaluated, {rr_fell_back} fell back to SR, {rr_switches} switches (keep_sr={}, ready={})",
                crate::rr::keep_sr_with_rr(),
                crate::rr::ready()
            );
        }
    }
    if plan.framegen {
        let (missed, all) = (TITLE_MARKERS_MISSED.swap(0, Relaxed), TITLE_MARKERS_ALL.swap(0, Relaxed));
        tracing::info!(
            "DLSS Frame Generation: {on} presents with it on, {off} off, {shown} frames shown by it (status {:#x}, {} generated \
             a frame asked); latency markers set where the title does it: {} of {all} (VICTORY_FRAMEGEN_MARKERS={}){}{}; by the frame rate {} switches, {} presents held off",
            FG_STATUS.load(Relaxed),
            FG_FRAMES_ASKED.load(Relaxed),
            all - missed.min(all),
            u8::from(title_markers()),
            if FG_READY.load(Relaxed) && SWAP_CHAIN_PROXIED.load(Relaxed) { "" } else { "; not running (see above)" },
            // A second in which one frame is shown for each present is read against this: with another
            // program's window in front the generation is not shown.
            if window_in_front() { "; our window in front" } else { "; another window in front" },
            gate_counts.0,
            gate_counts.1
        );
        // Where the time of a frame goes in Streamline's calls.
        let t: Vec<u64> = TIMES.iter().map(|t| t.swap(0, Relaxed)).collect();
        if on + off > 0 {
            let ms = |slot: usize| t[slot] as f64 / 1000.0 / frames;
            tracing::info!(
                "DLSS Frame Generation, time per frame: the presenting thread {:.2} ms before the present call, {:.2} ms in it (the longest {:.1} ms), {:.2} ms after it; of those {:.2} ms in the latency markers and {:.2} ms asking frame generation's state; an upscaling recorded in {:.2} ms ({:.2} ms of it waiting for the lock it shares with the present); the copy of the colour without the interface recorded in {:.3} ms",
                ms(T_BEFORE),
                ms(T_PRESENT),
                t[T_PRESENT_LONGEST] as f64 / 1000.0,
                ms(T_AFTER),
                ms(T_MARKERS),
                ms(T_STATE),
                ms(T_UPSCALE),
                ms(T_UPSCALE_LOCK),
                ms(T_COPY)
            );
        }
        // Every tenth line (about ten seconds): the colour without the
        // interface, where the title draws the interface into the frame.
        static LINES: AtomicU32 = AtomicU32::new(0);
        if hudless_wanted() && LINES.fetch_add(1, Relaxed) % 10 == 9 {
            let [copies, tagged, missing, composites, again, others] = [0, 1, 2, 3, 4, 5].map(|i| HUD_COUNTS[i].swap(0, Relaxed));
            tracing::info!(
                "DLSS Frame Generation, colour without the interface, last ten lines: {copies} copies in front of the title's interface composite, {tagged} presents tagged with one, {missing} presents with frame generation on had none; {composites} interface composite draws into a presented texture ({again} after a copy in their list), {others} draws of other pipelines into one"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_generation_is_left_a_sixteenth_of_the_budget_within_its_bounds() {
        let mb = |n: u64| n << 20;
        assert_eq!(framegen_reserve_of(mb(3000)), mb(256)); // a 4 GB card's budget
        assert_eq!(framegen_reserve_of(mb(5600)), mb(350)); // 8 GB
        assert_eq!(framegen_reserve_of(mb(11_013)), mb(512)); // 12 GB
        assert_eq!(framegen_reserve_of(mb(28_400)), mb(512)); // 32 GB
    }

    #[test]
    fn fg_pace_made_is_on_unless_zero() {
        assert!(pace_from_made_value(None));
        assert!(pace_from_made_value(Some("1")));
        assert!(pace_from_made_value(Some("")));
        assert!(pace_from_made_value(Some("on")));
        assert!(!pace_from_made_value(Some("0")));
        assert!(!pace_from_made_value(Some(" 0 ")));
    }

    #[test]
    fn the_budget_comes_down_in_steps_for_dlss_and_no_further_than_the_most() {
        let mut shed = 0;
        let mut steps = 0;
        while let Some(next) = dlss_shed_next(shed) {
            assert_eq!(next - shed, DLSS_SHED_STEP);
            shed = next;
            steps += 1;
        }
        assert_eq!((shed, steps), (DLSS_SHED_MOST, 4));
    }

    #[test]
    fn submitted_inputs_keep_their_snapshot_until_released() {
        use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R16G16_FLOAT, DXGI_FORMAT_R32G8X24_TYPELESS};

        let mut device = None;
        // SAFETY: WARP and the out pointer are for this test.
        unsafe {
            let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).unwrap();
            let adapter: IDXGIAdapter = factory.EnumWarpAdapter().unwrap();
            D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &mut device).unwrap();
        }
        let device: ID3D12Device = device.unwrap();
        let depth = texture(
            &device,
            [64, 64],
            DXGI_FORMAT_R32G8X24_TYPELESS,
            D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL,
            SHADER_READ,
        )
        .unwrap();
        let motion = texture(&device, [64, 64], DXGI_FORMAT_R16G16_FLOAT, D3D12_RESOURCE_FLAG_NONE, SHADER_READ).unwrap();
        let first = fg_snapshot(&device, [&depth, &motion]).unwrap();
        let submitted = Source::Snapshot(first.clone(), 0);
        let original_copy = first.textures[0].as_raw();
        assert_ne!(original_copy, depth.as_raw());
        drop(first);

        let next = fg_snapshot(&device, [&depth, &motion]).unwrap();
        assert_ne!(next.textures[0].as_raw(), original_copy);
        let (submitted_depth, state) = submitted.current();
        assert_eq!(submitted_depth.as_raw(), original_copy);
        assert_eq!(state, COPY_DEST);
        drop(submitted_depth);
        drop(submitted);

        let reused = fg_snapshot(&device, [&depth, &motion]).unwrap();
        assert_eq!(reused.textures[0].as_raw(), original_copy);

        // A dropped recording releases its pending snapshot immediately.
        let id = u64::MAX;
        pending().push(Noted {
            id,
            depth: Source::Snapshot(reused.clone(), 0),
            motion: Source::Snapshot(reused, 1),
            camera: plan::Camera {
                jitter: [0.0; 2],
                motion_scale: [1.0; 2],
                render: [64; 2],
                output: [64; 2],
                near: 0.15,
                far: 1000.0,
                fov_y: 1.0,
                reset: false,
                flags: 0,
            },
            view: None,
            frame_ms: 16.0,
        });
        let under_recording = fg_snapshot(&device, [&depth, &motion]).unwrap();
        assert_ne!(under_recording.textures[0].as_raw(), original_copy);
        discard_pending(id);
        let reused = fg_snapshot(&device, [&depth, &motion]).unwrap();
        assert_eq!(reused.textures[0].as_raw(), original_copy);

        // A size change cannot release a texture that an earlier Present can
        // still read, even after the CPU drops its last reference to that frame.
        reused.retire_after.store(1, Release);
        let earlier = Arc::downgrade(&reused);
        drop(reused);
        let larger_depth = texture(
            &device,
            [128, 64],
            DXGI_FORMAT_R32G8X24_TYPELESS,
            D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL,
            SHADER_READ,
        )
        .unwrap();
        let different = fg_snapshot(&device, [&larger_depth, &motion]).unwrap();
        assert_ne!(different.textures[0].as_raw(), original_copy);
        assert!(earlier.upgrade().is_some());
    }

    #[test]
    fn dlssg_result_accepts_ok_and_out_of_vram_warning() {
        assert!(dlssg_result_ok(0));
        assert!(dlssg_result_ok(abi::RESULT_OUT_OF_VRAM));
        assert!(!dlssg_result_ok(1));
        assert!(!dlssg_result_ok(-1));
    }

    #[test]
    fn track_stuck_1x_triggers_rearm_after_threshold_and_resets_on_fg() {
        STUCK_1X_RUN.store(0, Relaxed);
        for _ in 0..(STUCK_1X_THRESHOLD - 1) {
            assert!(!track_stuck_1x(1, 0));
        }
        // A normal 2x frame resets the streak.
        assert!(!track_stuck_1x(2, 0));
        assert_eq!(STUCK_1X_RUN.load(Relaxed), 0);
        // Reaching the exact threshold triggers once and resets.
        for _ in 0..(STUCK_1X_THRESHOLD - 1) {
            assert!(!track_stuck_1x(1, 0));
        }
        assert!(track_stuck_1x(1, 0));
        assert_eq!(STUCK_1X_RUN.load(Relaxed), 0);
        // Non-zero status does not advance stuck-1x counter.
        assert!(!track_stuck_1x(1, 2));
        assert_eq!(STUCK_1X_RUN.load(Relaxed), 0);
    }

    #[test]
    fn vsync_support_flag_tracks_streamline_state() {
        VSYNC_SUPPORTED.store(0, Relaxed);
        assert_eq!(dlssg_vsync_supported(), None);
        record_vsync_support(0);
        assert_eq!(dlssg_vsync_supported(), Some(false));
        record_vsync_support(1);
        assert_eq!(dlssg_vsync_supported(), Some(true));
        VSYNC_SUPPORTED.store(0, Relaxed);
    }

    #[test]
    fn rr_view_to_clip_rh_and_pre_exposure_helpers() {
        let proj = view_to_clip_rh([10000.0, 0.15], 1.0, 16.0 / 9.0, true).unwrap();
        assert_eq!(proj[2][3], -1.0);
        assert!(proj[0][0] > 0.0 && proj[1][1] > 0.0);
        assert!(plan::invert(&proj).is_some());
        assert!(view_to_clip_rh([0.0, 100.0], 1.0, 1.5, true).is_none());
        assert_eq!(sanitize_pre_exposure(0.0), 1.0);
        assert_eq!(sanitize_pre_exposure(-2.0), 1.0);
        assert_eq!(sanitize_pre_exposure(f32::NAN), 1.0);
        assert_eq!(sanitize_pre_exposure(2.5), 2.5);
        note_dispatch_sizes([1707, 960], [2560, 1440]);
        assert_eq!(dispatch_sizes(), Some([1707, 960, 2560, 1440]));
    }

    #[test]
    fn pacer_wait_ms_sub_ms_remainder_does_not_round_up_to_one_ms() {
        use std::time::Duration;
        assert_eq!(pacer_wait_ms(Duration::ZERO), None);
        assert_eq!(pacer_wait_ms(Duration::from_micros(1)), None);
        assert_eq!(pacer_wait_ms(Duration::from_micros(999)), None);
        assert_eq!(pacer_wait_ms(Duration::from_millis(1)), Some(1));
        assert_eq!(pacer_wait_ms(Duration::from_micros(15_900)), Some(15));
        assert_eq!(pacer_wait_ms(Duration::from_millis(500)), Some(250));
    }

    #[test]
    fn continuous_interval_and_recent_presents_window() {
        let skip = AtomicBool::new(true);
        // First frame after reset is skipped even if reset == false.
        assert!(!continuous_interval(&skip, false));
        // Subsequent steady frames are continuous.
        assert!(continuous_interval(&skip, false));
        let h1 = recent_presents(0, true, Some((0, 2)));
        assert_eq!(h1, 2);
        let h2 = recent_presents(h1, true, Some((0, 4)));
        assert_eq!(h2, (2 << 8) | 4);
        // A reset frame clears both the current interval and the next interval.
        assert!(!continuous_interval(&skip, true));
        assert_eq!(recent_presents(h2, false, Some((0, 2))), 0);
        assert!(!continuous_interval(&skip, false));
        assert!(continuous_interval(&skip, false));
        // Non-zero status clears history.
        assert_eq!(recent_presents(h2, true, Some((2, 2))), 0);
    }

    #[test]
    fn fg_camera_moving_point_maps_and_round_trips_clip_to_clip() {
        const NEAR: f32 = 0.2;
        const FAR: f32 = 900.0;
        const FOV_RAD: f32 = std::f32::consts::FRAC_PI_3;
        let base_camera = plan::Camera {
            jitter: [0.0, 0.0],
            motion_scale: [1280.0, 720.0],
            render: [1280, 720],
            output: [1920, 1080],
            near: NEAR,
            far: FAR,
            fov_y: FOV_RAD,
            reset: false,
            flags: plan::FFX_DEPTH_INVERTED | plan::FFX_HIGH_DYNAMIC_RANGE,
        };
        let make_view = |at: [f32; 3], yaw: f32| -> FgView {
            let (s, c) = yaw.sin_cos();
            let v2w = [
                [c, 0.0, -s, 0.0],
                [0.0, 1.0, 0.0, 0.0],
                [s, 0.0, c, 0.0],
                [at[0], at[1], at[2], 1.0],
            ];
            let rr_view = crate::rr::View {
                world_to_view: plan::IDENTITY,
                view_to_world: v2w,
                position: at,
                scale: [1.0, 1.0],
            };
            FgView::of_rr_view(&rr_view, &base_camera).expect("valid camera")
        };
        let seen = |view: &FgView, pt: [f64; 3]| -> [f64; 3] {
            let p = [pt[0], pt[1], pt[2], 1.0];
            let mul_v = |m: &M4, v: [f64; 4]| {
                [0, 1, 2, 3].map(|j| (0..4).map(|k| v[k] * m[k][j]).sum::<f64>())
            };
            let clip = mul_v(&view.to_clip, mul_v(&view.from_world, p));
            [clip[0] / clip[3], clip[1] / clip[3], clip[2] / clip[3]]
        };
        let through = |m: &abi::Float4x4, v: [f64; 3]| -> [f64; 3] {
            let p = [v[0], v[1], v[2], 1.0];
            let out = [0, 1, 2, 3].map(|j| (0..4).map(|k| p[k] * f64::from(m[k][j])).sum::<f64>());
            [out[0] / out[3], out[1] / out[3], out[2] / out[3]]
        };

        let earlier = make_view([10.0, 2.0, 5.0], 0.10);
        let now = make_view([10.6, 2.0, 4.1], 0.14);
        let (fg_cam, anew) = fg_camera_step(Some(Some(earlier)), Some(now));
        assert!(!anew);
        let mut constants = base_camera.constants([1.0, 1.0], [1.0, 1.0]);
        assert!(apply_fg_camera(&mut constants, fg_cam.as_ref(), anew));
        assert_ne!(constants.clip_to_prev_clip, plan::IDENTITY);
        assert_eq!(constants.reset, abi::FALSE);

        let point = [12.0, 3.0, -20.0];
        let (was, is) = (seen(&earlier, point), seen(&now, point));
        assert!(is[0].abs() < 1.0 && is[1].abs() < 1.0 && (0.0..1.0).contains(&is[2]));
        assert!((was[0] - is[0]).abs() > 0.01);
        for (got, want) in through(&constants.clip_to_prev_clip, is).into_iter().zip(was) {
            assert!((got - want).abs() < 1e-3, "clip_to_prev_clip: {got} vs {want}");
        }
        for (got, want) in through(&constants.prev_clip_to_clip, was).into_iter().zip(is) {
            assert!((got - want).abs() < 1e-3, "prev_clip_to_clip: {got} vs {want}");
        }
        assert_eq!(constants.camera_pos, [10.6, 2.0, 4.1]);
        assert_eq!(constants.camera_up, [0.0, 1.0, 0.0]);
        assert!((constants.camera_right[0] - 0.14f32.cos()).abs() < 1e-6);
        assert!((constants.camera_fwd[2] + 0.14f32.cos()).abs() < 1e-6);
        assert_eq!(constants.camera_view_to_clip[2][3], -1.0);

        // First frame & Some <-> None transitions mark anew (reset = TRUE) with identity transforms.
        let (first_cam, first_anew) = fg_camera_step(None, Some(now));
        assert!(first_anew && first_cam.is_some_and(|c| c.earlier.is_none()));
        let mut c_first = base_camera.constants([1.0, 1.0], [1.0, 1.0]);
        assert!(apply_fg_camera(&mut c_first, first_cam.as_ref(), first_anew));
        assert_eq!(c_first.reset, abi::TRUE);
        assert_eq!(c_first.clip_to_prev_clip, plan::IDENTITY);
        assert_eq!(c_first.prev_clip_to_clip, plan::IDENTITY);

        let (gone_cam, gone_anew) = fg_camera_step(Some(Some(now)), None);
        assert!(gone_anew && gone_cam.is_none());
        let mut c_gone = base_camera.constants([1.0, 1.0], [1.0, 1.0]);
        assert!(!apply_fg_camera(&mut c_gone, gone_cam.as_ref(), gone_anew));
        assert_eq!(c_gone.reset, abi::TRUE);
        assert_eq!(c_gone.clip_to_prev_clip, plan::IDENTITY);

        let (steady_none, none_anew) = fg_camera_step(Some(None), None);
        assert!(!none_anew && steady_none.is_none());
    }
}
