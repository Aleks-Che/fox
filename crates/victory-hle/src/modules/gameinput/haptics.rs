//! DualSense USB actuator haptics (`VICTORY_DS_HAPTICS`, opt-in: `auto` or
//! `1`; unset/`0` = off): forwards the title's `PadHaptics` software submix
//! (effect route 7) to channels 3 and 4 of the DualSense's 4-channel USB audio
//! endpoint ("Speakers (DualSense Wireless Controller)") via WASAPI shared mode.
//!
//! A hook with its own 17-byte trampoline in front of the mixer's per-group
//! output step (`0x4E59960`, build 1.0.2.1 only) copies the `PadHaptics` group's
//! 2 channels x 256 floats per mixer frame into a bounded ring buffer (~85 ms).
//! A background player thread interleaves those stereo frames onto channels 3
//! and 4 (keeping the pad speaker on channels 1 and 2 silent).
//!
//! Opt-in & guarded:
//! - `VICTORY_DS_HAPTICS=auto|1|0` (default: off when unset).
//! - `VICTORY_HAPTICS_GAIN_DB=<dB>` (default `+8.0` dB; live updates clamped to `-24..=24` dB).
//! - `VICTORY_HAPTICS_LOG=1` (logs group state once and periodic frame/peak counters).
//! - Guarded by both build 1.0.2.1's BLAKE3 hash prefix (`b99f876b74d4a77f`) and
//!   the exact 17-byte position-independent function prologue at `0x4E59960`.
//!
//! Ported from `lobomfz/VIctory-xmem#273` (`crates/victory-loader/src/haptics.rs`,
//! commit `f9b5585`) via `larp-main`
//! (`crates/larp-hle/src/modules/gameinput/haptics.rs`), GPL-3.0-or-later.

#[cfg(windows)]
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

/// First 16 hex digits of build 1.0.2.1's BLAKE3 hash (`game_scarlett_master.exe`).
const BUILD_1_0_2_1: &str = "b99f876b74d4a77f";

/// The mixer's per-group output step (title RVA) and its first 17 bytes
/// (`push rsi; push rdi; push rbx; sub rsp, 0xa0; mov rsi, [rcx+0x7b0]`, all
/// position independent).
const OUTPUT_STEP: usize = 0x04E5_9960;
const OUTPUT_PROLOGUE: [u8; 17] = [
    0x56, 0x57, 0x53, 0x48, 0x81, 0xEC, 0xA0, 0x00, 0x00, 0x00, 0x48, 0x8B, 0xB1, 0xB0, 0x07, 0x00,
    0x00,
];
/// The mix group manager (pointer, title RVA) and the `PadHaptics` group's
/// index (u16, field of the audio engine object at `0x14AA31D00`).
const MANAGER: usize = 0x0A92_4088;
const PAD_HAPTICS_ID: usize = 0x0AA3_6944;
/// In the manager: group count (u32) and groups array pointer.
const GROUP_COUNT: usize = 0x14;
const GROUPS: usize = 0x18;
const GROUP_SIZE: usize = 0x820;
/// In a mix group: channel buffer pointers, channel count, output object, send count.
const GROUP_BUFFERS: usize = 0x670;
const GROUP_CHANNELS: usize = 0x7D0;
const GROUP_OUTPUT: usize = 0x7B0;
const GROUP_SENDS: usize = 0x7CC;

/// Samples per channel in one title mixer frame.
const FRAME: usize = 256;
/// Expected mixer and DualSense USB audio sample rate (Hz).
const RATE: u32 = 48_000;
/// Ring capacity in stereo frames (~85 ms); older audio drops beyond it.
const RING: usize = 4096;
/// Maximum backlog kept ahead of the WASAPI player (~43 ms).
const BACKLOG: usize = 2048;
/// Default haptic gain in dB (+14/+20 dB clips in-game peaks; +8 dB tracks cleanly).
const DEFAULT_GAIN_DB: f32 = 8.0;

static IMAGE: AtomicUsize = AtomicUsize::new(0);
static TRAMPOLINE: AtomicUsize = AtomicUsize::new(0);
static HOOKED: AtomicBool = AtomicBool::new(false);
static PLAYER_STARTED: AtomicBool = AtomicBool::new(false);
static ACTIVE: AtomicBool = AtomicBool::new(false);
static LIVE_DISABLED: AtomicBool = AtomicBool::new(false);
static STOPPING: AtomicBool = AtomicBool::new(false);
static LOG: AtomicBool = AtomicBool::new(false);
static DESCRIBED: AtomicBool = AtomicBool::new(false);
/// Linear gain stored as `f32::to_bits`.
static GAIN: AtomicU32 = AtomicU32::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HapticsSetting {
    Off,
    Auto,
    ForceOn,
}

/// Parses `VICTORY_DS_HAPTICS` (strictly opt-in: unset / empty / `0` / `off` = `Off`).
pub(super) fn parse_haptics_setting(raw: Option<&str>) -> HapticsSetting {
    let Some(val) = raw.map(str::trim) else {
        return HapticsSetting::Off;
    };
    if val.is_empty()
        || val == "0"
        || val.eq_ignore_ascii_case("off")
        || val.eq_ignore_ascii_case("false")
        || val.eq_ignore_ascii_case("no")
    {
        return HapticsSetting::Off;
    }
    if val.eq_ignore_ascii_case("auto") {
        return HapticsSetting::Auto;
    }
    if val == "1"
        || val.eq_ignore_ascii_case("on")
        || val.eq_ignore_ascii_case("true")
        || val.eq_ignore_ascii_case("yes")
    {
        return HapticsSetting::ForceOn;
    }
    HapticsSetting::Off
}

/// Returns `true` when `build_hash` matches build 1.0.2.1.
pub(super) fn build_matches(build_hash: &str) -> bool {
    build_hash.starts_with(BUILD_1_0_2_1)
}

/// Returns `true` when `bytes` begins with the exact 17-byte `OUTPUT_PROLOGUE`.
pub(super) fn prologue_matches(bytes: &[u8]) -> bool {
    bytes.len() >= OUTPUT_PROLOGUE.len() && bytes[..OUTPUT_PROLOGUE.len()] == OUTPUT_PROLOGUE
}

/// Encodes an x86-64 14-byte indirect absolute jump (`jmp qword ptr [rip+0]; dq to`).
pub(super) fn encode_abs_jump(to: usize) -> [u8; 14] {
    let mut j = [0xFF, 0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    j[6..].copy_from_slice(&(to as u64).to_le_bytes());
    j
}

/// Parses `VICTORY_HAPTICS_GAIN_DB` into linear amplitude scale (clamped to `-24..=24` dB).
pub(super) fn parse_gain_linear(raw: Option<&str>) -> f32 {
    let db = raw
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|db| db.is_finite())
        .unwrap_or(DEFAULT_GAIN_DB)
        .clamp(-24.0, 24.0);
    10f32.powf(db / 20.0)
}

fn gain_from_env() -> f32 {
    parse_gain_linear(std::env::var("VICTORY_HAPTICS_GAIN_DB").ok().as_deref())
}

/// Stereo frames flowing from the title's mixer thread to the WASAPI player.
struct Ring {
    data: Box<[[f32; 2]]>,
    start: usize,
    len: usize,
    /// Diagnostic counters: mixer frames seen, frames dropped, pre-gain peak.
    frames: u64,
    dropped: u64,
    peak: f32,
}

impl Ring {
    fn new(capacity: usize) -> Self {
        Self {
            data: vec![[0.0; 2]; capacity].into_boxed_slice(),
            start: 0,
            len: 0,
            frames: 0,
            dropped: 0,
            peak: 0.0,
        }
    }

    fn push(&mut self, left: &[f32], right: &[f32]) {
        let cap = self.data.len();
        for (&l, &r) in left.iter().zip(right) {
            if self.len == cap {
                self.start = (self.start + 1) % cap;
                self.len -= 1;
                self.dropped += 1;
            }
            self.data[(self.start + self.len) % cap] = [l, r];
            self.len += 1;
            self.peak = self.peak.max(l.abs()).max(r.abs());
        }
        self.frames += 1;
    }

    /// Pops up to `out.len()` stereo frames, returning the number popped.
    fn pop_into(&mut self, out: &mut [[f32; 2]]) -> usize {
        let n = out.len().min(self.len);
        let cap = self.data.len();
        for (i, o) in out[..n].iter_mut().enumerate() {
            *o = self.data[(self.start + i) % cap];
        }
        self.start = (self.start + n) % cap;
        self.len -= n;
        n
    }

    /// Drops the oldest frames beyond `max` to bound haptic latency.
    fn trim(&mut self, max: usize) {
        if self.len > max {
            let extra = self.len - max;
            self.start = (self.start + extra) % self.data.len();
            self.len = max;
            self.dropped += extra as u64;
        }
    }

    fn clear(&mut self) {
        self.start = 0;
        self.len = 0;
    }
}

static RING_STATE: Mutex<Option<Ring>> = Mutex::new(None);

fn lock() -> std::sync::MutexGuard<'static, Option<Ring>> {
    RING_STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Discards buffered `PadHaptics` samples (called when in-game Vibration &
/// Haptics Strength drops to zero so buffered audio cannot replay on unmute).
pub(super) fn clear_pending() {
    if let Some(ring) = lock().as_mut() {
        ring.clear();
    }
}

/// Writes `frames` (stereo, before gain) into `out` (interleaved `channels`
/// floats per frame) on channels 3 and 4; all other channels are zeroed.
fn interleave(frames: &[[f32; 2]], gain: f32, channels: usize, out: &mut [f32]) {
    out.fill(0.0);
    if channels < 4 {
        return;
    }
    for (frame, o) in frames.iter().zip(out.chunks_exact_mut(channels)) {
        o[2] = (frame[0] * gain).clamp(-1.0, 1.0);
        o[3] = (frame[1] * gain).clamp(-1.0, 1.0);
    }
}

/// Resolves the live `PadHaptics` mix group address once the title creates it.
///
/// # Safety
/// The title's build 1.0.2.1 image must be mapped at `base`.
#[cfg(windows)]
unsafe fn pad_haptics_group(base: usize) -> Option<usize> {
    // SAFETY: build 1.0.2.1 globals inside the mapped image; the mixer owns its groups.
    unsafe {
        let manager = std::ptr::read_volatile((base + MANAGER) as *const usize);
        if manager == 0 {
            return None;
        }
        let id = std::ptr::read_volatile((base + PAD_HAPTICS_ID) as *const u16);
        let count = std::ptr::read_volatile((manager + GROUP_COUNT) as *const u32);
        let groups = std::ptr::read_volatile((manager + GROUPS) as *const usize);
        (id != 0xFFFF && u32::from(id) < count && groups != 0)
            .then(|| groups + usize::from(id) * GROUP_SIZE)
    }
}

/// Hook entry placed in front of the mixer's per-group output step (`0x4E59960`).
#[cfg(windows)]
unsafe extern "system" fn output_step(group: usize) -> usize {
    let feedback = super::Feedback::current();
    if feedback.enabled() && ACTIVE.load(Ordering::Relaxed) {
        let base = IMAGE.load(Ordering::Relaxed);
        // SAFETY: title's live mix group on its mixer thread.
        unsafe {
            if pad_haptics_group(base) == Some(group) {
                take(group, feedback);
            }
        }
    }
    let original = TRAMPOLINE.load(Ordering::Relaxed);
    // SAFETY: our trampoline runs the displaced 17-byte prologue and jumps back.
    unsafe {
        std::mem::transmute::<usize, unsafe extern "system" fn(usize) -> usize>(original)(group)
    }
}

/// Copies one 256-sample stereo frame from the `PadHaptics` group into the ring.
///
/// # Safety
/// `group` must be the live `PadHaptics` mix group during its output step.
#[cfg(windows)]
unsafe fn take(group: usize, feedback: super::Feedback) {
    // SAFETY: group fields and channel float buffers of length `FRAME`.
    unsafe {
        let channels = std::ptr::read_volatile((group + GROUP_CHANNELS) as *const u32) as usize;
        let buffers = (group + GROUP_BUFFERS) as *const *const f32;
        if LOG.load(Ordering::Relaxed) && !DESCRIBED.swap(true, Ordering::Relaxed) {
            tracing::info!(
                group = format_args!("{group:#x}"),
                channels,
                output = format_args!(
                    "{:#x}",
                    std::ptr::read_volatile((group + GROUP_OUTPUT) as *const usize)
                ),
                sends = std::ptr::read_volatile((group + GROUP_SENDS) as *const u32),
                "haptics: first PadHaptics frame"
            );
        }
        if channels == 0 {
            return;
        }
        let left = *buffers;
        let right = if channels >= 2 { *buffers.add(1) } else { left };
        if left.is_null() || right.is_null() {
            return;
        }
        let left = std::slice::from_raw_parts(left, FRAME);
        let right = std::slice::from_raw_parts(right, FRAME);
        if let Some(ring) = lock().as_mut()
            && feedback.allows()
        {
            ring.push(left, right);
        }
    }
}

/// Starts the WASAPI player thread and enables ring capture once.
#[cfg(windows)]
fn start_player() {
    if STOPPING.load(Ordering::Acquire) || PLAYER_STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    *lock() = Some(Ring::new(RING));
    ACTIVE.store(true, Ordering::Release);
    if let Err(e) = std::thread::Builder::new()
        .name("victory-haptics".into())
        .spawn(player::run)
    {
        ACTIVE.store(false, Ordering::Release);
        PLAYER_STARTED.store(false, Ordering::Release);
        tracing::warn!(error = %e, "haptics: the player thread did not start");
        return;
    }
    tracing::info!(
        gain_db = format_args!(
            "{:.1}",
            20.0 * f32::from_bits(GAIN.load(Ordering::Relaxed)).log10()
        ),
        log = LOG.load(Ordering::Relaxed),
        "haptics: PadHaptics submix streaming to DualSense actuators (VICTORY_DS_HAPTICS, VICTORY_HAPTICS_GAIN_DB, VICTORY_HAPTICS_LOG)"
    );
}

#[cfg(windows)]
static WAKE_SEQ: Mutex<u64> = Mutex::new(0);
#[cfg(windows)]
static WAKE: Condvar = Condvar::new();

#[cfg(windows)]
fn wake_seq() -> u64 {
    *WAKE_SEQ
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(windows)]
fn wake_player() {
    let mut seq = WAKE_SEQ
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *seq = seq.wrapping_add(1);
    WAKE.notify_all();
}

#[cfg(windows)]
fn wait_for_retry(since_seq: u64, timeout: std::time::Duration) {
    let guard = WAKE_SEQ
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _ = WAKE.wait_timeout_while(guard, timeout, |seq| {
        *seq == since_seq && !STOPPING.load(Ordering::Acquire)
    });
}

/// Called when a PlayStation pad connects after launch so USB PadHaptics starts
/// automatically from standby (or wakes a running player immediately on replug).
#[cfg(windows)]
pub(super) fn on_playstation_connected() {
    if HOOKED.load(Ordering::Acquire)
        && !STOPPING.load(Ordering::Acquire)
        && !LIVE_DISABLED.load(Ordering::Acquire)
    {
        start_player();
        wake_player();
    }
}

/// Updates the USB actuator gain live in dB (clamped to `-24..=24` dB).
pub(super) fn set_gain_db(db: f32) {
    if !db.is_finite() {
        return;
    }
    let linear = 10f32.powf(db.clamp(-24.0, 24.0) / 20.0);
    GAIN.store(linear.to_bits(), Ordering::Relaxed);
}

/// Whether the PadHaptics mixer hook is installed (so live toggling is available).
#[cfg(windows)]
pub(super) fn is_hooked() -> bool {
    HOOKED.load(Ordering::Acquire)
}

/// Applies a live USB PadHaptics mode (`"0"`, `"1"`, or `"auto"`). Returns
/// `false` if the mixer hook was not installed at startup.
#[cfg(windows)]
pub(super) fn set_live_mode(mode: &str) -> bool {
    if !HOOKED.load(Ordering::Acquire) || STOPPING.load(Ordering::Acquire) {
        return false;
    }
    match parse_haptics_setting(Some(mode)) {
        HapticsSetting::Off => {
            LIVE_DISABLED.store(true, Ordering::Release);
            ACTIVE.store(false, Ordering::Release);
            if let Some(ring) = lock().as_mut() {
                ring.clear();
            }
        }
        HapticsSetting::ForceOn => {
            LIVE_DISABLED.store(false, Ordering::Release);
            if PLAYER_STARTED.load(Ordering::Acquire) {
                ACTIVE.store(true, Ordering::Release);
            } else {
                start_player();
            }
        }
        HapticsSetting::Auto => {
            LIVE_DISABLED.store(false, Ordering::Release);
            if super::playstation::present() {
                if PLAYER_STARTED.load(Ordering::Acquire) {
                    ACTIVE.store(true, Ordering::Release);
                } else {
                    start_player();
                }
            } else {
                ACTIVE.store(false, Ordering::Release);
                if let Some(ring) = lock().as_mut() {
                    ring.clear();
                }
            }
        }
    }
    true
}

/// Stops ring capture and signals the WASAPI player thread to stop on exit.
/// Safe and idempotent when called repeatedly or when haptics was never started.
#[cfg(windows)]
pub(super) fn stop() {
    STOPPING.store(true, Ordering::Release);
    ACTIVE.store(false, Ordering::Release);
    if let Some(ring) = lock().as_mut() {
        ring.clear();
    }
    wake_player();
}

#[cfg(all(windows, test))]
pub(super) fn player_started_for_test() -> bool {
    PLAYER_STARTED.load(Ordering::Acquire)
}

#[cfg(all(windows, test))]
pub(super) fn reset_for_test() {
    STOPPING.store(false, Ordering::Release);
    ACTIVE.store(false, Ordering::Release);
    LIVE_DISABLED.store(false, Ordering::Release);
}

/// Places the mixer hook in front of `0x4E59960` (with its own 17-byte
/// trampoline) and starts the WASAPI player when `VICTORY_DS_HAPTICS` asks for
/// it (`auto` or `1`; unset/`0` = off).
///
/// Guarded by build 1.0.2.1's BLAKE3 hash prefix and the exact 17-byte prologue.
/// Returns `true` if the hook is installed.
///
/// # Safety
/// The image of `size` bytes at `base` must stay mapped and no title thread may
/// be running yet.
#[cfg(windows)]
pub(super) unsafe fn install(build_hash: &str, base: usize, size: usize) -> bool {
    use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualProtect,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let setting = parse_haptics_setting(std::env::var("VICTORY_DS_HAPTICS").ok().as_deref());
    match setting {
        HapticsSetting::Off => {
            tracing::debug!(
                "haptics: disabled by default (set VICTORY_DS_HAPTICS=auto|1 to enable)"
            );
            return false;
        }
        HapticsSetting::Auto if !super::playstation::hid_pads_enabled() => {
            tracing::debug!("haptics: skipped because VICTORY_HID_PADS=0");
            return false;
        }
        HapticsSetting::Auto | HapticsSetting::ForceOn => {}
    }
    if !build_matches(build_hash) {
        tracing::warn!(
            build = &build_hash[..build_hash.len().min(16)],
            "haptics: skipping mixer hook (expected build 1.0.2.1)"
        );
        return false;
    }
    if base == 0
        || OUTPUT_STEP
            .checked_add(OUTPUT_PROLOGUE.len())
            .is_none_or(|end| end > size)
    {
        tracing::warn!("haptics: image too small for mixer output step 0x{OUTPUT_STEP:x}");
        return false;
    }
    let at = base + OUTPUT_STEP;
    // SAFETY: bounds checked above; caller guarantees `[base, base + size)` is mapped.
    let found = unsafe { std::slice::from_raw_parts(at as *const u8, OUTPUT_PROLOGUE.len()) };
    if !prologue_matches(found) {
        tracing::warn!(
            "haptics: not hooked, mixer output step prologue at 0x{OUTPUT_STEP:x} does not match build 1.0.2.1"
        );
        return false;
    }
    static INSTALLED: AtomicBool = AtomicBool::new(false);
    if INSTALLED.swap(true, Ordering::AcqRel) {
        return HOOKED.load(Ordering::Acquire);
    }

    LOG.store(
        super::playstation::env_flag("VICTORY_HAPTICS_LOG"),
        Ordering::Relaxed,
    );
    // SAFETY: fresh RWX page dedicated to the 31-byte trampoline.
    let trampoline = unsafe {
        VirtualAlloc(
            std::ptr::null(),
            64,
            MEM_COMMIT | MEM_RESERVE,
            PAGE_EXECUTE_READWRITE,
        )
    }
    .cast::<u8>();
    if trampoline.is_null() {
        INSTALLED.store(false, Ordering::Release);
        tracing::warn!("haptics: failed to allocate trampoline page");
        return false;
    }
    // SAFETY: our 64-byte allocation holds the 17-byte prologue + 14-byte return jump.
    unsafe {
        std::ptr::copy_nonoverlapping(OUTPUT_PROLOGUE.as_ptr(), trampoline, OUTPUT_PROLOGUE.len());
        let back = encode_abs_jump(at + OUTPUT_PROLOGUE.len());
        std::ptr::copy_nonoverlapping(
            back.as_ptr(),
            trampoline.add(OUTPUT_PROLOGUE.len()),
            back.len(),
        );
        FlushInstructionCache(
            GetCurrentProcess(),
            trampoline.cast(),
            OUTPUT_PROLOGUE.len() + back.len(),
        );
    }
    GAIN.store(gain_from_env().to_bits(), Ordering::Relaxed);
    TRAMPOLINE.store(trampoline as usize, Ordering::Relaxed);
    IMAGE.store(base, Ordering::Relaxed);

    let mut patch = [0x90u8; OUTPUT_PROLOGUE.len()];
    patch[..14].copy_from_slice(&encode_abs_jump(
        output_step as unsafe extern "system" fn(usize) -> usize as usize,
    ));
    let mut old = 0u32;
    // SAFETY: verified prologue bytes inside mapped image; no title thread runs yet.
    unsafe {
        if VirtualProtect(
            at as *const _,
            patch.len(),
            PAGE_EXECUTE_READWRITE,
            &mut old,
        ) == 0
        {
            INSTALLED.store(false, Ordering::Release);
            tracing::warn!("haptics: not hooked, mixer code page would not become writable");
            return false;
        }
        std::ptr::copy_nonoverlapping(patch.as_ptr(), at as *mut u8, patch.len());
        VirtualProtect(at as *const _, patch.len(), old, &mut old);
        FlushInstructionCache(GetCurrentProcess(), at as *const _, patch.len());
    }
    HOOKED.store(true, Ordering::Release);
    if setting == HapticsSetting::ForceOn || super::playstation::present() {
        start_player();
    } else {
        tracing::info!(
            "haptics: mixer hook ready in standby (will start when a PlayStation pad connects)"
        );
    }
    true
}

/// Plays the ring buffer on the DualSense's 4-channel USB WASAPI endpoint.
#[cfg(windows)]
mod player {
    use super::{BACKLOG, GAIN, LOG, RATE, STOPPING, interleave, lock};
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    use windows::Win32::Foundation::PROPERTYKEY;
    use windows::Win32::Media::Audio::{
        AUDCLNT_SHAREMODE_SHARED, DEVICE_STATE_ACTIVE, IAudioClient, IAudioRenderClient, IMMDevice,
        IMMDeviceEnumerator, MMDeviceEnumerator, eRender,
    };
    use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
        STGM_READ,
    };
    use windows::Win32::System::Variant::VT_LPWSTR;
    use windows::core::GUID;

    /// `PKEY_Device_FriendlyName`.
    const FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
        fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
        pid: 14,
    };
    /// Buffer requested from WASAPI (40 ms in 100 ns units) and target fill (25 ms).
    const BUFFER_HNS: i64 = 400_000;
    const TARGET_FRAMES: u32 = RATE / 1000 * 25;
    /// `WAVE_FORMAT_IEEE_FLOAT` and `WAVE_FORMAT_EXTENSIBLE`.
    const FLOAT_TAG: u16 = 3;
    const EXTENSIBLE_TAG: u16 = 0xFFFE;
    /// `KSDATAFORMAT_SUBTYPE_IEEE_FLOAT`.
    const FLOAT_SUBTYPE: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

    pub fn run() {
        // SAFETY: COM initialization on our dedicated background thread.
        if let Err(e) = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok() {
            tracing::warn!(error = %e, "haptics: COM initialization failed; not played");
            return;
        }
        let mut announced = false;
        while !STOPPING.load(Ordering::Acquire) {
            let before_probe = super::wake_seq();
            // SAFETY: COM calls with parameters built locally.
            match unsafe { find() } {
                Ok(Some((device, name))) => {
                    announced = false;
                    // SAFETY: valid active endpoint from `find()`.
                    if let Err(e) = unsafe { play(&device, &name) }
                        && !STOPPING.load(Ordering::Acquire)
                    {
                        tracing::warn!(
                            error = %e,
                            "haptics: playback stopped; looking for the controller again"
                        );
                    }
                }
                Ok(None) if !announced => {
                    tracing::warn!(
                        "haptics: no 4-channel DualSense USB audio endpoint found; retrying periodically"
                    );
                    announced = true;
                }
                Ok(None) => {}
                Err(e) => tracing::warn!(error = %e, "haptics: could not list audio endpoints"),
            }
            if let Some(ring) = lock().as_mut() {
                ring.clear();
            }
            if STOPPING.load(Ordering::Acquire) {
                break;
            }
            super::wait_for_retry(before_probe, Duration::from_secs(3));
        }
    }

    /// Whether a WASAPI friendly name belongs to a DualSense controller.
    pub(super) fn is_dualsense(name: &str) -> bool {
        name.contains("DualSense") || name.contains("Wireless Controller")
    }

    /// Selects the first matching DualSense endpoint whose probed channel count
    /// is 4, skipping non-DualSense endpoints and stale/stereo endpoints.
    pub(super) fn select_endpoint<D, E, I, F>(
        candidates: I,
        mut probe_channels: F,
    ) -> Option<(D, String)>
    where
        I: IntoIterator<Item = (D, String)>,
        F: FnMut(&D, &str) -> Result<u16, E>,
        E: std::fmt::Display,
    {
        for (device, name) in candidates {
            if !is_dualsense(&name) {
                continue;
            }
            match probe_channels(&device, &name) {
                Ok(4) => return Some((device, name)),
                Ok(channels) => {
                    tracing::debug!(
                        name,
                        channels,
                        "haptics: skipping non-4-channel controller endpoint"
                    );
                }
                Err(error) => {
                    tracing::debug!(
                        name,
                        %error,
                        "haptics: skipping unavailable controller endpoint"
                    );
                }
            }
        }
        None
    }

    /// Enumerates active WASAPI render endpoints and picks the DualSense's 4-channel device.
    unsafe fn find() -> windows::core::Result<Option<(IMMDevice, String)>> {
        // SAFETY: COM calls with owned outputs freed before returning.
        unsafe {
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let list = devices.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
            let count = list.GetCount()?;
            let mut candidates = Vec::with_capacity(count as usize);
            for i in 0..count {
                let Ok(device) = list.Item(i) else {
                    continue;
                };
                let Ok(store) = device.OpenPropertyStore(STGM_READ) else {
                    continue;
                };
                let Ok(mut value) = store.GetValue(&FRIENDLY_NAME) else {
                    continue;
                };
                let inner = &value.Anonymous.Anonymous;
                let name = if inner.vt == VT_LPWSTR && !inner.Anonymous.pwszVal.is_null() {
                    inner.Anonymous.pwszVal.to_string().unwrap_or_default()
                } else {
                    String::new()
                };
                let _ = PropVariantClear(&mut value);
                candidates.push((device, name));
            }
            Ok(select_endpoint(candidates, |device, _| {
                let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
                let format = client.GetMixFormat()?;
                if format.is_null() {
                    return Ok(0);
                }
                let channels = (*format).nChannels;
                CoTaskMemFree(Some(format as *const _));
                Ok::<u16, windows::core::Error>(channels)
            }))
        }
    }

    unsafe fn play(device: &IMMDevice, name: &str) -> windows::core::Result<()> {
        // SAFETY: COM calls on active device; render buffer written only between GetBuffer/ReleaseBuffer.
        unsafe {
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            let format = client.GetMixFormat()?;
            if format.is_null() {
                tracing::warn!(name, "haptics: controller returned null mix format; retrying");
                return Ok(());
            }
            let f = *format;
            let float = f.wFormatTag == FLOAT_TAG
                || (f.wFormatTag == EXTENSIBLE_TAG && f.cbSize >= 22 && {
                    // WAVEFORMATEXTENSIBLE: SubFormat at offset 24 (18-byte header + 6 bytes).
                    let sub = (format as *const u8)
                        .add(24)
                        .cast::<GUID>()
                        .read_unaligned();
                    sub == FLOAT_SUBTYPE
                });
            let channels = usize::from(f.nChannels);
            let rate = f.nSamplesPerSec;
            let bits = f.wBitsPerSample;
            let result =
                client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, BUFFER_HNS, 0, format, None);
            CoTaskMemFree(Some(format as *const _));
            result?;
            if !(float && bits == 32 || !float && bits == 16) {
                tracing::warn!(
                    bits,
                    float,
                    "haptics: controller mix format is neither 32-bit float nor 16-bit PCM; not played"
                );
                return Ok(());
            }
            if rate != RATE {
                tracing::warn!(
                    rate,
                    "haptics: controller rate is not 48 kHz; haptics will play off pitch"
                );
            }
            let size = client.GetBufferSize()?;
            let render: IAudioRenderClient = client.GetService()?;
            client.Start()?;
            let mut applied = super::super::Feedback::default();
            tracing::info!(
                name,
                channels,
                rate,
                bits,
                buffer = size,
                "haptics: playing on controller channels 3 and 4"
            );
            let target = TARGET_FRAMES.min(size);
            let mut frames = vec![[0f32; 2]; size as usize];
            let mut mixed = vec![0f32; size as usize * channels];
            let mut logged = Instant::now();
            let (mut played, mut starved) = (0u64, 0u64);
            while !STOPPING.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(3));
                if STOPPING.load(Ordering::Acquire) {
                    break;
                }
                // Reset the dedicated controller stream on any feedback generation
                // change so samples already submitted to WASAPI are discarded cleanly.
                let now = super::super::Feedback::current();
                if now != applied {
                    if applied.enabled() {
                        client.Stop()?;
                        client.Reset()?;
                    }
                    if now.enabled() {
                        client.Start()?;
                    }
                    applied = now;
                }
                if !applied.enabled() {
                    continue;
                }
                let padding = client.GetCurrentPadding()?;
                if padding >= target {
                    continue;
                }
                let want = (target - padding) as usize;
                let (got, stats) = {
                    let mut guard = lock();
                    let Some(ring) = guard.as_mut() else {
                        return Ok(());
                    };
                    ring.trim(BACKLOG);
                    let got = ring.pop_into(&mut frames[..want]);
                    let stats = (ring.frames, ring.dropped, ring.peak);
                    if LOG.load(Ordering::Relaxed) && logged.elapsed() >= Duration::from_secs(5) {
                        ring.frames = 0;
                        ring.dropped = 0;
                        ring.peak = 0.0;
                    }
                    (got, stats)
                };
                if got > 0 && applied.allows() {
                    let data = render.GetBuffer(got as u32)?;
                    let gain = f32::from_bits(GAIN.load(Ordering::Relaxed));
                    let out = &mut mixed[..got * channels];
                    interleave(&frames[..got], gain, channels, out);
                    if float {
                        std::ptr::copy_nonoverlapping(out.as_ptr(), data.cast::<f32>(), out.len());
                    } else {
                        let data = std::slice::from_raw_parts_mut(data.cast::<i16>(), out.len());
                        for (d, &s) in data.iter_mut().zip(out.iter()) {
                            *d = (s * 32767.0) as i16;
                        }
                    }
                    render.ReleaseBuffer(got as u32, 0)?;
                    played += got as u64;
                } else if padding == 0 {
                    starved += 1;
                }
                if LOG.load(Ordering::Relaxed) && logged.elapsed() >= Duration::from_secs(5) {
                    let secs = logged.elapsed().as_secs_f32();
                    tracing::info!(
                        mixer_frames_per_s = stats.0 as f32 / secs,
                        dropped = stats.1,
                        peak_db = 20.0 * stats.2.max(1e-9).log10(),
                        played_per_s = played as f32 / secs,
                        starved,
                        "haptics: levels"
                    );
                    logged = Instant::now();
                    played = 0;
                    starved = 0;
                }
            }
            let _ = client.Stop();
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn haptics_env_parser_is_strictly_opt_in_and_trims_whitespace() {
        assert_eq!(parse_haptics_setting(None), HapticsSetting::Off);
        assert_eq!(parse_haptics_setting(Some("")), HapticsSetting::Off);
        assert_eq!(parse_haptics_setting(Some("   ")), HapticsSetting::Off);
        assert_eq!(parse_haptics_setting(Some("0")), HapticsSetting::Off);
        assert_eq!(parse_haptics_setting(Some("0 ")), HapticsSetting::Off);
        assert_eq!(parse_haptics_setting(Some(" off ")), HapticsSetting::Off);
        assert_eq!(parse_haptics_setting(Some("FALSE")), HapticsSetting::Off);
        assert_eq!(parse_haptics_setting(Some("bogus")), HapticsSetting::Off);
        assert_eq!(parse_haptics_setting(Some("auto")), HapticsSetting::Auto);
        assert_eq!(parse_haptics_setting(Some(" AUTO ")), HapticsSetting::Auto);
        assert_eq!(parse_haptics_setting(Some("1")), HapticsSetting::ForceOn);
        assert_eq!(parse_haptics_setting(Some("1 ")), HapticsSetting::ForceOn);
        assert_eq!(
            parse_haptics_setting(Some(" true ")),
            HapticsSetting::ForceOn
        );
    }

    #[test]
    fn build_hash_prologue_and_jump_guards_reject_mismatches() {
        assert!(build_matches(
            "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93"
        ));
        assert!(!build_matches("deadbeef00000000"));
        assert!(!build_matches(""));

        assert!(prologue_matches(&OUTPUT_PROLOGUE));
        assert!(!prologue_matches(&OUTPUT_PROLOGUE[..16]));
        let mut altered = OUTPUT_PROLOGUE;
        altered[16] ^= 0x01;
        assert!(!prologue_matches(&altered));

        let j = encode_abs_jump(0x1234_5678_9ABC_DEF0);
        assert_eq!(&j[..6], &[0xFF, 0x25, 0, 0, 0, 0]);
        assert_eq!(&j[6..], &0x1234_5678_9ABC_DEF0u64.to_le_bytes());
    }

    #[test]
    fn ring_keeps_order_and_drops_oldest() {
        let mut r = Ring::new(4);
        r.push(&[1.0, 2.0, 3.0], &[-1.0, -2.0, -3.0]);
        r.push(&[4.0, 5.0], &[-4.0, -5.0]);
        assert_eq!(r.dropped, 1);
        assert_eq!(r.frames, 2);
        assert_eq!(r.peak, 5.0);
        let mut out = [[0.0; 2]; 8];
        assert_eq!(r.pop_into(&mut out), 4);
        assert_eq!(
            out[..4],
            [[2.0, -2.0], [3.0, -3.0], [4.0, -4.0], [5.0, -5.0]]
        );
        assert_eq!(r.pop_into(&mut out), 0);
        r.push(&[1.0, 2.0, 3.0], &[0.0; 3]);
        r.trim(1);
        assert_eq!(r.pop_into(&mut out), 1);
        assert_eq!(out[0], [3.0, 0.0]);
        r.push(&[0.5], &[0.5]);
        r.clear();
        assert_eq!(r.pop_into(&mut out), 0);
    }

    #[test]
    fn interleaves_on_channels_3_and_4() {
        let mut out = [9.0f32; 8];
        interleave(&[[0.1, -0.2], [0.5, 0.9]], 2.0, 4, &mut out);
        assert_eq!(out, [0.0, 0.0, 0.2, -0.4, 0.0, 0.0, 1.0, 1.0]);
        // Fewer than 4 channels: stays silent.
        let mut out = [9.0f32; 4];
        interleave(&[[0.1, 0.2], [0.3, 0.4]], 1.0, 2, &mut out);
        assert_eq!(out, [0.0; 4]);
    }

    #[test]
    fn gain_parser_and_live_setter_scale_and_clamp() {
        let default_scale = 10f32.powf(DEFAULT_GAIN_DB / 20.0);
        assert!((parse_gain_linear(None) - default_scale).abs() < 1e-5);
        assert!((parse_gain_linear(Some("0")) - 1.0).abs() < 1e-5);
        assert!((parse_gain_linear(Some(" 6.0 ")) - 1.995_262).abs() < 1e-4);
        assert!((parse_gain_linear(Some("NaN")) - default_scale).abs() < 1e-5);

        set_gain_db(0.0);
        assert!((f32::from_bits(GAIN.load(Ordering::Relaxed)) - 1.0).abs() < 1e-5);
        set_gain_db(6.0);
        assert!((f32::from_bits(GAIN.load(Ordering::Relaxed)) - 1.995_262).abs() < 1e-4);
        set_gain_db(100.0);
        let max_scale = 10f32.powf(24.0 / 20.0);
        assert!((f32::from_bits(GAIN.load(Ordering::Relaxed)) - max_scale).abs() < 1e-4);
        set_gain_db(-100.0);
        let min_scale = 10f32.powf(-24.0 / 20.0);
        assert!((f32::from_bits(GAIN.load(Ordering::Relaxed)) - min_scale).abs() < 1e-5);
        set_gain_db(f32::NAN);
        set_gain_db(f32::INFINITY);
        assert!((f32::from_bits(GAIN.load(Ordering::Relaxed)) - min_scale).abs() < 1e-5);
    }

    #[cfg(windows)]
    #[test]
    fn endpoint_names_and_4ch_selection_skip_failing_and_stereo_endpoints() {
        assert!(player::is_dualsense(
            "Speakers (DualSense Wireless Controller)"
        ));
        assert!(player::is_dualsense("Speakers (Wireless Controller)"));
        assert!(!player::is_dualsense("Speakers (Realtek(R) Audio)"));

        let candidates = vec![
            (0u32, "Speakers (Realtek(R) Audio)".to_owned()),
            (1u32, "Speakers (Wireless Controller)".to_owned()),
            (2u32, "Headset (Wireless Controller)".to_owned()),
            (3u32, "Speakers (DualSense Wireless Controller)".to_owned()),
        ];
        let picked = player::select_endpoint(candidates, |&id, _| match id {
            1 => Err("AUDCLNT_E_DEVICE_INVALIDATED"),
            2 => Ok(2),
            3 => Ok(4),
            other => panic!("non-DualSense endpoint {other} should not be probed"),
        });
        assert_eq!(
            picked,
            Some((3u32, "Speakers (DualSense Wireless Controller)".to_owned()))
        );

        let none = player::select_endpoint(
            vec![
                (10u32, "Speakers (Wireless Controller)".to_owned()),
                (11u32, "Headset (DualSense Wireless Controller)".to_owned()),
            ],
            |&id, _| if id == 10 { Err("unavailable") } else { Ok(2) },
        );
        assert_eq!(none, None);
    }

    #[cfg(windows)]
    #[test]
    fn wake_player_interrupts_reconnect_wait_promptly() {
        use std::time::{Duration, Instant};

        let seq = wake_seq();
        let waker = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(20));
            wake_player();
        });
        let started = Instant::now();
        wait_for_retry(seq, Duration::from_secs(3));
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "retry wait should wake promptly on USB reconnect or shutdown"
        );
        waker.join().unwrap();
    }
}
