//! `gameinput.dll`: input devices from the host. Gamepads come from XInput
//! (host slots 0-3) and from Sony pads on raw HID (DualShock 4, DualSense,
//! DualSense Edge: [`hid`], in the slots XInput leaves free;
//! `VICTORY_HID_PADS=0`: XInput only); while none is connected, the keyboard
//! drives one stand-in gamepad (`FALLBACK_BUTTONS`). The keyboard is a device
//! of its own too (event-driven Raw Input by default; `VICTORY_RAW_KEYS=0`
//! reverts to polling). A poll thread turns host state into readings (a new
//! one per change) and runs device callbacks on connect and disconnect.
#![allow(non_snake_case)]
// Title code calls these through the objects, passing pointers the real API
// would trust.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::VecDeque;
use std::ffi::c_void;
use std::ops::Deref;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use super::xasync::{E_INVALIDARG, E_NOTIMPL};
use super::xgameruntime::{HRESULT, S_OK};
use crate::{HleExport, HleModule};

mod haptics;
mod hid;
pub mod menumouse;
mod playstation;
mod ps5_trigger;
mod taps;
#[cfg(any(windows, test))]
mod touchpad;

pub use playstation::DualSenseLoaderHooks;

/// The kind of device the player actively used last, for live auto-switching
/// button prompts (`VICTORY_PROMPTS=auto`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LastInput {
    /// A key, mouse button/wheel, or deliberate mouse movement (`>= 4` raw counts).
    KeyboardMouse,
    /// An Xbox / XInput host pad.
    Pad,
    /// A DualSense / DualSense Edge / DualShock 4 over native HID.
    PlayStationPad,
}

static LAST_INPUT: AtomicU8 = AtomicU8::new(0);

impl LastInput {
    const fn code(self) -> u8 {
        match self {
            Self::KeyboardMouse => 1,
            Self::Pad => 2,
            Self::PlayStationPad => 3,
        }
    }

    const fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::KeyboardMouse),
            2 => Some(Self::Pad),
            3 => Some(Self::PlayStationPad),
            _ => None,
        }
    }
}

/// Records the most recent deliberate input device kind.
pub(crate) fn note_input(input: LastInput) {
    LAST_INPUT.store(input.code(), Ordering::Relaxed);
}

/// Returns the device kind the player last interacted with (`None` until first input).
pub fn last_input() -> Option<LastInput> {
    LastInput::from_code(LAST_INPUT.load(Ordering::Relaxed))
}

/// Notes raw mouse motion (`dx`, `dy`), switching [`last_input`] to
/// [`LastInput::KeyboardMouse`] only when movement reaches at least 4 counts
/// (filtering desk bumps / sensor jitter while playing on gamepad).
pub fn note_mouse_raw(dx: i32, dy: i32) {
    if dx.saturating_abs().saturating_add(dy.saturating_abs()) >= 4 {
        note_input(LastInput::KeyboardMouse);
    }
}

/// Returns `true` if any XInput controller is currently connected on slots 0..4.
/// Used at startup so auto-switching prompts pick Xbox icons as the initial movie.
pub fn xinput_connected() -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Input::XboxController::{XINPUT_STATE, XInputGetState};
        for slot in 0..4u32 {
            // SAFETY: plain-data struct zeroed and filled by XInputGetState.
            let mut state: XINPUT_STATE = unsafe { std::mem::zeroed() };
            if unsafe { XInputGetState(slot, &mut state) } == 0 {
                return true;
            }
        }
        false
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Registered callback invoked on edge-triggered `VK_F9` (`0x78`) to toggle
/// the performance HUD overlay without coupling `victory-hle` to in-progress
/// overlay internals.
static PERF_OVERLAY_TOGGLE: AtomicUsize = AtomicUsize::new(0);

/// Registers the callback invoked when the player presses `F9`.
pub fn set_perf_overlay_toggle(f: fn()) {
    PERF_OVERLAY_TOGGLE.store(f as usize, Ordering::Release);
}

fn invoke_perf_overlay_toggle() {
    let ptr = PERF_OVERLAY_TOGGLE.load(Ordering::Acquire);
    if ptr != 0 {
        // SAFETY: stored by `set_perf_overlay_toggle` from a valid `fn()`.
        let f: fn() = unsafe { std::mem::transmute(ptr) };
        f();
    }
}

/// Edge-triggered `VK_F9` (`0x78`) toggle; strips `F9` from keys sent to the title.
fn perf_key_with(mut keys: Vec<KeyState>, held_flag: &AtomicBool, on_press: impl FnOnce()) -> Vec<KeyState> {
    const F9: u8 = 0x78;
    let held = keys.iter().any(|k| k.virtual_key == F9);
    if held_flag.swap(held, Ordering::Relaxed) != held && held {
        on_press();
    }
    keys.retain(|k| k.virtual_key != F9);
    keys
}

fn perf_key(keys: Vec<KeyState>) -> Vec<KeyState> {
    static HELD: AtomicBool = AtomicBool::new(false);
    perf_key_with(keys, &HELD, invoke_perf_overlay_toggle)
}

/// Whether a PlayStation pad (DualSense, DualSense Edge, or DualShock 4) is
/// currently present over raw HID.
pub fn playstation_pad_present() -> bool {
    playstation::present()
}

/// Whether PlayStation capacitive touchpad world-map navigation should install
/// the `mapmouse` camera hooks even without `VICTORY_MAP_MOUSE`.
pub(crate) fn playstation_touchpad_map_enabled() -> bool {
    playstation::touchpad_map_enabled()
}

/// Registers Wave 2 `victory-loader` callbacks (`ps5_rumble::set_active`,
/// `vehicle_notch::set_active`, `vehicle_notch::set_pad`) and immediately syncs
/// the current active state to them.
pub fn register_dualsense_loader_hooks(hooks: DualSenseLoaderHooks) {
    playstation::register_loader_hooks(hooks);
}

/// Registers the `victory-loader::ps5_rumble::set_active` callback and syncs current state.
pub fn set_ps5_rumble_callback(cb: fn(bool)) {
    playstation::set_ps5_rumble_callback(cb);
}

/// Registers the `victory-loader::vehicle_notch::set_active` callback and syncs current state.
pub fn set_vehicle_notch_callback(cb: fn(bool)) {
    playstation::set_vehicle_notch_callback(cb);
}

/// Registers the `victory-loader::vehicle_notch::set_pad` callback.
pub fn set_vehicle_notch_pad_callback(cb: fn(usize)) {
    playstation::set_vehicle_notch_pad_callback(cb);
}

/// Whether the PS5 single-strength rumble curve should be active right now.
pub fn ps5_rumble_active() -> bool {
    playstation::triggers_enabled()
}

/// Whether the PS5 R2 vehicle notch producer should be active right now.
pub fn vehicle_notch_active() -> bool {
    playstation::triggers_enabled()
}

/// Last live pad object pointer observed by the pad-apply hook (0 if none yet).
pub fn vehicle_notch_pad() -> usize {
    playstation::last_pad_object()
}

/// Whether `VICTORY_DS_TRIGGERS` asks for startup trigger / rumble / notch hooks.
pub fn dualsense_triggers_hooks_enabled() -> bool {
    playstation::triggers_hooks_enabled()
}

/// Whether `VICTORY_PAD_EFFECTS_LOG=1` is set (for Wave 2 `vehicle_notch::install`).
pub fn pad_effects_log_enabled() -> bool {
    playstation::pad_effects_log_enabled()
}

/// Installs the DualSense adaptive-trigger and dynamic light bar `.data` slot
/// hook (`0x65F1CF0` -> `0xC16250`, build 1.0.2.1 only) and a console control
/// handler so Ctrl+C / close releases active triggers cleanly.
///
/// Opt-in: returns `false` without touching memory when `VICTORY_DS_TRIGGERS`
/// and `VICTORY_DS_LIGHTBAR=dynamic` are both unset, or on any non-1.0.2.1 build.
///
/// # Safety
/// `base` must be the mapped title image of `size` bytes, and no title thread
/// may be executing yet.
pub unsafe fn install_trigger_hooks(build_hash: &str, base: usize, size: usize) -> bool {
    #[cfg(windows)]
    {
        // SAFETY: caller's guarantee on the mapped image before title threads start.
        let installed = unsafe { ps5_trigger::install_hook(build_hash, base, size) };
        if installed {
            install_console_ctrl_handler();
        }
        installed
    }
    #[cfg(not(windows))]
    {
        let _ = (build_hash, base, size);
        false
    }
}

/// Installs the DualSense WASAPI haptics mixer hook (`0x4E59960` with its own
/// 17-byte trampoline, build 1.0.2.1 only) and a console control handler.
///
/// Opt-in: returns `false` without touching memory when `VICTORY_DS_HAPTICS`
/// is unset or `0`, or on any non-1.0.2.1 build / prologue mismatch.
///
/// # Safety
/// `base` must be the mapped title image of `size` bytes, and no title thread
/// may be executing yet.
pub unsafe fn install_haptics_hooks(build_hash: &str, base: usize, size: usize) -> bool {
    #[cfg(windows)]
    {
        // SAFETY: caller's guarantee on the mapped image before title threads start.
        let installed = unsafe { haptics::install(build_hash, base, size) };
        if installed {
            install_console_ctrl_handler();
        }
        installed
    }
    #[cfg(not(windows))]
    {
        let _ = (build_hash, base, size);
        false
    }
}

/// Installs both DualSense trigger/light bar hooks and WASAPI haptics hooks
/// (each opt-in and guarded for build 1.0.2.1).
///
/// # Safety
/// `base` must be the mapped title image of `size` bytes, and no title thread
/// may be executing yet.
pub unsafe fn install_dualsense_hooks(build_hash: &str, base: usize, size: usize) {
    // SAFETY: forwarded from caller.
    unsafe {
        let _ = install_trigger_hooks(build_hash, base, size);
        let _ = install_haptics_hooks(build_hash, base, size);
    }
}

/// Stops rumble and releases DualSense adaptive trigger resistance (`0x05`) on
/// all open PlayStation pads before process exit.
pub fn stop_playstation_rumble() -> bool {
    #[cfg(windows)]
    {
        hid::devices::stop_all()
    }
    #[cfg(not(windows))]
    {
        playstation::begin_release();
        false
    }
}

/// Updates the DualSense/DS4 light bar colour live (`None` or `"dynamic"`
/// returns control to the title's live PS5 light bar effects).
pub fn set_dualsense_lightbar(spec: Option<&str>) {
    playstation::set_live_lightbar(spec);
}

/// Updates the DualSense 5-LED player indicator bar live (`None` restores env).
pub fn set_dualsense_player_leds(spec: Option<&str>) {
    playstation::set_live_player_leds(spec);
}

/// Updates DualSense adaptive trigger intensity live (`"strong"`, `"medium"`,
/// `"weak"`, or `"off"`).
pub fn set_dualsense_trigger_intensity(spec: &str) {
    playstation::set_live_trigger_intensity(spec);
}

/// Toggles USB PadHaptics live (`"0"`, `"1"`, or `"auto"`). Returns `false` if
/// the mixer hook was not installed at startup.
pub fn set_dualsense_haptics(mode: &str) -> bool {
    #[cfg(windows)]
    {
        haptics::set_live_mode(mode)
    }
    #[cfg(not(windows))]
    {
        let _ = mode;
        false
    }
}

/// Whether the PadHaptics mixer hook is installed for live toggling.
pub fn dualsense_haptics_live() -> bool {
    #[cfg(windows)]
    {
        haptics::is_hooked()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Updates the USB PadHaptics actuator gain live in dB (clamped to `-24..=24` dB).
pub fn set_dualsense_haptics_gain_db(db: f32) {
    haptics::set_gain_db(db);
}

/// Releases DualSense adaptive triggers (`0x05`), stops rumble motors on all
/// open PlayStation and XInput pads, and stops USB PadHaptics streaming.
/// Safe and idempotent from any exit path (`lifecycle::end`, `kernel::exit`, crashes).
pub fn shutdown() {
    #[cfg(windows)]
    {
        haptics::stop();
        let _ = hid::devices::stop_all();
        host::stop_xinput_rumble();
    }
    #[cfg(not(windows))]
    {
        playstation::begin_release();
    }
}

#[cfg(windows)]
fn install_console_ctrl_handler() {
    static INSTALLED: std::sync::Once = std::sync::Once::new();
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetConsoleCtrlHandler(
            handler: Option<unsafe extern "system" fn(u32) -> i32>,
            add: i32,
        ) -> i32;
    }
    unsafe extern "system" fn on_ctrl(ctrl_type: u32) -> i32 {
        // CTRL_C_EVENT (0), CTRL_BREAK_EVENT (1), CTRL_CLOSE_EVENT (2).
        if ctrl_type <= 2 {
            shutdown();
            victory_gpu::pipeline::save_pipeline_cache();
        }
        0 // FALSE: continue to default handler after pads and cache are flushed.
    }
    INSTALLED.call_once(|| {
        // SAFETY: valid process-lifetime console control handler.
        unsafe {
            SetConsoleCtrlHandler(Some(on_ctrl), 1);
        }
    });
}

/// The documented errors.
pub const DEVICE_DISCONNECTED: HRESULT = 0x838A_0001_u32 as i32;
pub const DEVICE_NOT_FOUND: HRESULT = 0x838A_0002_u32 as i32;
pub const READING_NOT_FOUND: HRESULT = 0x838A_0003_u32 as i32;
pub const REFERENCE_TOO_OLD: HRESULT = 0x838A_0004_u32 as i32;
const E_NOINTERFACE: HRESULT = 0x8000_4002_u32 as i32;

/// Input kinds (bits) our devices have.
const KEYBOARD_KIND: u32 = 0x10;
const GAMEPAD_KIND: u32 = 0x4_0000;
/// Device status of a connected device: connected, input enabled.
const STATUS_CONNECTED: u32 = 0x3;
const ASYNC_ENUMERATION: u32 = 1;

/// Gamepad buttons; the title maps each bit to one of its pad buttons.
const MENU: u32 = 0x1;
const VIEW: u32 = 0x2;
const A: u32 = 0x4;
const B: u32 = 0x8;
const X: u32 = 0x10;
const Y: u32 = 0x20;
const UP: u32 = 0x40;
const DOWN: u32 = 0x80;
const LEFT: u32 = 0x100;
const RIGHT: u32 = 0x200;
const LEFT_SHOULDER: u32 = 0x400;
const RIGHT_SHOULDER: u32 = 0x800;
const LEFT_STICK: u32 = 0x1000;
const RIGHT_STICK: u32 = 0x2000;

/// Devices: host pad slots, the keyboard's stand-in pad, the keyboard.
const PADS: usize = 4;
const FALLBACK: usize = PADS;
const KEYBOARD: usize = PADS + 1;
const DEVICES: usize = PADS + 2;

/// Readings kept per device for next/previous lookups.
const HISTORY: usize = 256;
const POLL: Duration = Duration::from_millis(8);

/// The keyboard's stand-in gamepad (virtual key, button); README lists it.
/// Sticks: W/A/S/D left, I/J/K/L right; triggers Z and C.
const FALLBACK_BUTTONS: [(u8, u32); 14] = [
    (0x1B, MENU), // Esc
    (0x09, VIEW), // Tab
    (0x0D, A),    // Enter
    (0x08, B),    // Backspace
    (b'X', X),
    (b'Y', Y),
    (0x26, UP), // arrows
    (0x28, DOWN),
    (0x25, LEFT),
    (0x27, RIGHT),
    (b'Q', LEFT_SHOULDER),
    (b'E', RIGHT_SHOULDER),
    (b'F', LEFT_STICK),
    (b'H', RIGHT_STICK),
];

/// A gamepad reading: triggers 0 to 1, sticks -1 to 1 (up positive).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct PadState {
    buttons: u32,
    left_trigger: f32,
    right_trigger: f32,
    left_x: f32,
    left_y: f32,
    right_x: f32,
    right_y: f32,
}

impl PadState {
    /// Whether any button is held or any trigger/stick is pushed past the
    /// stick-drift threshold (`0.25`).
    fn pressed(&self) -> bool {
        self.buttons != 0
            || [
                self.left_trigger,
                self.right_trigger,
                self.left_x,
                self.left_y,
                self.right_x,
                self.right_y,
            ]
            .iter()
            .any(|v| v.abs() > 0.25)
    }
}

/// The pads' readings written to a file, and played back from one, for test
/// runs nobody sits at: `VICTORY_INPUT_RECORD=<file>` writes every change of
/// a pad's reading with the milliseconds since the first poll;
/// `VICTORY_INPUT_REPLAY=<file>` gives the title those readings at those
/// times instead of the pads'. A line is `ms slot -` (no pad) or
/// `ms slot buttons lt rt lx ly rx ry`, all in hex (the floats' bits). In a
/// replayed file a line `wait` holds the readings until the file
/// `<file>.go` exists; the times after it count from that moment.
mod padtape {
    use super::{PADS, PadState};
    use std::io::Write;
    use std::sync::{Mutex, OnceLock};
    use std::time::Instant;

    pub(super) type Pads = [Option<PadState>; PADS];

    pub(super) struct Record {
        file: std::fs::File,
        last: Option<Pads>,
    }

    pub(super) struct Replay {
        /// `None`: a `wait` line.
        steps: Vec<Option<(u64, usize, Option<PadState>)>>,
        at: usize,
        now: Pads,
        /// The milliseconds the times of the steps count from.
        from: u64,
        go: std::path::PathBuf,
        asked: u64,
    }

    fn start() -> Instant {
        static START: OnceLock<Instant> = OnceLock::new();
        *START.get_or_init(Instant::now)
    }

    pub(super) fn parse_line(text: &str) -> Option<(u64, usize, Option<PadState>)> {
        let mut words = text.split_whitespace();
        let ms = u64::from_str_radix(words.next()?, 16).ok()?;
        let slot = usize::from_str_radix(words.next()?, 16)
            .ok()
            .filter(|&s| s < PADS)?;
        let rest: Vec<u32> = words
            .map_while(|w| u32::from_str_radix(w, 16).ok())
            .collect();
        let pad = (rest.len() == 7).then(|| PadState {
            buttons: rest[0],
            left_trigger: f32::from_bits(rest[1]),
            right_trigger: f32::from_bits(rest[2]),
            left_x: f32::from_bits(rest[3]),
            left_y: f32::from_bits(rest[4]),
            right_x: f32::from_bits(rest[5]),
            right_y: f32::from_bits(rest[6]),
        });
        Some((ms, slot, pad))
    }

    impl Replay {
        pub(super) fn from_text(text: &str, go: std::path::PathBuf) -> Self {
            let steps: Vec<_> = text
                .lines()
                .filter_map(|l| {
                    if l.trim() == "wait" {
                        Some(None)
                    } else {
                        parse_line(l).map(Some)
                    }
                })
                .collect();
            Replay {
                steps,
                at: 0,
                now: [None; PADS],
                from: 0,
                go,
                asked: 0,
            }
        }

        pub(super) fn step(&mut self, ms: u64) -> Pads {
            while let Some(&step) = self.steps.get(self.at) {
                match step {
                    None => {
                        // Asked four times a second at most.
                        if ms < self.asked.saturating_add(250) && self.asked != 0 {
                            break;
                        }
                        self.asked = ms;
                        if !self.go.exists() {
                            break;
                        }
                        self.from = ms;
                    }
                    Some((at, slot, pad)) => {
                        if at > ms.saturating_sub(self.from) {
                            break;
                        }
                        self.now[slot] = pad;
                    }
                }
                self.at += 1;
            }
            self.now
        }
    }

    impl Record {
        pub(super) fn new(file: std::fs::File) -> Self {
            Record { file, last: None }
        }

        pub(super) fn write_changes(&mut self, ms: u64, pads: &Pads) {
            for slot in 0..PADS {
                if self.last.is_some_and(|last| last[slot] == pads[slot]) {
                    continue;
                }
                let _ = match pads[slot] {
                    None => writeln!(self.file, "{ms:x} {slot:x} -"),
                    Some(p) => writeln!(
                        self.file,
                        "{ms:x} {slot:x} {:x} {:x} {:x} {:x} {:x} {:x} {:x}",
                        p.buttons,
                        p.left_trigger.to_bits(),
                        p.right_trigger.to_bits(),
                        p.left_x.to_bits(),
                        p.left_y.to_bits(),
                        p.right_x.to_bits(),
                        p.right_y.to_bits(),
                    ),
                };
            }
            self.last = Some(*pads);
        }
    }

    pub(super) fn apply(pads: &mut Pads) {
        static REPLAY: OnceLock<Option<Mutex<Replay>>> = OnceLock::new();
        static RECORD: OnceLock<Option<Mutex<Record>>> = OnceLock::new();
        let replay = REPLAY.get_or_init(|| {
            let path = std::env::var_os("VICTORY_INPUT_REPLAY").filter(|v| !v.is_empty())?;
            let text = std::fs::read_to_string(&path).ok()?;
            let mut go = path.clone();
            go.push(".go");
            let r = Replay::from_text(&text, go.into());
            tracing::info!(steps = r.steps.len(), "input replayed from VICTORY_INPUT_REPLAY");
            Some(Mutex::new(r))
        });
        if let Some(replay) = replay {
            let ms = start().elapsed().as_millis() as u64;
            let mut r = replay.lock().unwrap_or_else(|e| e.into_inner());
            *pads = r.step(ms);
            return;
        }
        let record = RECORD.get_or_init(|| {
            let path = std::env::var_os("VICTORY_INPUT_RECORD").filter(|v| !v.is_empty())?;
            let file = std::fs::File::create(path).ok()?;
            tracing::info!("input recorded to VICTORY_INPUT_RECORD");
            Some(Mutex::new(Record { file, last: None }))
        });
        if let Some(record) = record {
            let ms = start().elapsed().as_millis() as u64;
            let mut r = record.lock().unwrap_or_else(|e| e.into_inner());
            r.write_changes(ms, pads);
        }
    }
}

/// One key held down: scan code (0xE0xx when extended), character, key.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct KeyState {
    scan_code: u32,
    code_point: u32,
    virtual_key: u8,
    dead_key: bool,
}

const _: () = assert!(size_of::<KeyState>() == 12 && size_of::<PadState>() == 28);

/// Host input, or a fake in tests.
trait Source: Send {
    /// The pad in host slot `slot`, `None` when the slot is empty.
    fn pad(&mut self, slot: usize) -> Option<PadState>;
    /// Whether the pad currently mapped to host slot `slot` is a PlayStation controller.
    fn pad_is_playstation(&self, _slot: usize) -> bool {
        false
    }
    /// Keys held down; none while the title's window lacks focus.
    fn keys(&mut self) -> Vec<KeyState>;
    /// Motor speeds: low frequency (left), high frequency (right).
    fn rumble(&mut self, slot: usize, low: u16, high: u16);
    /// The mouse, as `c` says to read it; nothing while the title's window
    /// lacks focus.
    fn mouse(&mut self, _c: &Controls) -> Mouse {
        Mouse::default()
    }
}

/// The stand-in pad's functions as the controls file names them, in its
/// order: what each does on the pad, and its keys by default (two per
/// function: virtual keys, 0 for none; 0x01, 0x02, 0x04, 0x05 and 0x06 are
/// the mouse's left, right, middle and side buttons).
const FUNCTIONS: [(&str, Does, [u8; 2]); 24] = [
    ("menu", Does::Button(MENU), [0x1B, 0]),
    ("view", Does::Button(VIEW), [0x09, 0]),
    ("a", Does::Button(A), [0x0D, 0x20]),
    ("b", Does::Button(B), [0x08, 0]),
    ("x", Does::Button(X), [b'X', 0]),
    ("y", Does::Button(Y), [b'Y', 0]),
    ("up", Does::Button(UP), [0x26, 0]),
    ("down", Does::Button(DOWN), [0x28, 0]),
    ("left", Does::Button(LEFT), [0x25, 0]),
    ("right", Does::Button(RIGHT), [0x27, 0]),
    ("lb", Does::Button(LEFT_SHOULDER), [b'Q', 0]),
    ("rb", Does::Button(RIGHT_SHOULDER), [b'E', 0]),
    ("ls", Does::Button(LEFT_STICK), [b'F', 0x10]),
    ("rs", Does::Button(RIGHT_STICK), [b'H', 0x04]),
    ("lt", Does::LeftTrigger, [b'Z', 0x02]),
    ("rt", Does::RightTrigger, [b'C', 0x01]),
    ("move_up", Does::Left(0, 1), [b'W', 0]),
    ("move_down", Does::Left(0, -1), [b'S', 0]),
    ("move_left", Does::Left(-1, 0), [b'A', 0]),
    ("move_right", Does::Left(1, 0), [b'D', 0]),
    ("look_up", Does::Right(0, 1), [b'I', 0]),
    ("look_down", Does::Right(0, -1), [b'K', 0]),
    ("look_left", Does::Right(-1, 0), [b'J', 0]),
    ("look_right", Does::Right(1, 0), [b'L', 0]),
];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Does {
    Button(u32),
    LeftTrigger,
    RightTrigger,
    /// A stick direction (x, y; up positive).
    Left(i8, i8),
    Right(i8, i8),
}

/// The `move_up` / `move_down` rows of [`FUNCTIONS`] (W / S): the gas and the
/// brake at the wheel, and the free move keys in the pilot's seat. Checked
/// against the table by a test.
const MOVE_UP: usize = 16;
const MOVE_DOWN: usize = 17;
const MOVE_LEFT: usize = 18;
const MOVE_RIGHT: usize = 19;
const LT_ROW: usize = 14;
const RT_ROW: usize = 15;
const DOWN_ROW: usize = 7;
const RB_ROW: usize = 11;
const LOOK_START: usize = 20;

/// The keyboard and mouse controls (`VICTORY_CONTROLS_FILE`, read again when
/// it changes): keys per pad function, and the mouse moving the right stick.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Controls {
    keys: [[u8; 2]; 24],
    /// The mouse turns the camera (the right stick), and the cursor is
    /// hidden and kept in the window while the title is in front.
    pub(crate) mouse: bool,
    /// Mouse counts a second that push the stick all the way, at 1.0: 1200.
    sensitivity: f32,
    invert_y: bool,
    /// The least deflection the stick is given when the mouse moves at all:
    /// a title ignores small ones (its own dead zone).
    deadzone: f32,
    /// The response curve: the stick's travel past the dead zone is the
    /// mouse's share of [`Controls::full_at`] to this power (`curve <x>`, 0.3
    /// to 3; 1, the default, is a straight line; above 1, slow movement aims
    /// finer and fast movement still reaches the edge).
    curve: f32,
    /// Mouse counts a second, at sensitivity 1, that push the stick all the
    /// way (`full_at <n>`, 200 to 20000; 1200 by default).
    full_at: f32,
    /// The wheel steps the weapon / radio D-pad (`wheel 0|1`, on by default
    /// while a controls file is active; `wheel 0` restores no wheel action).
    wheel: bool,
    /// Flip the wheel's direction (`wheel_invert 0|1`).
    wheel_invert: bool,
    /// Hold to walk slowly: the left stick is shortened to `walk_scale`
    /// (`walk <vk> [<vk>]`, unbound unless set here or by `VICTORY_WALK_KEY`).
    walk: [u8; 2],
    /// The left stick's length while the walk key is held (`walk_scale <x>`,
    /// 0.05 to 1; 0.4 by default, or `VICTORY_WALK_SCALE`).
    walk_scale: f32,
    /// Hold to place the left stick with the mouse for a minigame (hacking,
    /// fishing, carjacking); it stays where the mouse leaves it
    /// (`left_stick_drag <vk> [<vk>]`, unbound by default).
    left_drag: [u8; 2],
    /// As [`Controls::left_drag`], for the right stick (`right_stick_drag`).
    right_drag: [u8; 2],
    /// Mouse counts from the center to a full stick while dragging
    /// (`stick_drag_range <n>`, 50 to 5000; 400 by default, about half an inch
    /// at 800 DPI, or `VICTORY_STICK_DRAG_RANGE`).
    drag_range: f32,
    /// The pilot's-seat flight keys, in the order of [`FLIGHT_NAMES`]; unbound
    /// unless the controls file names them.
    flight: [[u8; 2]; 10],
    /// In the pilot's seat the mouse flies (pitch / roll on the left stick)
    /// instead of turning the camera (`flight_mouse 0|1`, or
    /// `VICTORY_FLIGHT_MOUSE=1`).
    flight_mouse: bool,
    /// 1-button Focus / Special (`LEFT_STICK | RIGHT_STICK` simultaneously;
    /// default `CapsLock, Mouse4`).
    focus: [u8; 2],
    /// Land-vehicle handbrake key (`Seat::Driver -> A`; default `Space`, yields
    /// to `X` on boats for boat jump, in Cinematic Camera for Auto-Drive, and
    /// when holding D-Pad Down for Quick-Nav).
    handbrake: u8,
    /// Default aircraft yaw left / right (`Seat::AircraftPilot -> X / B` when
    /// no custom `flight_*` keys are bound; default `Q` / `E`).
    aircraft_yaw_left: u8,
    aircraft_yaw_right: u8,
    /// Hold under direct camera to temporarily drive a positional 360° Right
    /// Stick with the mouse (default `Alt` = `0x12`).
    right_stick_mouse: u8,
    /// Layer 2 surgical native RAGE actions (`VICTORY_NATIVE_ACTIONS=1` or
    /// `native_actions 1` in controls file; safe default off).
    native_actions_enabled: Option<bool>,
    wheel_weapon_switch: bool,
    headlights: u8,
    quick_throw: u8,
    switch_shoulder: u8,
    dive: u8,
    vehicle_aim: u8,
}

/// The controls file's names for the pilot's-seat keys, in the order of
/// [`Controls::flight`].
const FLIGHT_NAMES: [&str; 10] = [
    "flight_throttle_up",
    "flight_throttle_down",
    "flight_yaw_left",
    "flight_yaw_right",
    "flight_pitch_down",
    "flight_pitch_up",
    "flight_roll_left",
    "flight_roll_right",
    "flight_fire",
    "flight_gear",
];
const THROTTLE_UP: usize = 0;
const THROTTLE_DOWN: usize = 1;
const YAW_LEFT: usize = 2;
const YAW_RIGHT: usize = 3;
const PITCH_DOWN: usize = 4;
const PITCH_UP: usize = 5;
const ROLL_LEFT: usize = 6;
const ROLL_RIGHT: usize = 7;
const FIRE: usize = 8;
const GEAR: usize = 9;

impl Default for Controls {
    fn default() -> Self {
        Controls {
            keys: FUNCTIONS.map(|(_, _, keys)| keys),
            mouse: true,
            sensitivity: 1.0,
            invert_y: false,
            deadzone: 0.2,
            curve: 1.0,
            full_at: 1200.0,
            wheel: true,
            wheel_invert: false,
            walk: [0, 0],
            walk_scale: 0.4,
            left_drag: [0, 0],
            right_drag: [0, 0],
            drag_range: 400.0,
            flight: [[0; 2]; 10],
            flight_mouse: false,
            focus: [0x14, 0x05], // CapsLock, Mouse4
            handbrake: 0x20,     // Space
            aircraft_yaw_left: b'Q',
            aircraft_yaw_right: b'E',
            right_stick_mouse: 0x12, // Alt
            native_actions_enabled: None,
            wheel_weapon_switch: true,
            headlights: b'H',
            quick_throw: b'G',
            switch_shoulder: b'X',
            dive: 0x11,        // Ctrl
            vehicle_aim: 0x02, // Mouse2
        }
    }
}

fn parse_flag_str(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "1" | "on" | "true" | "yes" => Some(true),
        "0" | "off" | "false" | "no" => Some(false),
        _ => None,
    }
}

/// Parses a human-readable key name (e.g. `Space`, `Shift`, `Mouse1`, `F5`,
/// `CapsLock`, `Ctrl`, `Alt`, `Up`, `Num0`, `none`). Returns `Some(0)` for
/// explicit unbound tokens (`none` / `unbound` / `off`).
fn parse_named_key(upper: &str) -> Option<u8> {
    Some(match upper {
        "NONE" | "UNBOUND" | "OFF" => 0,
        "MOUSE1" | "LMB" | "LEFTMOUSE" => 0x01,
        "MOUSE2" | "RMB" | "RIGHTMOUSE" => 0x02,
        "MOUSE3" | "MMB" => 0x04,
        "MOUSE4" | "XBUTTON1" => 0x05,
        "MOUSE5" | "XBUTTON2" => 0x06,
        "BACKSPACE" | "BACK" => 0x08,
        "TAB" => 0x09,
        "ENTER" | "RETURN" => 0x0D,
        "SHIFT" => 0x10,
        "LSHIFT" | "LEFT_SHIFT" | "LEFTSHIFT" => 0xA0,
        "RSHIFT" | "RIGHT_SHIFT" | "RIGHTSHIFT" => 0xA1,
        "CTRL" | "CONTROL" => 0x11,
        "LCTRL" | "LCONTROL" | "LEFT_CTRL" | "LEFTCTRL" => 0xA2,
        "RCTRL" | "RCONTROL" | "RIGHT_CTRL" | "RIGHTCTRL" => 0xA3,
        "ALT" | "MENU" => 0x12,
        "LALT" | "LMENU" | "LEFT_ALT" | "LEFTALT" => 0xA4,
        "RALT" | "RMENU" | "RIGHT_ALT" | "RIGHTALT" => 0xA5,
        "CAPSLOCK" | "CAPS" => 0x14,
        "ESC" | "ESCAPE" => 0x1B,
        "SPACE" | "SPACEBAR" => 0x20,
        "PAGEUP" | "PGUP" => 0x21,
        "PAGEDOWN" | "PGDN" => 0x22,
        "END" => 0x23,
        "HOME" => 0x24,
        "LEFT" | "ARROW_LEFT" => 0x25,
        "UP" | "ARROW_UP" => 0x26,
        "RIGHT" | "ARROW_RIGHT" => 0x27,
        "DOWN" | "ARROW_DOWN" => 0x28,
        "INSERT" | "INS" => 0x2D,
        "DELETE" | "DEL" => 0x2E,
        "NUM0" | "NUMPAD0" => 0x60,
        "NUM1" | "NUMPAD1" => 0x61,
        "NUM2" | "NUMPAD2" => 0x62,
        "NUM3" | "NUMPAD3" => 0x63,
        "NUM4" | "NUMPAD4" => 0x64,
        "NUM5" | "NUMPAD5" => 0x65,
        "NUM6" | "NUMPAD6" => 0x66,
        "NUM7" | "NUMPAD7" => 0x67,
        "NUM8" | "NUMPAD8" => 0x68,
        "NUM9" | "NUMPAD9" => 0x69,
        "F1" => 0x70,
        "F2" => 0x71,
        "F3" => 0x72,
        "F4" => 0x73,
        "F5" => 0x74,
        "F6" => 0x75,
        "F7" => 0x76,
        "F8" => 0x77,
        "F9" => 0x78,
        "F10" => 0x79,
        "F11" => 0x7A,
        "F12" => 0x7B,
        "SEMICOLON" => 0xBA,
        "EQUALS" | "PLUS" => 0xBB,
        "COMMA" => 0xBC,
        "MINUS" => 0xBD,
        "PERIOD" | "DOT" => 0xBE,
        "SLASH" => 0xBF,
        "GRAVE" | "TILDE" => 0xC0,
        "LBRACKET" => 0xDB,
        "BACKSLASH" => 0xDC,
        "RBRACKET" => 0xDD,
        "QUOTE" | "APOSTROPHE" => 0xDE,
        _ => return None,
    })
}

/// Parses one virtual-key token.
///
/// - When `ini_style` is `true` (`key = val` lines), single ASCII letters/digits
///   (`A`..`Z`, `0`..`9`) parse as key names (`W` = `0x57`, `0` = unbound when
///   `"0"` or explicit `"0xNN"` hex), matching VODKA's `bindings.ini`.
/// - When `ini_style` is `false` (legacy space-separated `VICTORY_CONTROLS_FILE`
///   lines), 1-2 digit hex values (`0D`, `20`, `2`, `A0`) preserve 100%
///   backward compatibility while still recognizing named keys (`Space`,
///   `Shift`, `Mouse1`, `CapsLock`, `none`, etc.) and non-hex letters (`W`, `G`, `H`, ...).
fn parse_key_token(token: &str, ini_style: bool) -> u8 {
    let clean = token.trim().trim_matches(',');
    if clean.is_empty() {
        return 0;
    }
    let upper = clean.to_ascii_uppercase();
    if let Some(vk) = parse_named_key(&upper) {
        return vk;
    }
    if let Some(hex) = upper.strip_prefix("0X") {
        return u8::from_str_radix(hex, 16).unwrap_or(0);
    }
    if ini_style {
        if upper == "0" {
            return 0;
        }
        if upper.len() == 1 && upper.as_bytes()[0].is_ascii_alphanumeric() {
            return upper.as_bytes()[0];
        }
        return u8::from_str_radix(&upper, 16).unwrap_or(0);
    }
    if let Ok(hex) = u8::from_str_radix(&upper, 16) {
        return hex;
    }
    if upper.len() == 1 && upper.as_bytes()[0].is_ascii_alphabetic() {
        return upper.as_bytes()[0];
    }
    0
}

/// Up to two virtual keys (human-readable names or hex VKs; 0 = none).
fn key_pair<'a>(words: impl Iterator<Item = &'a str>, ini_style: bool) -> [u8; 2] {
    let mut keys = [0u8; 2];
    for (key, word) in keys.iter_mut().zip(words) {
        *key = parse_key_token(word, ini_style);
    }
    keys
}

/// Resolves a control row name (accepting both legacy `VICTORY_CONTROLS_FILE`
/// names like `move_up` / `up` and human-readable aliases like `MoveUp` / `DpadUp`).
fn function_index(name: &str) -> Option<usize> {
    let lower = name.to_ascii_lowercase();
    let canonical = match lower.as_str() {
        "dpadup" | "dpad_up" => "up",
        "dpaddown" | "dpad_down" => "down",
        "dpadleft" | "dpad_left" => "left",
        "dpadright" | "dpad_right" => "right",
        "moveup" => "move_up",
        "movedown" => "move_down",
        "moveleft" => "move_left",
        "moveright" => "move_right",
        "lookup" => "look_up",
        "lookdown" => "look_down",
        "lookleft" => "look_left",
        "lookright" => "look_right",
        other => other,
    };
    FUNCTIONS.iter().position(|(n, ..)| *n == canonical)
}

impl Controls {
    /// Parses `VICTORY_CONTROLS_FILE` lines: both legacy space-separated hex
    /// (`a 0D 20`, `sensitivity 2.5`) and human-readable INI lines
    /// (`A = Shift, Enter`, `Focus = CapsLock, Mouse4`, `InvertY = 1`).
    /// What is not present keeps its default.
    fn parse(text: &str) -> Controls {
        let mut c = Controls::default();
        for raw_line in text.trim_start_matches('\u{FEFF}').lines() {
            let line = raw_line.split('#').next().unwrap_or("").trim();
            if line.is_empty() || (line.starts_with('[') && line.ends_with(']')) {
                continue;
            }
            let (name, rest, ini_style) = if let Some((lhs, rhs)) = line.split_once('=') {
                (lhs.trim(), rhs.trim(), true)
            } else {
                let mut parts = line.splitn(2, char::is_whitespace);
                let Some(lhs) = parts.next() else { continue };
                (lhs.trim(), parts.next().unwrap_or("").trim(), false)
            };
            let tokens: Vec<&str> = rest
                .split(|ch: char| ch.is_whitespace() || ch == ',')
                .filter(|t| !t.is_empty())
                .collect();
            let first = tokens.first().copied();
            let number =
                |w: Option<&str>| w.and_then(|v| v.parse::<f32>().ok()).filter(|v| v.is_finite());
            let flag_or = |w: Option<&str>, fallback: bool| {
                w.and_then(parse_flag_str).unwrap_or(fallback)
            };
            let lower = name.to_ascii_lowercase();
            match lower.as_str() {
                "mouse" => c.mouse = flag_or(first, first != Some("0")),
                "invert_y" | "inverty" => c.invert_y = flag_or(first, first == Some("1")),
                "sensitivity" => {
                    c.sensitivity = number(first).map_or(c.sensitivity, |v| v.clamp(0.05, 20.0))
                }
                "deadzone" => {
                    c.deadzone = number(first).map_or(c.deadzone, |v| v.clamp(0.0, 0.9))
                }
                "curve" => c.curve = number(first).map_or(c.curve, |v| v.clamp(0.3, 3.0)),
                "full_at" => {
                    c.full_at = number(first).map_or(c.full_at, |v| v.clamp(200.0, 20000.0))
                }
                "wheel" => c.wheel = flag_or(first, first != Some("0")),
                "wheel_invert" => c.wheel_invert = flag_or(first, first == Some("1")),
                "walk" => c.walk = key_pair(tokens.iter().copied(), ini_style),
                "walk_scale" => {
                    c.walk_scale = number(first).map_or(c.walk_scale, |v| v.clamp(0.05, 1.0))
                }
                "left_stick_drag" => c.left_drag = key_pair(tokens.iter().copied(), ini_style),
                "right_stick_drag" => c.right_drag = key_pair(tokens.iter().copied(), ini_style),
                "stick_drag_range" => {
                    c.drag_range = number(first).map_or(c.drag_range, |v| v.clamp(50.0, 5000.0))
                }
                "flight_mouse" => c.flight_mouse = flag_or(first, first == Some("1")),
                "focus" => c.focus = key_pair(tokens.iter().copied(), ini_style),
                "handbrake" => {
                    c.handbrake = first.map_or(0, |t| parse_key_token(t, ini_style));
                }
                "aircraft_yaw_left" | "aircraftyawleft" | "yawleft" => {
                    c.aircraft_yaw_left = first.map_or(0, |t| parse_key_token(t, ini_style));
                }
                "aircraft_yaw_right" | "aircraftyawright" | "yawright" => {
                    c.aircraft_yaw_right = first.map_or(0, |t| parse_key_token(t, ini_style));
                }
                "right_stick_mouse" | "rightstickmouse" => {
                    c.right_stick_mouse = first.map_or(0, |t| parse_key_token(t, ini_style));
                }
                "native_actions" | "nativeactions" => {
                    if let Some(v) = first.and_then(parse_flag_str) {
                        c.native_actions_enabled = Some(v);
                    }
                }
                "wheel_weapon_switch" | "wheelweaponswitch" => {
                    c.wheel_weapon_switch = flag_or(first, c.wheel_weapon_switch);
                }
                "headlights" => {
                    c.headlights = first.map_or(0, |t| parse_key_token(t, ini_style));
                }
                "quick_throw" | "quickthrow" => {
                    c.quick_throw = first.map_or(0, |t| parse_key_token(t, ini_style));
                }
                "switch_shoulder" | "switchshoulder" => {
                    c.switch_shoulder = first.map_or(0, |t| parse_key_token(t, ini_style));
                }
                "dive" => {
                    c.dive = first.map_or(0, |t| parse_key_token(t, ini_style));
                }
                "vehicle_aim" | "vehicleaim" => {
                    c.vehicle_aim = first.map_or(0, |t| parse_key_token(t, ini_style));
                }
                _ => {
                    if let Some(i) = FLIGHT_NAMES.iter().position(|n| *n == lower) {
                        c.flight[i] = key_pair(tokens.iter().copied(), ini_style);
                    } else if let Some(i) = function_index(name) {
                        c.keys[i] = key_pair(tokens.iter().copied(), ini_style);
                    }
                }
            }
        }
        c
    }
}

/// Environment fallbacks for the convenience bindings, read once: they fill a
/// field the controls file left at its default (the file always wins).
fn with_env(mut c: Controls) -> Controls {
    struct Env {
        walk_key: u8,
        walk_scale: Option<f32>,
        drag_range: Option<f32>,
        wheel_invert: bool,
        flight_mouse: bool,
        native_actions: bool,
    }
    static ENV: OnceLock<Env> = OnceLock::new();
    let env = ENV.get_or_init(|| {
        let num = |name: &str| {
            std::env::var(name)
                .ok()
                .and_then(|v| v.trim().parse::<f32>().ok())
                .filter(|v| v.is_finite())
        };
        #[cfg(windows)]
        let native_actions = crate::native_actions::env_enabled();
        #[cfg(not(windows))]
        let native_actions = false;
        Env {
            walk_key: std::env::var("VICTORY_WALK_KEY")
                .ok()
                .map(|v| parse_key_token(&v, false))
                .unwrap_or(0),
            walk_scale: num("VICTORY_WALK_SCALE").map(|v| v.clamp(0.05, 1.0)),
            drag_range: num("VICTORY_STICK_DRAG_RANGE").map(|v| v.clamp(50.0, 5000.0)),
            wheel_invert: std::env::var("VICTORY_WHEEL_INVERT").is_ok_and(|v| v.trim() == "1"),
            flight_mouse: std::env::var("VICTORY_FLIGHT_MOUSE").is_ok_and(|v| v.trim() == "1"),
            native_actions,
        }
    });
    if c.walk == [0, 0] && env.walk_key != 0 {
        c.walk = [env.walk_key, 0];
    }
    if c.walk_scale == 0.4
        && let Some(v) = env.walk_scale
    {
        c.walk_scale = v;
    }
    if c.drag_range == 400.0
        && let Some(v) = env.drag_range
    {
        c.drag_range = v;
    }
    if !c.wheel_invert && env.wheel_invert {
        c.wheel_invert = true;
    }
    if !c.flight_mouse && env.flight_mouse {
        c.flight_mouse = true;
    }
    if c.native_actions_enabled.is_none() {
        c.native_actions_enabled = Some(env.native_actions);
    }
    c
}

/// Monotonic revision bumped whenever `VICTORY_CONTROLS_FILE` is reloaded.
static CONFIG_REV: AtomicU64 = AtomicU64::new(1);

struct ControlsRead {
    looked: Option<Instant>,
    stamp: Option<std::time::SystemTime>,
    controls: Arc<Controls>,
}

fn controls_store() -> &'static Mutex<ControlsRead> {
    static STORE: OnceLock<Mutex<ControlsRead>> = OnceLock::new();
    STORE.get_or_init(|| {
        Mutex::new(ControlsRead {
            looked: None,
            stamp: None,
            controls: Arc::new(with_env(Controls::default())),
        })
    })
}

/// The controls in effect as a lock-free thread-local `Arc<Controls>` snapshot,
/// re-checked against `VICTORY_CONTROLS_FILE` at most every 500 ms.
pub(crate) fn controls() -> Arc<Controls> {
    thread_local! {
        static CACHE: std::cell::RefCell<Option<(u64, Instant, Arc<Controls>)>> =
            const { std::cell::RefCell::new(None) };
    }
    let rev = CONFIG_REV.load(Ordering::Acquire);
    let now = Instant::now();
    let cached = CACHE.with(|cell| {
        cell.borrow()
            .as_ref()
            .filter(|(r, at, _)| *r == rev && now.duration_since(*at) < Duration::from_millis(500))
            .map(|(_, _, c)| Arc::clone(c))
    });
    if let Some(c) = cached {
        return c;
    }
    let mut read = lock(controls_store());
    if read
        .looked
        .is_none_or(|t| t.elapsed() >= Duration::from_millis(500))
    {
        let first = read.looked.is_none();
        read.looked = Some(now);
        let path = std::env::var_os("VICTORY_CONTROLS_FILE");
        let stamp = path
            .as_ref()
            .and_then(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok());
        if first || stamp != read.stamp {
            read.stamp = stamp;
            read.controls = Arc::new(
                match path.as_ref().and_then(|p| std::fs::read_to_string(p).ok()) {
                    Some(text) => with_env(Controls::parse(&text)),
                    None => with_env(Controls::default()),
                },
            );
            CONFIG_REV.fetch_add(1, Ordering::Release);
            if !first {
                tracing::info!("controls read again from VICTORY_CONTROLS_FILE");
            }
        }
    }
    let snapshot = Arc::clone(&read.controls);
    let cur_rev = CONFIG_REV.load(Ordering::Acquire);
    drop(read);
    CACHE.with(|cell| {
        *cell.borrow_mut() = Some((cur_rev, now, Arc::clone(&snapshot)));
    });
    snapshot
}

/// Layer 2 surgical native RAGE action configuration (`crate::native_actions`).
#[cfg(windows)]
pub(crate) fn native_action_settings() -> Option<crate::native_actions::NativeActionSettings> {
    let c = controls();
    let enabled = c
        .native_actions_enabled
        .unwrap_or_else(crate::native_actions::env_enabled);
    if !mouse_look_active() && !enabled {
        return None;
    }
    Some(crate::native_actions::NativeActionSettings {
        enabled,
        wheel_weapon_switch: c.wheel_weapon_switch,
        headlights: c.headlights,
        quick_throw: c.quick_throw,
        switch_shoulder: c.switch_shoulder,
        dive: c.dive,
        vehicle_aim: c.vehicle_aim,
    })
}

/// `F5` toggles Force On-Foot Mode live (disables vehicle/aircraft remaps).
static FORCE_ON_FOOT_MODE: AtomicBool = AtomicBool::new(false);
/// `F6` toggles manual cursor unlock so the player can free the mouse anytime.
static USER_UNLOCKED: AtomicBool = AtomicBool::new(false);
/// True while the positional 360° stick owns the mouse (Weapon Wheel, Alt, or
/// 0 ms minigame); tells `mousehook` to yield direct camera deltas.
static POSITIONAL_STICK_ACTIVE: AtomicBool = AtomicBool::new(false);

pub(crate) fn force_on_foot_mode() -> bool {
    FORCE_ON_FOOT_MODE.load(Ordering::Relaxed)
}

#[cfg(windows)]
pub(crate) fn toggle_force_on_foot() -> bool {
    let next = !FORCE_ON_FOOT_MODE.fetch_xor(true, Ordering::SeqCst);
    tracing::info!(active = next, "force on-foot mode toggled (F5)");
    next
}

pub(crate) fn user_unlocked() -> bool {
    USER_UNLOCKED.load(Ordering::Relaxed)
}

#[cfg(windows)]
pub(crate) fn toggle_cursor_unlock() -> bool {
    let next = !USER_UNLOCKED.fetch_xor(true, Ordering::SeqCst);
    tracing::info!(unlocked = next, "cursor lock toggled (F6)");
    next
}

#[cfg(windows)]
pub(crate) fn positional_stick_active() -> bool {
    POSITIONAL_STICK_ACTIVE.load(Ordering::Relaxed)
}

/// Whether `vk` names a mouse button (`Mouse1`..`Mouse5` are VKs 1, 2, 4, 5, 6).
fn is_mouse_button(vk: u8) -> bool {
    matches!(vk, 1..=6)
}

/// Mouse buttons the window loop saw pressed down, a bit per VK: prevents fast
/// clicks from racing between 8 ms polls while releases track real button-up.
static LATCHED: AtomicU32 = AtomicU32::new(0);
/// The mouse was in a menu or world map at the previous poll.
static UI_WAS_ON: AtomicBool = AtomicBool::new(false);
/// Mouse buttons held across a menu-to-world transition: swallowed until released.
static SWALLOWED: AtomicU32 = AtomicU32::new(0);
/// Activating mouse button masked between `WM_MOUSEACTIVATE` and its button-down.
static ACTIVATING: AtomicU32 = AtomicU32::new(0);
/// Focus-click buttons held after `WM_MOUSEACTIVATE`: swallowed until button-up.
static FOCUS_CLICK: AtomicU32 = AtomicU32::new(0);

fn latched(vk: u8) -> bool {
    LATCHED.load(Ordering::Relaxed) & (1 << vk) != 0
}

fn forget_buttons() {
    LATCHED.store(0, Ordering::Relaxed);
}

fn ignored_buttons() -> u32 {
    SWALLOWED.load(Ordering::Relaxed)
        | ACTIVATING.load(Ordering::Acquire)
        | FOCUS_CLICK.load(Ordering::Relaxed)
}

#[cfg(windows)]
fn button_message(message: u32, wparam: usize) -> Option<(u8, bool)> {
    use windows_sys::Win32::UI::WindowsAndMessaging as wm;
    Some(match message {
        wm::WM_LBUTTONDOWN => (1u8, true),
        wm::WM_LBUTTONUP => (1u8, false),
        wm::WM_RBUTTONDOWN => (2, true),
        wm::WM_RBUTTONUP => (2, false),
        wm::WM_MBUTTONDOWN => (4, true),
        wm::WM_MBUTTONUP => (4, false),
        wm::WM_XBUTTONDOWN | wm::WM_XBUTTONUP => {
            let which = ((wparam >> 16) & 0xffff) as u16;
            (if which == 2 { 6 } else { 5 }, message == wm::WM_XBUTTONDOWN)
        }
        _ => return None,
    })
}

/// Latches in-world mouse button down/up messages from `lifecycle::window_proc`.
#[cfg(windows)]
pub(crate) fn note_button(message: u32, wparam: usize) -> bool {
    let Some((vk, held)) = button_message(message, wparam) else {
        return false;
    };
    if held {
        LATCHED.fetch_or(1 << vk, Ordering::Relaxed);
    } else {
        LATCHED.fetch_and(!(1 << vk), Ordering::Relaxed);
        SWALLOWED.fetch_and(!(1 << vk), Ordering::Relaxed);
    }
    true
}

/// Returns `true` when `message` belongs to the click that activated the window
/// (`WM_MOUSEACTIVATE` inside `HTCLIENT`), swallowing both its down and up so
/// clicking back into the game never fires a shot or clicks a menu row.
#[cfg(windows)]
pub(crate) fn handle_focus_click(message: u32, wparam: usize, lparam: isize) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging as wm;
    match message {
        wm::WM_MOUSEACTIVATE => {
            let down = ((lparam >> 16) & 0xffff) as u32;
            let mask = if (lparam & 0xffff) as u32 != wm::HTCLIENT {
                0
            } else if down == wm::WM_XBUTTONDOWN {
                (1 << 5) | (1 << 6)
            } else if let Some((vk, true)) = button_message(down, 0) {
                1 << vk
            } else {
                0
            };
            ACTIVATING.store(mask, Ordering::Release);
            false
        }
        wm::WM_KILLFOCUS => {
            ACTIVATING.store(0, Ordering::Relaxed);
            FOCUS_CLICK.store(0, Ordering::Relaxed);
            false
        }
        _ => match button_message(message, wparam) {
            Some((vk, true)) => {
                let activating = ACTIVATING.load(Ordering::Relaxed) & (1 << vk) != 0;
                if activating {
                    FOCUS_CLICK.fetch_or(1 << vk, Ordering::Relaxed);
                }
                ACTIVATING.store(0, Ordering::Release);
                activating
            }
            Some((vk, false)) => {
                ACTIVATING.fetch_and(!(1 << vk), Ordering::Relaxed);
                FOCUS_CLICK.fetch_and(!(1 << vk), Ordering::Relaxed) & (1 << vk) != 0
            }
            _ => false,
        },
    }
}

/// Clears latched mouse buttons, focus-click state, menu mouse state, direct
/// camera residual deltas, and native wheel pulses on focus loss.
#[cfg(windows)]
pub(crate) fn on_focus_lost() {
    forget_buttons();
    ACTIVATING.store(0, Ordering::Relaxed);
    FOCUS_CLICK.store(0, Ordering::Relaxed);
    PAD_CURSOR_HIDDEN.store(false, Ordering::Relaxed);
    WHEEL_ACCUM.store(0, Ordering::Relaxed);
    menumouse::on_focus_lost();
    crate::mousehook::clear_motion();
    crate::native_actions::clear_wheel();
}

/// True while mouse button `vk` (`1..=6`) is held in-world (combining window
/// latching with live `GetAsyncKeyState`, excluding UI and swallowed clicks).
#[cfg(windows)]
pub(crate) fn mouse_button_held(vk: u8) -> bool {
    if !is_mouse_button(vk) || menumouse::ui_mode() != menumouse::UiMode::None {
        return false;
    }
    if ignored_buttons() & (1 << vk) != 0 {
        return false;
    }
    // SAFETY: plain Win32 query.
    latched(vk)
        || unsafe {
            windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(i32::from(vk))
        } < 0
}

static PAD_CURSOR_HIDDEN: AtomicBool = AtomicBool::new(false);

fn pad_cursor_hidden(was_hidden: bool, pad: bool, keyboard: bool, free: bool) -> bool {
    !free && !keyboard && (pad || was_hidden)
}

/// Opt-in (`VICTORY_HIDE_PAD_CURSOR=1`): hides a stationary Windows cursor over
/// the client area on rising-edge gamepad input so controller-only players do
/// not see a permanent arrow, restoring immediately on any real mouse movement
/// or keyboard press.
#[cfg(windows)]
fn update_pad_cursor(pad: bool, keyboard: bool) {
    use windows_sys::Win32::Foundation::{POINT, RECT};
    use windows_sys::Win32::UI::WindowsAndMessaging as wm;
    static ENABLED: OnceLock<bool> = OnceLock::new();
    if !*ENABLED.get_or_init(|| {
        std::env::var("VICTORY_HIDE_PAD_CURSOR")
            .ok()
            .and_then(|s| parse_flag_str(&s))
            == Some(true)
    }) {
        return;
    }
    static PAD_HELD: AtomicBool = AtomicBool::new(false);
    let pressed = !PAD_HELD.swap(pad, Ordering::Relaxed) && pad;
    let was = PAD_CURSOR_HIDDEN.load(Ordering::Relaxed);
    let hide = pad_cursor_hidden(was, pressed, keyboard, user_unlocked());
    if hide == was {
        return;
    }
    // SAFETY: only posts a synthetic WM_SETCURSOR to our own foreground client area.
    unsafe {
        let hwnd = wm::GetForegroundWindow();
        let mut pid = 0;
        wm::GetWindowThreadProcessId(hwnd, &mut pid);
        let mut point = POINT::default();
        let mut rect = RECT::default();
        if pid != std::process::id()
            || wm::GetCursorPos(&mut point) == 0
            || wm::WindowFromPoint(point) != hwnd
            || windows_sys::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut point) == 0
            || wm::GetClientRect(hwnd, &mut rect) == 0
            || point.x < 0
            || point.y < 0
            || point.x >= rect.right
            || point.y >= rect.bottom
        {
            PAD_CURSOR_HIDDEN.store(false, Ordering::Relaxed);
            return;
        }
        PAD_CURSOR_HIDDEN.store(hide, Ordering::Relaxed);
        if wm::PostMessageW(hwnd, wm::WM_SETCURSOR, hwnd as usize, wm::HTCLIENT as isize) == 0 {
            PAD_CURSOR_HIDDEN.store(false, Ordering::Relaxed);
        }
    }
}

/// Handles synthetic `WM_SETCURSOR` (high word 0) posted by [`update_pad_cursor`].
/// Any real mouse-generated `WM_SETCURSOR` (non-zero high word) clears the flag.
#[cfg(windows)]
pub(crate) fn handle_pad_cursor_message(
    hwnd: windows_sys::Win32::Foundation::HWND,
    message: u32,
    lparam: isize,
) -> Option<isize> {
    use windows_sys::Win32::UI::WindowsAndMessaging as wm;
    if message == wm::WM_KILLFOCUS {
        PAD_CURSOR_HIDDEN.store(false, Ordering::Relaxed);
    } else if message == wm::WM_SETCURSOR && PAD_CURSOR_HIDDEN.load(Ordering::Relaxed) {
        if lparam == wm::HTCLIENT as isize
            && !user_unlocked()
            // SAFETY: plain Win32 query on the window thread.
            && unsafe { wm::GetForegroundWindow() } == hwnd
        {
            // SAFETY: hides the cursor over our own client area.
            unsafe { wm::SetCursor(std::ptr::null_mut()) };
            return Some(1);
        }
        PAD_CURSOR_HIDDEN.store(false, Ordering::Relaxed);
    }
    None
}

/// Whether window-level mouse capture/hiding for mouse-to-right-stick look is
/// active: enabled when `VICTORY_CONTROLS_FILE` is set (and `mouse` is not `0`)
/// or `VICTORY_MOUSE_LOOK=1`.
#[cfg(windows)]
pub(crate) fn mouse_look_active() -> bool {
    let opted_in = std::env::var_os("VICTORY_CONTROLS_FILE").is_some_and(|v| !v.is_empty())
        || std::env::var_os("VICTORY_MOUSE_LOOK").is_some_and(|v| v == "1");
    opted_in && controls().mouse
}

/// Mouse-and-keyboard look is active (the direct camera's opt-in surface):
/// the same capture opt-in as the emulated right-stick look.
#[cfg(windows)]
pub(crate) fn mnk_enabled() -> bool {
    mouse_look_active()
}

/// Whether the mouse is captured for look now. When it is not, the direct
/// camera drops motion gathered meanwhile so the view does not jump.
#[cfg(windows)]
pub(crate) fn mouse_captured() -> bool {
    mouse_look_active()
        && !user_unlocked()
        && !crate::mapmouse::has_mouse()
        && !menumouse::has_mouse()
}

/// `RightStickMouse` (default Alt) held forces the emulated / positional right
/// stick even while the direct camera is live (ignoring Alt+Enter / Alt+Tab).
#[cfg(windows)]
pub(crate) fn right_stick_mouse_active() -> bool {
    let vk = controls().right_stick_mouse;
    if vk == 0 {
        return false;
    }
    // SAFETY: plain Win32 key queries.
    unsafe {
        let down = |k: u8| {
            windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(i32::from(k)) < 0
        };
        let held = match vk {
            0x10 => down(0xA0) || down(0xA1),
            0x11 => down(0xA2) || down(0xA3),
            0x12 => down(0xA4) || down(0xA5),
            _ => down(vk),
        };
        held && !down(0x0D) && !down(0x09)
    }
}

/// The player's look sensitivity multiplier for the direct camera (the
/// controls file's `sensitivity`, 1.0 by default).
#[cfg(windows)]
pub(crate) fn camera_look_sensitivity() -> f32 {
    controls().sensitivity
}

/// Whether the player inverted the look Y axis (controls file `invert_y`).
#[cfg(windows)]
pub(crate) fn look_invert_y() -> bool {
    controls().invert_y
}

/// Whether unarmed LMB also presses X (melee): `VICTORY_LMB_MELEE=1`.
#[cfg(windows)]
fn lmb_melee_on() -> bool {
    std::env::var("VICTORY_LMB_MELEE").is_ok_and(|v| v.trim() == "1")
}

/// The look sensitivity multiplier while aiming an armed weapon
/// (`VICTORY_ADS_SENS`, 0.1 to 2.0; 1.0, no change, by default).
#[cfg(windows)]
fn ads_multiplier() -> f32 {
    static MULT: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
    *MULT.get_or_init(|| {
        std::env::var("VICTORY_ADS_SENS")
            .ok()
            .and_then(|v| v.trim().parse::<f32>().ok())
            .filter(|v| v.is_finite())
            .map_or(1.0, |v| v.clamp(0.1, 2.0))
    })
}

/// Whether the player is on foot, armed and holding the aim trigger: the look
/// sensitivity is then scaled by [`ads_multiplier`].
#[cfg(windows)]
static ARMED_AIMING: AtomicBool = AtomicBool::new(false);

/// The look sensitivity factor now: the aiming multiplier while aiming.
#[cfg(windows)]
pub(crate) fn look_scale() -> f32 {
    if ARMED_AIMING.load(Ordering::Relaxed) {
        ads_multiplier()
    } else {
        1.0
    }
}

/// The mouse as the stand-in pad sees it: buttons held, and the right
/// stick it moves.
#[derive(Clone, Debug, Default, PartialEq)]
struct Mouse {
    buttons: Vec<u8>,
    x: f32,
    y: f32,
    /// Raw counts since the last poll (for the puzzle drag, which places a
    /// stick by distance, not speed).
    dx: i32,
    dy: i32,
    /// Pad pulses generated by `menumouse` while a menu owns the cursor.
    menu_pad: PadState,
    /// Whether a menu or world map currently owns the mouse.
    ui_active: bool,
    /// True while a two-stick vehicle minigame yields WASD back to Left Stick.
    minigame_override: bool,
}

/// Mouse movement the title's window (or dedicated raw-mouse thread) saw since
/// the last poll, packed atomically so `(dx, dy)` never tear diagonally.
#[cfg(windows)]
static MOUSE_MOVED: crate::mousehook::AtomicPair = crate::mousehook::AtomicPair::new();

#[cfg(windows)]
pub(crate) fn mouse_moved(dx: i32, dy: i32) {
    MOUSE_MOVED.add(dx, dy);
}

/// Wheel notches the title's window was told of since the last poll
/// (`lifecycle`, `WM_MOUSEWHEEL`); the sign steps the weapon / radio D-pad.
static WHEEL_ACCUM: AtomicI32 = AtomicI32::new(0);

#[cfg(windows)]
pub(crate) fn mouse_wheel(delta: i32) {
    WHEEL_ACCUM.fetch_add(delta, Ordering::Relaxed);
}

/// Whether a controls file is active (the wheel's opt-in surface).
fn controls_file_active() -> bool {
    std::env::var_os("VICTORY_CONTROLS_FILE").is_some_and(|v| !v.is_empty())
}

/// The game's stick dead zone, cleared radially for the puzzle drag so a small
/// drag already registers its direction.
const DRAG_DEAD_ZONE: f32 = 0.24;
/// Drags shorter than this (stick units) stay centered.
const DRAG_REST: f32 = 0.02;

/// Where the puzzle drag has put each stick (raw, before the dead-zone clear).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct DragSticks {
    left: Option<(f32, f32)>,
    right: Option<(f32, f32)>,
}

static DRAG: Mutex<DragSticks> = Mutex::new(DragSticks { left: None, right: None });
/// Whether a drag key is held now (the direct camera yields the mouse to it).
static DRAG_HELD: AtomicBool = AtomicBool::new(false);

/// Whether a puzzle drag owns the mouse this poll (the direct camera and the
/// emulated look stick both stand down while it does).
#[cfg(windows)]
pub(crate) fn stick_drag_active() -> bool {
    DRAG_HELD.load(Ordering::Relaxed)
}

/// The stick's place after `dx`, `dy` mouse counts: `range` counts make a full
/// stick, mouse up is stick up (unless `invert_y`), and it stays inside the unit
/// circle, so circling the mouse turns the stick round its rim.
fn drag_step(pos: (f32, f32), dx: f32, dy: f32, range: f32, invert_y: bool) -> (f32, f32) {
    let y_sign = if invert_y { 1.0 } else { -1.0 };
    let (x, y) = (pos.0 + dx / range, pos.1 + dy * y_sign / range);
    let len = x.hypot(y);
    if len > 1.0 { (x / len, y / len) } else { (x, y) }
}

/// The stick a drag place gives the game: centered while short, else its
/// direction kept and its length lifted past the dead zone.
fn drag_output(pos: (f32, f32)) -> (f32, f32) {
    let len = pos.0.hypot(pos.1);
    if len < DRAG_REST {
        return (0.0, 0.0);
    }
    let out = DRAG_DEAD_ZONE + (1.0 - DRAG_DEAD_ZONE) * len.min(1.0);
    (pos.0 / len * out, pos.1 / len * out)
}

/// Advances one stick's drag: held, it starts at the center and follows the
/// mouse; released, it is gone (the stick recenters).
fn advance_drag(
    slot: &mut Option<(f32, f32)>,
    held: bool,
    dx: f32,
    dy: f32,
    range: f32,
    invert_y: bool,
) -> Option<(f32, f32)> {
    if !held {
        *slot = None;
        return None;
    }
    let pos = drag_step(slot.unwrap_or((0.0, 0.0)), dx, dy, range, invert_y);
    *slot = Some(pos);
    Some(drag_output(pos))
}

/// The left stick shortened to `scale` (its direction kept) while walking.
fn walk_stick(x: f32, y: f32, scale: f32) -> (f32, f32) {
    let len = x.hypot(y);
    if len <= 0.001 {
        return (x, y);
    }
    (x / len * scale, y / len * scale)
}

/// Mouse velocity (counts a second, smoothed over about 25 ms) to a stick:
/// at least `deadzone` when it moves at all, all the way at `full_at` counts
/// a second over `sensitivity`, along `curve` (1: a straight line).
#[cfg(any(windows, test))]
fn mouse_stick(vx: f32, vy: f32, c: &Controls) -> (f32, f32) {
    let speed = vx.hypot(vy);
    let push = speed * c.sensitivity / c.full_at;
    if push < 0.01 {
        return (0.0, 0.0);
    }
    let shaped = if c.curve == 1.0 {
        push.min(1.0)
    } else {
        push.min(1.0).powf(c.curve)
    };
    let m = c.deadzone + (1.0 - c.deadzone) * shaped;
    let flip = if c.invert_y { 1.0 } else { -1.0 };
    (m * vx / speed, flip * m * vy / speed)
}

/// Normalizes `(x, y)` onto the unit circle so diagonal WASD movement matches
/// an analog thumbstick's maximum radius (`1.0` instead of `sqrt(2)`).
fn normalize_unit_circle(x: f32, y: f32) -> (f32, f32) {
    let len = x.hypot(y);
    if len > 1.0 { (x / len, y / len) } else { (x, y) }
}

/// Selects the positional 360° virtual right-stick mode:
/// - `1` = radial Weapon Wheel (`Tab`)
/// - `2` = manual `RightStickMouse` (`Alt`)
/// - `3` = locked-camera minigame (0 ms Layer 1 or `TickLock`)
/// - `0` = normal camera look
///
/// Suppresses automatic modes (`1` and `3`) when the radio wheel is active in a
/// vehicle so holding a stationary mouse angle does not keep cycling stations.
fn positional_mode(wheel: bool, manual: bool, locked: bool, radio: bool) -> u8 {
    if wheel && !radio {
        1
    } else if manual {
        2
    } else if locked && !radio {
        3
    } else {
        0
    }
}

/// Seat kind for pure KBM stand-in evaluation (cross-platform mirror of
/// `crate::vehicle::Seat`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum EvalSeat {
    #[default]
    None,
    Driver,
    BoatDriver,
    AircraftPilot,
    Passenger,
}

#[cfg(windows)]
impl From<crate::vehicle::Seat> for EvalSeat {
    fn from(s: crate::vehicle::Seat) -> Self {
        match s {
            crate::vehicle::Seat::None => Self::None,
            crate::vehicle::Seat::Driver => Self::Driver,
            crate::vehicle::Seat::BoatDriver => Self::BoatDriver,
            crate::vehicle::Seat::AircraftPilot => Self::AircraftPilot,
            crate::vehicle::Seat::Passenger => Self::Passenger,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct FallbackContext {
    seat: EvalSeat,
    keyboard_driving: bool,
    cinematic: bool,
    true_cinematic: bool,
    radial_wheel: bool,
    native_actions_layer2: bool,
    ui_active: bool,
}

/// Pure KBM -> stand-in gamepad evaluation for the given seat, UI state, and
/// vehicle/native-action context (shared by `fallback_with` and unit tests).
fn eval_fallback(
    keys: &[KeyState],
    mouse: &Mouse,
    c: &Controls,
    ctx: FallbackContext,
) -> PadState {
    let has = |vk: u8| keys.iter().any(|k| k.virtual_key == vk);
    // Shift, Ctrl and Alt as either of their keys; mouse buttons from the mouse.
    let down = |vk: u8| match vk {
        0 => false,
        0x01..=0x06 => !ctx.ui_active && mouse.buttons.contains(&vk),
        0x10 => has(0xA0) || has(0xA1),
        0x11 => has(0xA2) || has(0xA3),
        0x12 => has(0xA4) || has(0xA5),
        _ => has(vk),
    };
    let in_world = !ctx.ui_active;
    let quick_nav_held = in_world && c.keys[DOWN_ROW].iter().any(|&vk| down(vk));
    let driving = in_world
        && ctx.keyboard_driving
        && matches!(ctx.seat, EvalSeat::Driver | EvalSeat::BoatDriver);
    let cinematic = driving && ctx.cinematic;
    let handbrake_active = in_world
        && ctx.keyboard_driving
        && ctx.seat == EvalSeat::Driver
        && !ctx.true_cinematic
        && !quick_nav_held
        && c.handbrake != 0;

    let has_custom_flight = c.flight.iter().any(|keys| keys.iter().any(|&vk| vk != 0));
    let claims_custom_flight = |vk: u8| c.flight.iter().any(|keys| keys.contains(&vk));
    let custom_flying =
        in_world && has_custom_flight && ctx.seat == EvalSeat::AircraftPilot;
    let default_piloting = in_world
        && !has_custom_flight
        && ctx.keyboard_driving
        && ctx.seat == EvalSeat::AircraftPilot
        && !quick_nav_held;
    let yaw_left_vk = if default_piloting { c.aircraft_yaw_left } else { 0 };
    let yaw_right_vk = if default_piloting { c.aircraft_yaw_right } else { 0 };
    let yaw_stole_rb = default_piloting
        && c.keys[RB_ROW]
            .iter()
            .any(|&vk| vk != 0 && (vk == yaw_left_vk || vk == yaw_right_vk));
    let space_is_only_x = {
        let on_x = c.keys[4].contains(&0x20);
        let on_other = FUNCTIONS.iter().enumerate().any(|(idx, (_, does, _))| {
            idx != 4 && matches!(does, Does::Button(_)) && c.keys[idx].contains(&0x20)
        });
        on_x && !on_other
    };
    let shoot_fallback_vk =
        if yaw_stole_rb && space_is_only_x && yaw_left_vk != 0x20 && yaw_right_vk != 0x20 {
            0x20
        } else {
            0
        };

    // While aiming on foot with Layer 2 NativeActions enabled, suppress the
    // `switch_shoulder` key (default `X`) from pressing Xbox buttons so it only
    // triggers native `INPUT_SWITCH_SHOULDER` without jumping/rolling.
    let aiming_on_foot = in_world
        && ctx.seat == EvalSeat::None
        && !ctx.radial_wheel
        && c.keys[LT_ROW].iter().any(|&vk| down(vk));
    let suppress_shoulder_vk =
        if aiming_on_foot && ctx.native_actions_layer2 && c.switch_shoulder != 0 {
            c.switch_shoulder
        } else {
            0
        };

    let key_suppressed = |vk: u8, row: usize, does: Does| -> bool {
        if custom_flying && claims_custom_flight(vk) {
            return true;
        }
        if driving {
            if row == MOVE_UP || row == MOVE_DOWN {
                return true;
            }
            let is_lean = matches!(vk, 0x10 | 0x11 | 0xA0..=0xA3);
            let is_mouse_btn = matches!(vk, 0x01 | 0x02);
            match does {
                // Lean keys lean instead of pressing their button, EXCEPT
                // `LEFT_STICK` so `Ctrl` still honks the horn while leaning!
                Does::Button(bit) if is_lean && bit != LEFT_STICK => return true,
                // In normal driving, mouse buttons never pull gas/brake triggers
                // (RMB aims without braking; LMB fires RB below).
                Does::LeftTrigger | Does::RightTrigger if is_mouse_btn && !cinematic => {
                    return true;
                }
                _ => {}
            }
        }
        if matches!(does, Does::Button(_)) {
            if handbrake_active && vk == c.handbrake {
                return true;
            }
            if yaw_left_vk != 0 && vk == yaw_left_vk {
                return true;
            }
            if yaw_right_vk != 0 && vk == yaw_right_vk {
                return true;
            }
            if shoot_fallback_vk != 0 && vk == shoot_fallback_vk {
                return true;
            }
            if suppress_shoulder_vk != 0 && vk == suppress_shoulder_vk {
                return true;
            }
        }
        if matches!(does, Does::LeftTrigger | Does::RightTrigger)
            && default_piloting
            && (vk == yaw_left_vk || vk == yaw_right_vk)
        {
            return true;
        }
        false
    };

    let mut pad = mouse.menu_pad;
    for (i, (_, does, _)) in FUNCTIONS.iter().enumerate() {
        let active = c.keys[i]
            .iter()
            .any(|&vk| vk != 0 && down(vk) && !key_suppressed(vk, i, *does));
        if !active {
            continue;
        }
        match *does {
            Does::Button(bit) => pad.buttons |= bit,
            Does::LeftTrigger => pad.left_trigger = 1.0,
            Does::RightTrigger => pad.right_trigger = 1.0,
            Does::Left(x, y) => {
                pad.left_x += f32::from(x);
                pad.left_y += f32::from(y);
            }
            Does::Right(x, y) => {
                pad.right_x += f32::from(x);
                pad.right_y += f32::from(y);
            }
        }
    }

    if handbrake_active && down(c.handbrake) {
        pad.buttons |= A;
    }
    if yaw_left_vk != 0 && down(yaw_left_vk) {
        pad.buttons |= X;
    }
    if yaw_right_vk != 0 && down(yaw_right_vk) {
        pad.buttons |= B;
    }
    if shoot_fallback_vk != 0 && down(shoot_fallback_vk) {
        pad.buttons |= RIGHT_SHOULDER;
    }
    if in_world
        && c.focus.iter().any(|&vk| {
            vk != 0
                && !c.left_drag.contains(&vk)
                && !c.right_drag.contains(&vk)
                && down(vk)
        })
    {
        pad.buttons |= LEFT_STICK | RIGHT_STICK;
    }

    if custom_flying {
        apply_flight_overrides(&mut pad, c, &down);
    }

    if driving {
        let on = |i: usize| -> f32 {
            if c.keys[i].iter().any(|&vk| down(vk)) {
                1.0
            } else {
                0.0
            }
        };
        let axis = |vk: u8| if down(vk) { 1.0 } else { 0.0 };
        let move_up = on(MOVE_UP);
        let move_down = on(MOVE_DOWN);
        pad.left_trigger = pad.left_trigger.max(move_down);
        pad.right_trigger = pad.right_trigger.max(move_up);
        let lean = axis(0x10) - axis(0x11);
        // In Cinematic / scripted vehicle cameras, let W/S also drive left_y
        // when Shift/Ctrl are not held so scripted vehicle minigames keep W/S.
        pad.left_y = if cinematic && lean == 0.0 {
            move_up - move_down
        } else {
            lean
        };
        if !cinematic && !ctx.radial_wheel && down(0x01) {
            // Normal driving: LMB fires RB; RMB never brakes or strobes LB
            // (Layer 2 handles native car/boat drive-by aim on RMB when enabled).
            pad.buttons |= RIGHT_SHOULDER;
        }
    }

    let clamp = |v: f32| v.clamp(-1.0, 1.0);
    (pad.left_x, pad.left_y) = normalize_unit_circle(clamp(pad.left_x), clamp(pad.left_y));
    (pad.right_x, pad.right_y) = normalize_unit_circle(clamp(pad.right_x), clamp(pad.right_y));

    // The mouse's stick where it is pushed further than the keys'.
    if !ctx.ui_active && mouse.x.hypot(mouse.y) > pad.right_x.hypot(pad.right_y) {
        (pad.right_x, pad.right_y) = (mouse.x, mouse.y);
    }
    // In the pilot's seat with `flight_mouse`, the mouse flies: its stick is
    // the left stick (pitch / roll) and it does not turn the camera.
    if custom_flying && c.flight_mouse {
        if mouse.x.abs() > pad.left_x.abs() {
            pad.left_x = mouse.x;
        }
        if mouse.y.abs() > pad.left_y.abs() {
            pad.left_y = mouse.y;
        }
        (pad.right_x, pad.right_y) = (0.0, 0.0);
    }
    pad
}

fn fallback_with(keys: &[KeyState], mouse: &Mouse, c: &Controls) -> PadState {
    let has = |vk: u8| keys.iter().any(|k| k.virtual_key == vk);
    let down = |vk: u8| match vk {
        0 => false,
        0x01..=0x06 => !mouse.ui_active && mouse.buttons.contains(&vk),
        0x10 => has(0xA0) || has(0xA1),
        0x11 => has(0xA2) || has(0xA3),
        0x12 => has(0xA4) || has(0xA5),
        _ => has(vk),
    };
    #[cfg(windows)]
    let ctx = {
        let kb_drive = crate::vehicle::keyboard_driving();
        let raw_seat = if !mouse.ui_active && !force_on_foot_mode() && !mouse.minigame_override {
            EvalSeat::from(crate::vehicle::seat())
        } else {
            EvalSeat::None
        };
        let in_veh = matches!(raw_seat, EvalSeat::Driver | EvalSeat::BoatDriver);
        FallbackContext {
            seat: raw_seat,
            keyboard_driving: kb_drive,
            cinematic: in_veh && crate::vehicle::is_cinematic_camera_active(),
            true_cinematic: in_veh && crate::vehicle::is_true_cinematic_camera_active(),
            radial_wheel: crate::mousehook::is_radial_wheel_active(),
            native_actions_layer2: crate::native_actions::is_layer2_active(),
            ui_active: mouse.ui_active,
        }
    };
    #[cfg(not(windows))]
    let ctx = FallbackContext {
        ui_active: mouse.ui_active,
        ..Default::default()
    };

    let mut pad = eval_fallback(keys, mouse, c, ctx);

    // The wheel steps the weapon / radio D-pad for one poll (a tap keeps it
    // visible to the title's next read). Only while a controls file is active,
    // not in menus, and not while the open world map takes the wheel.
    let wheel = WHEEL_ACCUM.swap(0, Ordering::Relaxed);
    #[cfg(windows)]
    let map_wheel = crate::mapmouse::takes_wheel() || menumouse::has_mouse();
    #[cfg(not(windows))]
    let map_wheel = false;
    if c.wheel && controls_file_active() && wheel != 0 && !map_wheel {
        pad.buttons |= wheel_button(wheel, c.wheel_invert);
    }
    // The open world map's clicks, as short pad pulses (`mapmouse`).
    #[cfg(windows)]
    {
        let map = crate::mapmouse::pad();
        if map.a {
            pad.buttons |= A;
        }
        if map.b {
            pad.buttons |= B;
        }
        if map.x {
            pad.buttons |= X;
        }
        if map.left_shoulder {
            pad.buttons |= LEFT_SHOULDER;
        }
        if map.right_shoulder {
            pad.buttons |= RIGHT_SHOULDER;
        }
        if map.left_trigger {
            pad.left_trigger = 1.0;
        }
        if map.right_trigger {
            pad.right_trigger = 1.0;
        }
    }
    // Puzzle drag: while a drag key is held the mouse places that stick, and it
    // stays where the mouse leaves it; the direct camera yields meanwhile.
    let left_held = c.left_drag.iter().any(|&vk| down(vk));
    let right_held = c.right_drag.iter().any(|&vk| down(vk));
    let was_held = DRAG_HELD.swap(left_held || right_held, Ordering::Relaxed);
    if (left_held || right_held) && !was_held {
        #[cfg(windows)]
        crate::mousehook::clear_motion();
    }
    let (left_drag, right_drag) = {
        let mut d = lock(&DRAG);
        (
            advance_drag(
                &mut d.left,
                left_held,
                mouse.dx as f32,
                mouse.dy as f32,
                c.drag_range,
                c.invert_y,
            ),
            advance_drag(
                &mut d.right,
                right_held,
                mouse.dx as f32,
                mouse.dy as f32,
                c.drag_range,
                c.invert_y,
            ),
        )
    };
    // Walk: the left stick shortened while its key is held (a drag overrides it).
    if left_drag.is_none() && c.walk.iter().any(|&vk| down(vk)) {
        (pad.left_x, pad.left_y) = walk_stick(pad.left_x, pad.left_y, c.walk_scale);
    }
    if let Some(l) = left_drag {
        (pad.left_x, pad.left_y) = l;
    }
    if let Some(r) = right_drag {
        (pad.right_x, pad.right_y) = r;
    }
    // Weapon-aware extras (off unless asked): unarmed LMB melee, and the aiming
    // flag the look sensitivity scales by. The weapon is read only when one of
    // them is on. Unknown weapon state: nothing, so hip fire never reloads.
    #[cfg(windows)]
    {
        let extras = lmb_melee_on() || ads_multiplier() != 1.0;
        let on_foot =
            extras && !mouse.ui_active && crate::vehicle::seat() == crate::vehicle::Seat::None;
        let unarmed = if on_foot { crate::vehicle::is_unarmed() } else { None };
        if lmb_melee_on()
            && on_foot
            && unarmed == Some(true)
            && mouse.buttons.contains(&0x01)
            && !crate::mousehook::is_radial_wheel_active()
        {
            pad.buttons |= X;
        }
        ARMED_AIMING.store(
            on_foot && unarmed == Some(false) && pad.left_trigger > 0.5,
            Ordering::Relaxed,
        );
    }
    pad
}

/// The D-pad button a wheel notch steps to: up the wheel is left, down is right
/// (flipped by `invert`).
fn wheel_button(wheel: i32, invert: bool) -> u32 {
    let signed = if invert { -wheel } else { wheel };
    if signed > 0 { LEFT } else { RIGHT }
}

/// The pilot's-seat keys on the pad the game's aircraft read (RT / LT throttle
/// or climb / descend, X / B yaw, the left stick pitch and roll, RB fire, L3
/// the landing gear). Move keys that are not flight keys still move the left
/// stick.
fn apply_flight_overrides(pad: &mut PadState, c: &Controls, down: &impl Fn(u8) -> bool) {
    let claims = |vk: u8| c.flight.iter().any(|keys| keys.contains(&vk));
    let held = |i: usize| -> f32 {
        if c.flight[i].iter().any(|&vk| down(vk)) { 1.0 } else { 0.0 }
    };
    let free = |i: usize| -> f32 {
        if c.keys[i].iter().any(|&vk| !claims(vk) && down(vk)) { 1.0 } else { 0.0 }
    };
    pad.left_x =
        (held(ROLL_RIGHT) - held(ROLL_LEFT) + free(MOVE_RIGHT) - free(MOVE_LEFT)).clamp(-1.0, 1.0);
    pad.left_y =
        (held(PITCH_DOWN) - held(PITCH_UP) + free(MOVE_UP) - free(MOVE_DOWN)).clamp(-1.0, 1.0);
    pad.right_trigger = pad.right_trigger.max(held(THROTTLE_UP));
    pad.left_trigger = pad.left_trigger.max(held(THROTTLE_DOWN));
    if held(YAW_LEFT) > 0.0 {
        pad.buttons |= X;
    }
    if held(YAW_RIGHT) > 0.0 {
        pad.buttons |= B;
    }
    if held(FIRE) > 0.0 {
        pad.buttons |= RIGHT_SHOULDER;
    }
    if held(GEAR) > 0.0 {
        pad.buttons |= LEFT_STICK;
    }
}

/// Whether any pilot's-seat flight key is bound.
#[cfg(windows)]
fn flight_keys_bound() -> bool {
    controls().flight.iter().any(|keys| keys.iter().any(|&vk| vk != 0))
}

/// Whether the mouse flies the aircraft now: the pilot's seat with flight keys
/// bound and `flight_mouse` on. The direct camera stands down then.
#[cfg(windows)]
pub(crate) fn flight_mouse_active() -> bool {
    flight_keys_bound()
        && controls().flight_mouse
        && crate::vehicle::seat() == crate::vehicle::Seat::AircraftPilot
}

/// Two pads as one: buttons of both, and of each axis and trigger the one
/// pushed further.
fn merged(a: PadState, b: PadState) -> PadState {
    let further = |x: f32, y: f32| if y.abs() > x.abs() { y } else { x };
    PadState {
        buttons: a.buttons | b.buttons,
        left_trigger: further(a.left_trigger, b.left_trigger),
        right_trigger: further(a.right_trigger, b.right_trigger),
        left_x: further(a.left_x, b.left_x),
        left_y: further(a.left_y, b.left_y),
        right_x: further(a.right_x, b.right_x),
        right_y: further(a.right_y, b.right_y),
    }
}

/// Whether the title sees one pad that is always there, fed by the keyboard
/// and by every host pad (on by default; `VICTORY_ONE_PAD=0` shows each host
/// pad as a device of its own, and the stand-in only while there is none).
/// The title keeps to the pad it started with: with the stand-in taken away
/// when a pad was switched on, it showed its controller-disconnected screen
/// until the pad was off again. It also keeps a pad the host lists twice (its
/// own slot and a remapper's) from being two players.
fn one_pad() -> bool {
    std::env::var_os("VICTORY_ONE_PAD").is_none_or(|v| v != "0")
}

#[repr(C)]
struct Table<const N: usize>([*const (); N]);
// SAFETY: function addresses only.
unsafe impl<const N: usize> Sync for Table<N> {}

/// The input object; one per hub.
#[repr(C)]
pub struct Object {
    vtable: &'static Table<22>,
    hub: *const Hub,
}

#[repr(C)]
pub struct Device {
    vtable: &'static Table<21>,
    hub: *const Hub,
    index: usize,
    info: DeviceInfo,
}

/// What a device says about itself. The title reads `id` (+0x20); the rest
/// follows the public layout and is zero where we have nothing to say.
#[repr(C)]
#[derive(Default)]
#[allow(dead_code)] // read by title code
struct DeviceInfo {
    size: u32,
    vendor: u16,
    product: u16,
    revision: u16,
    interface: u8,
    collection: u8,
    usage: [u16; 2],
    versions: [u16; 8],
    id: [u8; 32],
    root_id: [u8; 32],
    family: i32,
    capabilities: u32,
    supported_input: u32,
    rumble_motors: u32,
    /// Counts and optional detail pointers.
    rest: [u64; 26],
}

const _: () = assert!(std::mem::offset_of!(DeviceInfo, id) == 0x20);

fn kind(index: usize) -> u32 {
    if index == KEYBOARD {
        KEYBOARD_KIND
    } else {
        GAMEPAD_KIND
    }
}

impl Device {
    fn new(index: usize) -> Device {
        let mut id = [0; 32];
        id[..7].copy_from_slice(b"victory");
        id[31] = index as u8 + 1;
        let info = DeviceInfo {
            size: size_of::<DeviceInfo>() as u32,
            id,
            root_id: id,
            supported_input: kind(index),
            // Low and high frequency, plus left/right trigger motors when
            // DualSense trigger hooks are enabled so the title sends trigger
            // levels in `set_rumble` (`0xF` vs `0x3`).
            rumble_motors: if index <= FALLBACK {
                if playstation::triggers_hooks_enabled() {
                    0xF
                } else {
                    0x3
                }
            } else {
                0
            },
            ..Default::default()
        };
        Device {
            vtable: &DEVICE,
            hub: std::ptr::null(),
            index,
            info,
        }
    }

    fn hub(&self) -> &'static Hub {
        // SAFETY: set by `Hub::new`; hubs are never freed.
        unsafe { &*self.hub }
    }
}

#[derive(PartialEq)]
enum Value {
    Pad(PadState),
    Keys(Vec<KeyState>),
}

#[repr(C)]
pub struct Reading {
    vtable: &'static Table<25>,
    refs: AtomicU32,
    device: *const Device,
    sequence: u64,
    timestamp: u64,
    value: Value,
}

impl Reading {
    fn kind(&self) -> u32 {
        match self.value {
            Value::Pad(_) => GAMEPAD_KIND,
            Value::Keys(_) => KEYBOARD_KIND,
        }
    }
}

/// A counted reference to a reading.
struct Ref(NonNull<Reading>);

impl Ref {
    fn new(reading: Reading) -> Ref {
        Ref(NonNull::from(Box::leak(Box::new(reading))))
    }

    /// Another reference, for the title.
    fn share(&self) -> *const Reading {
        reading_add_ref(self.0.as_ptr());
        self.0.as_ptr()
    }
}

impl Deref for Ref {
    type Target = Reading;
    fn deref(&self) -> &Reading {
        // SAFETY: we hold a reference, so it is alive.
        unsafe { self.0.as_ref() }
    }
}

impl Drop for Ref {
    fn drop(&mut self) {
        reading_release(self.0.as_ptr());
    }
}

type DeviceCallback = extern "system" fn(u64, *mut c_void, *const Device, u64, u32, u32);

#[derive(Clone, Copy)]
struct Registration {
    token: u64,
    /// One device's address, or 0 for any.
    device: usize,
    kind: u32,
    status: u32,
    context: usize,
    callback: DeviceCallback,
}

impl Registration {
    fn matches(&self, devices: &[Device; DEVICES], index: usize) -> bool {
        kind(index) & self.kind != 0
            && (self.device == 0 || self.device == &devices[index] as *const Device as usize)
    }

    fn event(&self, device: usize, timestamp: u64, current: u32, previous: u32) -> Event {
        Event {
            registration: *self,
            device,
            timestamp,
            current,
            previous,
        }
    }
}

struct Event {
    registration: Registration,
    device: usize,
    timestamp: u64,
    current: u32,
    previous: u32,
}

#[derive(Default)]
struct Slot {
    connected: bool,
    sequence: u64,
    history: VecDeque<Ref>,
}

struct State {
    slots: [Slot; DEVICES],
    callbacks: Vec<Registration>,
    /// Asynchronous enumerations, delivered by the next poll.
    pending: Vec<Event>,
    /// Device callbacks running now: token and thread.
    running: Vec<(u64, ThreadId)>,
    /// Short KB/M taps kept visible until the title reads them.
    taps: taps::Taps,
}

pub struct Hub {
    object: Object,
    devices: [Device; DEVICES],
    /// Apart from the state: XInput can be slow, and the title reads
    /// readings every frame.
    source: Mutex<Box<dyn Source>>,
    /// The title sees one pad ([`one_pad`]).
    one_pad: bool,
    /// When `true` (production host hub), `set_rumble` dispatches lock-free to
    /// background XInput/HID workers instead of blocking under `source`.
    async_rumble: bool,
    state: Mutex<State>,
    /// A device callback returned.
    returned: Condvar,
}

fn lock<T: ?Sized>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// SAFETY: the back pointers are set before the hub is shared and never
// change; what changes sits behind the mutex or is atomic.
unsafe impl Send for Hub {}
// SAFETY: as above.
unsafe impl Sync for Hub {}

static START: LazyLock<Instant> = LazyLock::new(Instant::now);

/// Microseconds, the clock of every timestamp we hand out.
fn now() -> u64 {
    START.elapsed().as_micros() as u64
}

impl Hub {
    fn new_with_async(source: Box<dyn Source>, one_pad: bool, async_rumble: bool) -> &'static Hub {
        let hub = Box::into_raw(Box::new(Hub {
            object: Object {
                vtable: &INPUT,
                hub: std::ptr::null(),
            },
            devices: std::array::from_fn(Device::new),
            source: Mutex::new(source),
            one_pad,
            async_rumble,
            state: Mutex::new(State {
                slots: Default::default(),
                callbacks: Vec::new(),
                pending: Vec::new(),
                running: Vec::new(),
                taps: Default::default(),
            }),
            returned: Condvar::new(),
        }));
        // SAFETY: just allocated and never freed; nothing else sees it yet.
        unsafe {
            (*hub).object.hub = hub;
            for device in &mut (*hub).devices {
                device.hub = hub;
            }
            &*hub
        }
    }

    #[cfg(test)]
    fn new(source: Box<dyn Source>, one_pad: bool) -> &'static Hub {
        Self::new_with_async(source, one_pad, false)
    }

    /// A hub over the host's input, polled from now on.
    fn start(source: Box<dyn Source>) -> &'static Hub {
        let hub = Self::new_with_async(source, one_pad(), cfg!(windows));
        hub.poll();
        let _ = std::thread::Builder::new()
            .name("victory-gameinput-poll".into())
            .spawn(move || {
                #[cfg(windows)]
                crate::title_thread();
                loop {
                    std::thread::sleep(POLL);
                    hub.poll();
                }
            });
        hub
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    /// Reads the host once; device callbacks run on the calling thread.
    fn poll(&self) {
        let c = controls();
        let (pads, ps_slots, keys, mouse) = {
            let mut source = lock(&self.source);
            let mut pads: [_; PADS] = std::array::from_fn(|slot| source.pad(slot));
            let ps_slots: [bool; PADS] =
                std::array::from_fn(|slot| source.pad_is_playstation(slot));
            padtape::apply(&mut pads);
            (pads, ps_slots, source.keys(), source.mouse(&c))
        };
        let keys = perf_key(keys);
        let any_ps_pressed = pads
            .iter()
            .zip(ps_slots.iter())
            .any(|(p, &is_ps)| is_ps && p.is_some_and(|s| s.pressed()));
        let any_xbox_pressed = pads
            .iter()
            .zip(ps_slots.iter())
            .any(|(p, &is_ps)| !is_ps && p.is_some_and(|s| s.pressed()));
        let any_pad_pressed = any_ps_pressed || any_xbox_pressed;
        if any_ps_pressed {
            note_input(LastInput::PlayStationPad);
        } else if any_xbox_pressed {
            note_input(LastInput::Pad);
        }
        #[cfg(windows)]
        {
            if any_pad_pressed {
                crate::mapmouse::on_pad_activity();
                menumouse::on_pad_activity();
            }
            update_pad_cursor(any_pad_pressed, !keys.is_empty());
        }
        let events = self.state().poll(
            &self.devices,
            self.one_pad,
            pads,
            any_pad_pressed,
            keys,
            &mouse,
            &c,
        );
        self.deliver(events);
    }

    /// Runs callbacks, never under our lock: they call back into us. One
    /// unregistered since the event was taken does not run, and
    /// `UnregisterCallback` waits for one that runs.
    fn deliver(&self, events: Vec<Event>) {
        let me = std::thread::current().id();
        for e in events {
            let r = e.registration;
            {
                let mut state = self.state();
                if !state.callbacks.iter().any(|c| c.token == r.token) {
                    continue;
                }
                state.running.push((r.token, me));
            }
            (r.callback)(
                r.token,
                r.context as *mut c_void,
                &self.devices[e.device],
                e.timestamp,
                e.current,
                e.previous,
            );
            let mut state = self.state();
            if let Some(i) = state.running.iter().position(|&x| x == (r.token, me)) {
                state.running.swap_remove(i);
            }
            self.returned.notify_all();
        }
    }

    fn index(&self, device: *const Device) -> Option<usize> {
        self.devices.iter().position(|d| std::ptr::eq(d, device))
    }
}

impl State {
    #[allow(clippy::too_many_arguments)]
    fn poll(
        &mut self,
        devices: &[Device; DEVICES],
        one_pad: bool,
        pads: [Option<PadState>; PADS],
        any_pad_pressed: bool,
        keys: Vec<KeyState>,
        mouse: &Mouse,
        c: &Controls,
    ) -> Vec<Event> {
        let now = now();
        let mut events = std::mem::take(&mut self.pending);
        if one_pad {
            // Keep short KB/M taps visible until the title reads the merged pad.
            let kbm = self.taps.poll(fallback_with(&keys, mouse, c), true, now);
            if !any_pad_pressed && (!keys.is_empty() || kbm.pressed()) {
                note_input(LastInput::KeyboardMouse);
            }
            let pad = pads.into_iter().flatten().fold(kbm, merged);
            self.update(devices, FALLBACK, Some(Value::Pad(pad)), now, &mut events);
            self.update(devices, KEYBOARD, Some(Value::Keys(keys)), now, &mut events);
            return events;
        }
        let any_pad = pads.iter().any(Option::is_some);
        for (slot, pad) in pads.into_iter().enumerate() {
            self.update(devices, slot, pad.map(Value::Pad), now, &mut events);
        }
        let fallback_pad = (!any_pad).then(|| self.taps.poll(fallback_with(&keys, mouse, c), true, now));
        if !any_pad_pressed && (!keys.is_empty() || fallback_pad.is_some_and(|p| p.pressed())) {
            note_input(LastInput::KeyboardMouse);
        }
        let fallback = fallback_pad.map(Value::Pad);
        if any_pad {
            self.taps.poll(PadState::default(), false, now);
        }
        self.update(devices, FALLBACK, fallback, now, &mut events);
        self.update(devices, KEYBOARD, Some(Value::Keys(keys)), now, &mut events);
        events
    }

    /// Records a device's state: a reading when it changed, callbacks when
    /// the device came or went.
    fn update(
        &mut self,
        devices: &[Device; DEVICES],
        index: usize,
        value: Option<Value>,
        now: u64,
        events: &mut Vec<Event>,
    ) {
        let slot = &mut self.slots[index];
        let was = slot.connected;
        slot.connected = value.is_some();
        if let Some(value) = value
            && (!was || slot.history.back().is_none_or(|r| r.value != value))
        {
            slot.sequence += 1;
            if slot.history.len() == HISTORY {
                slot.history.pop_front();
            }
            slot.history.push_back(Ref::new(Reading {
                vtable: &READING,
                refs: AtomicU32::new(1),
                device: &devices[index],
                sequence: slot.sequence,
                timestamp: now,
                value,
            }));
        }
        if was != slot.connected {
            tracing::info!(device = index, connected = !was, "input device");
            let (current, previous) = if was {
                (0, STATUS_CONNECTED)
            } else {
                (STATUS_CONNECTED, 0)
            };
            events.extend(
                self.callbacks
                    .iter()
                    .filter(|r| r.matches(devices, index) && r.status & STATUS_CONNECTED != 0)
                    .map(|r| r.event(index, now, current, previous)),
            );
        }
    }
}

#[cfg(windows)]
fn host() -> Box<dyn Source> {
    Box::new(host::Host::default())
}

#[cfg(not(windows))]
fn host() -> Box<dyn Source> {
    struct Nothing;
    impl Source for Nothing {
        fn pad(&mut self, _: usize) -> Option<PadState> {
            None
        }
        fn keys(&mut self) -> Vec<KeyState> {
            Vec::new()
        }
        fn rumble(&mut self, _: usize, _: u16, _: u16) {}
    }
    Box::new(Nothing)
}

static HUB: LazyLock<&'static Hub> = LazyLock::new(|| Hub::start(host()));

type This = *const Object;
type Out = *mut *const c_void;

/// The DLL's only export (ordinal 1): the input object, static and shared.
pub extern "system" fn GameInputCreate(out: *mut This) -> HRESULT {
    tracing::info!("GameInputCreate");
    #[cfg(windows)]
    install_console_ctrl_handler();
    if out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null; the title passes room for a pointer.
    unsafe { out.write(&HUB.object) };
    S_OK
}

fn hub(this: This) -> &'static Hub {
    // SAFETY: `this` is a hub's object; hubs are never freed.
    unsafe { &*(*this).hub }
}

/// Clears a COM out pointer and returns `hr`.
fn fail(out: Out, hr: HRESULT) -> HRESULT {
    if !out.is_null() {
        // SAFETY: checked non-null; the title passes room for a pointer.
        unsafe { out.write(std::ptr::null()) };
    }
    hr
}

/// Gives the title a reference to `reading`, or fails as with none.
fn hand(out: Out, reading: Option<&Ref>) -> HRESULT {
    match reading {
        _ if out.is_null() => E_INVALIDARG,
        Some(reading) => {
            // SAFETY: checked non-null; the title passes room for a pointer.
            unsafe { out.write(reading.share().cast()) };
            S_OK
        }
        None => fail(out, READING_NOT_FOUND),
    }
}

extern "system" fn no_interface(_: *const c_void, _iid: *const c_void, out: Out) -> HRESULT {
    tracing::warn!("input QueryInterface not implemented");
    fail(out, E_NOINTERFACE)
}
/// The input object and devices live as long as the process.
extern "system" fn add_ref(_: *const c_void) -> u32 {
    1
}

extern "system" fn timestamp(_: This) -> u64 {
    now()
}

extern "system" fn current_reading(
    this: This,
    kind: u32,
    device: *const Device,
    out: Out,
) -> HRESULT {
    let hub = hub(this);
    let state = hub.state();
    let newest = |i: usize| {
        state.slots[i]
            .history
            .back()
            .filter(|r| r.kind() & kind != 0)
    };
    let found = if device.is_null() {
        (0..DEVICES)
            .filter(|&i| state.slots[i].connected)
            .filter_map(newest)
            .max_by_key(|r| r.timestamp)
    } else {
        match hub.index(device) {
            None => return fail(out, E_INVALIDARG),
            Some(i) if !state.slots[i].connected => return fail(out, DEVICE_DISCONNECTED),
            Some(i) => newest(i),
        }
    };
    #[cfg(feature = "diagnostics")]
    tracing::trace!(
        kind = format_args!("{kind:#x}"),
        device = ?hub.index(device),
        sequence = found.map(|r| r.sequence),
        "current reading"
    );
    hand(out, found)
}

/// The reading after (`forward`) or before `reference` on its device.
fn relative(
    this: This,
    reference: *const Reading,
    kind: u32,
    device: *const Device,
    out: Out,
    forward: bool,
) -> HRESULT {
    if reference.is_null() {
        return fail(out, E_INVALIDARG);
    }
    let hub = hub(this);
    // SAFETY: a reading we handed out and the title still holds.
    let reference = unsafe { &*reference };
    // shortcut: with no device given only the reference's device is walked,
    // not every device's readings in time order; the title walks
    // only keyboard readings (one device) and the current pad's previous one.
    let Some(index) = hub.index(reference.device) else {
        return fail(out, E_INVALIDARG);
    };
    if !device.is_null() && !std::ptr::eq(device, reference.device) {
        return fail(out, E_INVALIDARG);
    }
    let state = hub.state();
    let history = &state.slots[index].history;
    if history
        .front()
        .is_none_or(|oldest| reference.sequence < oldest.sequence)
    {
        return fail(out, REFERENCE_TOO_OLD);
    }
    let wanted = |r: &&Ref| r.kind() & kind != 0;
    let found = if forward {
        history
            .iter()
            .filter(|r| r.sequence > reference.sequence)
            .find(wanted)
    } else {
        history
            .iter()
            .rev()
            .filter(|r| r.sequence < reference.sequence)
            .find(wanted)
    };
    hand(out, found)
}
extern "system" fn next_reading(
    this: This,
    reference: *const Reading,
    kind: u32,
    device: *const Device,
    out: Out,
) -> HRESULT {
    relative(this, reference, kind, device, out, true)
}
extern "system" fn previous_reading(
    this: This,
    reference: *const Reading,
    kind: u32,
    device: *const Device,
    out: Out,
) -> HRESULT {
    relative(this, reference, kind, device, out, false)
}
/// The device's reading at `time`, among those still kept.
extern "system" fn temporal_reading(
    this: This,
    time: u64,
    device: *const Device,
    out: Out,
) -> HRESULT {
    let hub = hub(this);
    let Some(index) = hub.index(device) else {
        return fail(out, E_INVALIDARG);
    };
    let state = hub.state();
    let history = &state.slots[index].history;
    hand(out, history.iter().rev().find(|r| r.timestamp <= time))
}

static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

fn token(out: *mut u64) -> HRESULT {
    if !out.is_null() {
        // SAFETY: checked non-null.
        unsafe { out.write(NEXT_TOKEN.fetch_add(1, Ordering::Relaxed)) };
    }
    S_OK
}

// shortcut: reading callbacks never run; the title registers none
// (it polls).
extern "system" fn register_reading(
    _: This,
    _device: *const c_void,
    _kind: u32,
    _threshold: f32,
    _context: *mut c_void,
    _callback: *const c_void,
    out: *mut u64,
) -> HRESULT {
    tracing::warn!("input reading callbacks are never called");
    token(out)
}

/// Device callbacks run on our poll thread when a device comes or goes.
/// Enumeration reports the devices already there: blocking on the caller's
/// thread before we return (the title registers holding a lock its callback
/// takes again), asynchronous on the next poll.
extern "system" fn register_device(
    this: This,
    device: *const Device,
    kind: u32,
    status: u32,
    enumeration: u32,
    context: *mut c_void,
    callback: Option<DeviceCallback>,
    out: *mut u64,
) -> HRESULT {
    let Some(callback) = callback else {
        return E_INVALIDARG;
    };
    let hub = hub(this);
    let registration = Registration {
        token: NEXT_TOKEN.fetch_add(1, Ordering::Relaxed),
        device: device as usize,
        kind,
        status,
        context: context as usize,
        callback,
    };
    let mut found = Vec::new();
    {
        let mut state = hub.state();
        if enumeration != 0 && status & STATUS_CONNECTED != 0 {
            let now = now();
            found = (0..DEVICES)
                .filter(|&i| state.slots[i].connected && registration.matches(&hub.devices, i))
                .map(|i| registration.event(i, now, STATUS_CONNECTED, 0))
                .collect();
        }
        tracing::info!(
            kind = format_args!("{kind:#x}"),
            enumeration,
            devices = found.len(),
            "input device callback"
        );
        state.callbacks.push(registration);
        if enumeration == ASYNC_ENUMERATION {
            state.pending.append(&mut found);
        }
    }
    if !out.is_null() {
        // SAFETY: checked non-null.
        unsafe { out.write(registration.token) };
    }
    hub.deliver(found);
    S_OK
}
/// Guide button and keyboard layout callbacks: neither ever changes here.
extern "system" fn register_other(
    _: This,
    _device: *const c_void,
    _context: *mut c_void,
    _callback: *const c_void,
    out: *mut u64,
) -> HRESULT {
    token(out)
}

fn forget(this: This, token: u64) {
    let mut state = hub(this).state();
    state.callbacks.retain(|r| r.token != token);
    state.pending.retain(|e| e.registration.token != token);
}
extern "system" fn stop_callback(this: This, token: u64) {
    forget(this, token);
}
/// Stops the callback, then waits up to `timeout` µs for a call of it that
/// is running; false on time-out, or from inside that callback (it cannot
/// wait for itself), as documented. Either way it is never called again.
extern "system" fn unregister_callback(this: This, token: u64, timeout: u64) -> bool {
    forget(this, token);
    let hub = hub(this);
    let me = std::thread::current().id();
    let deadline = Instant::now().checked_add(Duration::from_micros(timeout));
    let mut state = hub.state();
    loop {
        let running = state.running.iter().filter(|r| r.0 == token);
        if running.clone().any(|r| r.1 == me) {
            return false;
        }
        if running.count() == 0 {
            return true;
        }
        state = match deadline {
            None => hub.returned.wait(state).unwrap_or_else(PoisonError::into_inner),
            Some(deadline) => {
                let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                    return false;
                };
                let waited = hub.returned.wait_timeout(state, left);
                waited.unwrap_or_else(PoisonError::into_inner).0
            }
        };
    }
}

/// Dispatcher and aggregate device: no title of ours asks for them.
extern "system" fn create_dispatcher(_: This, out: Out) -> HRESULT {
    tracing::warn!("input dispatcher not implemented");
    fail(out, E_NOTIMPL)
}
extern "system" fn create_aggregate(_: This, _kind: u32, out: Out) -> HRESULT {
    tracing::warn!("aggregate input device not implemented");
    fail(out, E_NOTIMPL)
}
extern "system" fn find_by_id(this: This, id: *const [u8; 32], out: Out) -> HRESULT {
    if id.is_null() || out.is_null() {
        return fail(out, E_INVALIDARG);
    }
    // SAFETY: checked non-null; the title passes a device id.
    let id = unsafe { &*id };
    match hub(this).devices.iter().find(|d| d.info.id == *id) {
        Some(device) => {
            // SAFETY: checked non-null.
            unsafe { out.write((device as *const Device).cast()) };
            S_OK
        }
        None => fail(out, DEVICE_NOT_FOUND),
    }
}
/// Lookup by object, platform handle or platform string: our devices have
/// none of these.
extern "system" fn find_device(_: This, _value: *const c_void, out: Out) -> HRESULT {
    fail(out, DEVICE_NOT_FOUND)
}
extern "system" fn enable_oem_device(
    _: This,
    _vendor: u16,
    _product: u16,
    _interface: u8,
    _collection: u8,
) -> HRESULT {
    S_OK
}
extern "system" fn set_focus_policy(_: This, _policy: u32) {}

static INPUT: Table<22> = Table([
    no_interface as *const (),        // 0x00
    add_ref as *const (),             // 0x08 AddRef
    add_ref as *const (),             // 0x10 Release
    timestamp as *const (),           // 0x18
    current_reading as *const (),     // 0x20
    next_reading as *const (),        // 0x28
    previous_reading as *const (),    // 0x30
    temporal_reading as *const (),    // 0x38
    register_reading as *const (),    // 0x40
    register_device as *const (),     // 0x48
    register_other as *const (),      // 0x50 guide button
    register_other as *const (),      // 0x58 keyboard layout
    stop_callback as *const (),       // 0x60
    unregister_callback as *const (), // 0x68
    create_dispatcher as *const (),   // 0x70
    create_aggregate as *const (),    // 0x78
    find_by_id as *const (),          // 0x80
    find_device as *const (),         // 0x88 by object
    find_device as *const (),         // 0x90 by platform handle
    find_device as *const (),         // 0x98 by platform string
    enable_oem_device as *const (),   // 0xa0
    set_focus_policy as *const (),    // 0xa8
]);

extern "system" fn device_info(this: *const Device) -> *const DeviceInfo {
    // SAFETY: one of our devices.
    unsafe { &(*this).info }
}
extern "system" fn device_status(this: *const Device) -> u32 {
    // SAFETY: one of our devices.
    let device = unsafe { &*this };
    if device.hub().state().slots[device.index].connected {
        STATUS_CONNECTED
    } else {
        0
    }
}
// XInput has no trigger motors, so on Xbox controllers trigger levels are
// ignored; when DualSense adaptive triggers are enabled (`VICTORY_DS_TRIGGERS`),
// `params[2]` and `params[3]` drive the DualSense trigger actuators as vibration
// (or wall resistance with `VICTORY_DS_TRIGGER_RUMBLE=wall`).
extern "system" fn set_rumble(this: *const Device, params: *const [f32; 4]) {
    // SAFETY: one of our devices.
    let device = unsafe { &*this };
    let one_pad = device.hub().one_pad;
    if device.index >= PADS && !(one_pad && device.index == FALLBACK) {
        return;
    }
    let [low, high, left_trigger, right_trigger] = if params.is_null() {
        [0.0; 4]
    } else {
        // SAFETY: checked non-null; four motor levels.
        unsafe { *params }
    };
    if playstation::triggers_enabled() {
        playstation::set_levels(left_trigger, right_trigger);
    }
    let speed = |level: f32| (level.clamp(0.0, 1.0) * f32::from(u16::MAX)) as u16;
    let (low_u16, high_u16) = (speed(low), speed(high));
    #[cfg(windows)]
    if device.hub().async_rumble {
        // O(1) non-blocking dispatch: never lock `hub.source` or stall the
        // title's input thread inside blocking `XInputSetState`.
        if one_pad {
            host::queue_rumble_all(low_u16, high_u16);
        } else {
            host::queue_rumble_slot(device.index, low_u16, high_u16);
        }
        return;
    }
    let mut source = lock(&device.hub().source);
    if one_pad {
        // The one pad is every host pad.
        for slot in 0..PADS {
            if source.pad(slot).is_some() {
                source.rumble(slot, low_u16, high_u16);
            }
        }
    } else {
        source.rumble(device.index, low_u16, high_u16);
    }
}
extern "system" fn unsupported<const SLOT: usize>(_: *const c_void) -> HRESULT {
    tracing::warn!(
        slot = format_args!("{SLOT:#x}"),
        "input device method not implemented"
    );
    E_NOTIMPL
}

static DEVICE: Table<21> = Table([
    no_interface as *const (),        // 0x00
    add_ref as *const (),             // 0x08 AddRef
    add_ref as *const (),             // 0x10 Release
    device_info as *const (),         // 0x18
    device_status as *const (),       // 0x20
    unsupported::<0x28> as *const (), // battery
    unsupported::<0x30> as *const (), // force feedback
    unsupported::<0x38> as *const (), //
    unsupported::<0x40> as *const (), //
    unsupported::<0x48> as *const (), // haptics
    set_rumble as *const (),          // 0x50
    unsupported::<0x58> as *const (), // input synchronization
    unsupported::<0x60> as *const (), //
    unsupported::<0x68> as *const (), // power off
    unsupported::<0x70> as *const (), // raw device access
    unsupported::<0x78> as *const (), //
    unsupported::<0x80> as *const (), //
    unsupported::<0x88> as *const (), //
    unsupported::<0x90> as *const (), //
    unsupported::<0x98> as *const (), //
    unsupported::<0xa0> as *const (), //
]);

fn reading<'a>(this: *const Reading) -> &'a Reading {
    // SAFETY: a reading we handed out and the title still holds.
    unsafe { &*this }
}
extern "system" fn reading_add_ref(this: *const Reading) -> u32 {
    reading(this).refs.fetch_add(1, Ordering::Relaxed) + 1
}
extern "system" fn reading_release(this: *const Reading) -> u32 {
    let left = reading(this).refs.fetch_sub(1, Ordering::AcqRel) - 1;
    if left == 0 {
        // SAFETY: the last reference is gone; `Ref::new` boxed it.
        drop(unsafe { Box::from_raw(this.cast_mut()) });
    }
    left
}
extern "system" fn input_kind(this: *const Reading) -> u32 {
    reading(this).kind()
}
extern "system" fn sequence_number(this: *const Reading, kind: u32) -> u64 {
    let reading = reading(this);
    if reading.kind() & kind != 0 {
        reading.sequence
    } else {
        0
    }
}
extern "system" fn reading_timestamp(this: *const Reading) -> u64 {
    reading(this).timestamp
}
extern "system" fn reading_device(this: *const Reading, out: *mut *const Device) {
    if !out.is_null() {
        // SAFETY: checked non-null; devices need no reference.
        unsafe { out.write(reading(this).device) };
    }
}
extern "system" fn key_count(this: *const Reading) -> u32 {
    match &reading(this).value {
        Value::Keys(keys) => keys.len() as u32,
        Value::Pad(_) => 0,
    }
}
extern "system" fn key_state(this: *const Reading, count: u32, out: *mut KeyState) -> u32 {
    let Value::Keys(keys) = &reading(this).value else {
        return 0;
    };
    if out.is_null() {
        return 0;
    }
    let n = keys.len().min(count as usize);
    // SAFETY: the title passes room for `count` keys.
    unsafe { std::ptr::copy_nonoverlapping(keys.as_ptr(), out, n) };
    n as u32
}
extern "system" fn gamepad_state(this: *const Reading, out: *mut PadState) -> bool {
    match &reading(this).value {
        Value::Pad(state) if !out.is_null() => {
            // SAFETY: checked non-null.
            unsafe { out.write(*state) };
            let device = reading(this).device;
            // SAFETY: a device we handed out; its hub backpointer is set.
            let device = unsafe { &*device };
            if device.index == FALLBACK {
                // The stand-in's short taps are spent once the title reads them.
                device.hub().state().taps.read(*state);
            }
            true
        }
        _ => false,
    }
}
/// Kinds our devices do not have: no count, no state.
extern "system" fn nothing(_: *const c_void) -> usize {
    0
}

static READING: Table<25> = Table([
    no_interface as *const (),      // 0x00
    reading_add_ref as *const (),   // 0x08
    reading_release as *const (),   // 0x10
    input_kind as *const (),        // 0x18
    sequence_number as *const (),   // 0x20
    reading_timestamp as *const (), // 0x28
    reading_device as *const (),    // 0x30
    nothing as *const (),           // 0x38 raw report
    nothing as *const (),           // 0x40 controller axes, buttons, switches
    nothing as *const (),           // 0x48
    nothing as *const (),           // 0x50
    nothing as *const (),           // 0x58
    nothing as *const (),           // 0x60
    nothing as *const (),           // 0x68
    key_count as *const (),         // 0x70
    key_state as *const (),         // 0x78
    nothing as *const (),           // 0x80 mouse
    nothing as *const (),           // 0x88 touch
    nothing as *const (),           // 0x90
    nothing as *const (),           // 0x98 motion
    nothing as *const (),           // 0xa0 arcade stick
    nothing as *const (),           // 0xa8 flight stick
    gamepad_state as *const (),     // 0xb0
    nothing as *const (),           // 0xb8 racing wheel
    nothing as *const (),           // 0xc0 UI navigation
]);

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "gameinput",
        dlls: &["gameinput.dll"],
        // Titles import it by ordinal only.
        exports: vec![HleExport {
            name: "#1",
            address: GameInputCreate as *const () as usize,
        }],
    }
}

/// Applies the `0xE000` extended-key scan-code prefix for navigation, arrow,
/// numpad-divide, Windows/Apps, and right-side modifier keys.
fn extended_scan_code(vk: u8, raw_scan: u32) -> u32 {
    let extended = matches!(
        vk,
        0x21..=0x28 | 0x2D | 0x2E | 0x5B..=0x5D | 0x6F | 0xA3 | 0xA5
    );
    if extended {
        raw_scan | 0xE000
    } else {
        raw_scan
    }
}

/// Host input: XInput pads, Sony pads over raw HID, and the event-driven
/// Raw Input keyboard while our process has focus.
#[cfg(windows)]
mod host {
    use std::time::{Duration, Instant};

    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, MAPVK_VK_TO_VSC_EX, MapVirtualKeyW,
    };
    use windows_sys::Win32::UI::Input::XboxController::{
        XINPUT_GAMEPAD, XINPUT_GAMEPAD_A, XINPUT_GAMEPAD_B, XINPUT_GAMEPAD_BACK,
        XINPUT_GAMEPAD_DPAD_DOWN, XINPUT_GAMEPAD_DPAD_LEFT, XINPUT_GAMEPAD_DPAD_RIGHT,
        XINPUT_GAMEPAD_DPAD_UP, XINPUT_GAMEPAD_LEFT_SHOULDER, XINPUT_GAMEPAD_LEFT_THUMB,
        XINPUT_GAMEPAD_RIGHT_SHOULDER, XINPUT_GAMEPAD_RIGHT_THUMB, XINPUT_GAMEPAD_START,
        XINPUT_GAMEPAD_X, XINPUT_GAMEPAD_Y, XINPUT_STATE, XINPUT_VIBRATION, XInputGetState,
        XInputSetState,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId,
    };

    use super::*;

    /// Asking XInput about an empty slot can block up to 67 ms, so a dedicated
    /// background thread probes empty slots this often; the 8 ms poll thread
    /// only queries slots already known to be connected.
    const EMPTY_SLOT_RECHECK: Duration = Duration::from_secs(1);

    /// XInput slots currently connected (updated by the background probe thread
    /// and cleared immediately when a live read fails).
    static XINPUT_CONNECTED: [AtomicBool; PADS] = [const { AtomicBool::new(false) }; PADS];

    /// Pending rumble speeds per XInput slot: `RUMBLE_SET | (low << 16) | high`.
    const RUMBLE_SET: u64 = 1 << 32;
    static XINPUT_RUMBLE_PENDING: [AtomicU64; PADS] = [const { AtomicU64::new(0) }; PADS];

    fn probe_empty_slots() {
        for (slot, connected) in XINPUT_CONNECTED.iter().enumerate() {
            if connected.load(Ordering::Relaxed) {
                continue;
            }
            let mut state = XINPUT_STATE::default();
            // SAFETY: room for the state.
            let found = unsafe { XInputGetState(slot as u32, &mut state) } == 0;
            connected.store(found, Ordering::Relaxed);
        }
    }

    fn ensure_xinput_slot_thread() {
        static STARTED: std::sync::Once = std::sync::Once::new();
        STARTED.call_once(|| {
            // Probe once synchronously so the very first poll sees attached pads.
            probe_empty_slots();
            let _ = std::thread::Builder::new()
                .name("victory-xinput-slots".into())
                .spawn(|| loop {
                    std::thread::sleep(EMPTY_SLOT_RECHECK);
                    probe_empty_slots();
                });
        });
    }

    fn ensure_xinput_rumble_thread() {
        static STARTED: std::sync::Once = std::sync::Once::new();
        STARTED.call_once(|| {
            let _ = std::thread::Builder::new()
                .name("victory-xinput-rumble".into())
                .spawn(|| loop {
                    std::thread::sleep(POLL);
                    for (slot, pending) in XINPUT_RUMBLE_PENDING.iter().enumerate() {
                        let wanted = pending.swap(0, Ordering::AcqRel);
                        if wanted & RUMBLE_SET == 0
                            || !XINPUT_CONNECTED[slot].load(Ordering::Relaxed)
                        {
                            continue;
                        }
                        let speeds = XINPUT_VIBRATION {
                            wLeftMotorSpeed: (wanted >> 16) as u16,
                            wRightMotorSpeed: wanted as u16,
                        };
                        // SAFETY: valid vibration struct on a connected XInput slot.
                        unsafe { XInputSetState(slot as u32, &speeds) };
                    }
                });
        });
    }

    /// Lock-free O(1) rumble dispatch for one slot (XInput async thread or HID).
    pub(super) fn queue_rumble_slot(slot: usize, low: u16, high: u16) {
        if slot >= PADS {
            return;
        }
        if XINPUT_CONNECTED[slot].load(Ordering::Relaxed) {
            ensure_xinput_rumble_thread();
            let packed = RUMBLE_SET | (u64::from(low) << 16) | u64::from(high);
            XINPUT_RUMBLE_PENDING[slot].store(packed, Ordering::Release);
        } else {
            hid::devices::rumble_slot(slot, low, high);
        }
    }

    /// Lock-free O(1) rumble dispatch to every connected XInput and Sony HID pad.
    pub(super) fn queue_rumble_all(low: u16, high: u16) {
        for slot in 0..PADS {
            if XINPUT_CONNECTED[slot].load(Ordering::Relaxed) {
                queue_rumble_slot(slot, low, high);
            } else if hid::devices::slot_is_playstation(slot) {
                hid::devices::rumble_slot(slot, low, high);
            }
        }
    }

    /// Zeroes rumble motors on any XInput slot previously seen connected (idempotent).
    pub(super) fn stop_xinput_rumble() {
        let zero = XINPUT_VIBRATION {
            wLeftMotorSpeed: 0,
            wRightMotorSpeed: 0,
        };
        for (slot, connected) in XINPUT_CONNECTED.iter().enumerate() {
            XINPUT_RUMBLE_PENDING[slot].store(0, Ordering::Relaxed);
            if connected.swap(false, Ordering::Relaxed) {
                // SAFETY: plain vibration reset on an XInput slot.
                unsafe { XInputSetState(slot as u32, &zero) };
            }
        }
    }

    const BUTTONS: [(u16, u32); 14] = [
        (XINPUT_GAMEPAD_START, MENU),
        (XINPUT_GAMEPAD_BACK, VIEW),
        (XINPUT_GAMEPAD_A, A),
        (XINPUT_GAMEPAD_B, B),
        (XINPUT_GAMEPAD_X, X),
        (XINPUT_GAMEPAD_Y, Y),
        (XINPUT_GAMEPAD_DPAD_UP, UP),
        (XINPUT_GAMEPAD_DPAD_DOWN, DOWN),
        (XINPUT_GAMEPAD_DPAD_LEFT, LEFT),
        (XINPUT_GAMEPAD_DPAD_RIGHT, RIGHT),
        (XINPUT_GAMEPAD_LEFT_SHOULDER, LEFT_SHOULDER),
        (XINPUT_GAMEPAD_RIGHT_SHOULDER, RIGHT_SHOULDER),
        (XINPUT_GAMEPAD_LEFT_THUMB, LEFT_STICK),
        (XINPUT_GAMEPAD_RIGHT_THUMB, RIGHT_STICK),
    ];

    /// Raw values, no dead zone: titles apply their own.
    pub(super) fn convert(pad: &XINPUT_GAMEPAD) -> PadState {
        let stick = |v: i16| (f32::from(v) / 32767.0).max(-1.0);
        PadState {
            buttons: BUTTONS
                .iter()
                .filter(|(host, _)| pad.wButtons & host != 0)
                .fold(0, |all, (_, bit)| all | bit),
            left_trigger: f32::from(pad.bLeftTrigger) / 255.0,
            right_trigger: f32::from(pad.bRightTrigger) / 255.0,
            left_x: stick(pad.sThumbLX),
            left_y: stick(pad.sThumbLY),
            right_x: stick(pad.sThumbRX),
            right_y: stick(pad.sThumbRY),
        }
    }

    fn make_key_state(vk: u8) -> KeyState {
        // SAFETY: plain query.
        let raw_scan = unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC_EX) };
        KeyState {
            scan_code: extended_scan_code(vk, raw_scan),
            virtual_key: vk,
            // shortcut: no characters (code point 0);
            // the title reads scan codes and virtual keys only.
            ..Default::default()
        }
    }

    #[derive(Default)]
    pub(super) struct Host {
        /// The mouse's velocity (counts a second) and when it was last read.
        mouse: (f32, f32, Option<Instant>),
        /// Positional 360° virtual right stick for Weapon Wheel / Alt / minigames.
        pos_stick: [f32; 2],
        /// Active positional stick mode (0 = off, 1 = wheel, 2 = Alt, 3 = minigame).
        pos_mode: u8,
        /// Last time keyboard Right-Stick keys (`I/J/K/L`) were held (1.5 s grace
        /// window in vehicles so alternating WASD + IJKL keeps W/S on Left Stick).
        last_look_key: Option<Instant>,
        /// Whether native HID pads were allowed on the previous poll.
        hid_allowed: bool,
        /// Sony pads on raw HID, in the slots XInput leaves free.
        hid: hid::devices::Pads,
        /// Event-driven Raw Input keyboard tracker (with automatic polling fallback).
        keyboard: keyboard::Keyboard,
    }

    impl Host {
        /// A Sony pad in `slot`, when XInput-first remapper coexistence
        /// (`playstation::use_native_hid`) allows native HID pads.
        fn hid_pad(&mut self, slot: usize) -> Option<PadState> {
            let any_xinput = XINPUT_CONNECTED.iter().any(|c| c.load(Ordering::Relaxed));
            if !playstation::use_native_hid(any_xinput) {
                if self.hid_allowed {
                    self.hid.release_all_slots();
                    self.hid_allowed = false;
                }
                return None;
            }
            self.hid_allowed = true;
            let mut pad = self.hid.pad(slot)?;
            if slot == 0 {
                for vk in scripted() {
                    if let Some(&(_, button)) =
                        super::FALLBACK_BUTTONS.iter().find(|(key, _)| *key == vk)
                    {
                        pad.buttons |= button;
                    }
                }
            }
            Some(pad)
        }
    }

    impl Source for Host {
        fn pad(&mut self, slot: usize) -> Option<PadState> {
            ensure_xinput_slot_thread();
            if !XINPUT_CONNECTED[slot].load(Ordering::Relaxed) {
                return self.hid_pad(slot);
            }
            let mut state = XINPUT_STATE::default();
            // SAFETY: room for the state.
            if unsafe { XInputGetState(slot as u32, &mut state) } != 0 {
                XINPUT_CONNECTED[slot].store(false, Ordering::Relaxed);
                return self.hid_pad(slot);
            }
            if hid::devices::slot_is_playstation(slot) {
                self.hid.release_slot(slot);
            }
            #[allow(unused_mut)]
            let mut pad = convert(&state.Gamepad);
            // The scripted keys (`VICTORY_KEYS`) also press the first
            // pad's buttons, by the stand-in pad's table: with a real pad
            // connected the stand-in is not there, and a title that listens
            // to the pad (the title's start screen) saw nothing.
            if slot == 0 {
                for vk in scripted() {
                    if let Some(&(_, button)) =
                        super::FALLBACK_BUTTONS.iter().find(|(key, _)| *key == vk)
                    {
                        pad.buttons |= button;
                    }
                }
            }
            Some(pad)
        }

        fn pad_is_playstation(&self, slot: usize) -> bool {
            !XINPUT_CONNECTED[slot].load(Ordering::Relaxed)
                && hid::devices::slot_is_playstation(slot)
        }

        fn keys(&mut self) -> Vec<KeyState> {
            let mut out = Vec::new();
            for vk in scripted() {
                if !out.iter().any(|k: &KeyState| k.virtual_key == vk) {
                    out.push(make_key_state(vk));
                }
            }
            self.keyboard.held_into(focused(), &mut out, make_key_state);
            out
        }

        fn mouse(&mut self, c: &Controls) -> Mouse {
            use std::sync::atomic::Ordering::Relaxed;
            // Refresh the direct camera's radial-wheel hint off the camera thread.
            if crate::mousehook::active() {
                crate::mousehook::refresh_radial_wheel_cache();
            }
            let (dx, dy) = MOUSE_MOVED.take();
            let now = Instant::now();
            let dt = self
                .mouse
                .2
                .map_or(0.008, |t| now.duration_since(t).as_secs_f32())
                .clamp(0.001, 0.1);
            self.mouse.2 = Some(now);
            if !focused() {
                self.mouse.0 = 0.0;
                self.mouse.1 = 0.0;
                self.pos_stick = [0.0; 2];
                self.pos_mode = 0;
                POSITIONAL_STICK_ACTIVE.store(false, Relaxed);
                return Mouse::default();
            }
            // Live physical mouse buttons as a bitmask (VKs 1, 2, 4, 5, 6).
            let physical = [0x01_u8, 0x02, 0x04, 0x05, 0x06]
                .into_iter()
                // SAFETY: plain queries.
                .filter(|&vk| unsafe { GetAsyncKeyState(i32::from(vk)) } < 0)
                .fold(0u32, |mask, vk| mask | (1 << vk));

            // Track UI <-> world transitions so a menu click still held when the
            // menu closes is swallowed until released rather than firing a shot.
            let ui = menumouse::ui_mode();
            let was_ui = UI_WAS_ON.swap(ui != menumouse::UiMode::None, Relaxed);
            if ui != menumouse::UiMode::None && !was_ui {
                forget_buttons();
                WHEEL_ACCUM.store(0, Relaxed);
                crate::native_actions::clear_wheel();
            } else if ui == menumouse::UiMode::None && was_ui {
                SWALLOWED.store(physical, Relaxed);
                forget_buttons();
            }
            FOCUS_CLICK.fetch_and(physical, Relaxed);
            SWALLOWED.fetch_and(physical, Relaxed);

            if ui != menumouse::UiMode::None {
                self.mouse.0 = 0.0;
                self.mouse.1 = 0.0;
                self.pos_stick = [0.0; 2];
                self.pos_mode = 0;
                POSITIONAL_STICK_ACTIVE.store(false, Relaxed);
                let menu_pad = if ui == menumouse::UiMode::Menu {
                    menumouse::pad(physical)
                } else {
                    PadState::default()
                };
                return Mouse {
                    menu_pad,
                    ui_active: true,
                    ..Default::default()
                };
            }

            let swallowed = ignored_buttons() & physical;
            let buttons: Vec<u8> = [0x01_u8, 0x02, 0x04, 0x05, 0x06]
                .into_iter()
                .filter(|&vk| {
                    swallowed & (1 << vk) == 0 && (latched(vk) || physical & (1 << vk) != 0)
                })
                .collect();

            // Check whether keyboard Right-Stick look keys (`I/J/K/L`) are held
            // or were used within 1.5 s (yields vehicle driving remaps in
            // two-stick minigames).
            let look_keys_held = c.keys[LOOK_START..LOOK_START + 4].iter().any(|pair| {
                pair.iter().any(|&vk| {
                    vk != 0
                        // SAFETY: plain query.
                        && unsafe { GetAsyncKeyState(i32::from(vk)) } < 0
                })
            });
            if look_keys_held {
                self.last_look_key = Some(now);
            }
            let look_keys_recent = look_keys_held
                || self
                    .last_look_key
                    .is_some_and(|t| now.duration_since(t) < Duration::from_millis(1500));

            let unlocked = user_unlocked();
            let radial_wheel = crate::mousehook::is_radial_wheel_active();
            let rs_mouse_held = !unlocked && right_stick_mouse_active();
            let true_cinematic = crate::vehicle::is_true_cinematic_camera_active();
            let any_cinematic = crate::vehicle::is_cinematic_camera_active();
            let current_seat = std::cell::LazyCell::new(crate::vehicle::seat);
            let stick_ctx = crate::native_actions::right_stick_context(|| *current_seat);
            let native_minigame = !unlocked
                && !radial_wheel
                && stick_ctx == crate::native_actions::StickContext::Minigame;
            let camera_locked = native_minigame
                || (stick_ctx == crate::native_actions::StickContext::Idle
                    && crate::mousehook::active()
                    && !unlocked
                    && !radial_wheel
                    && !true_cinematic
                    && crate::mousehook::camera_locked_for_minigame());
            let minigame_override = rs_mouse_held
                || look_keys_recent
                || native_minigame
                || (camera_locked && !any_cinematic);

            let pos_mode = if c.mouse && !unlocked && !stick_drag_active() && !flight_mouse_active()
            {
                positional_mode(
                    radial_wheel,
                    rs_mouse_held,
                    camera_locked,
                    stick_ctx == crate::native_actions::StickContext::Radio,
                )
            } else {
                0
            };
            POSITIONAL_STICK_ACTIVE.store(pos_mode != 0, Relaxed);

            if pos_mode != 0 {
                if self.pos_mode != pos_mode {
                    self.pos_stick = [0.0; 2];
                    self.pos_mode = pos_mode;
                }
                let scale = c.sensitivity * 0.008;
                let y_sign = if c.invert_y { 1.0 } else { -1.0 };
                let (mut x, mut y) = (
                    self.pos_stick[0] + (dx as f32) * scale,
                    self.pos_stick[1] + (dy as f32) * y_sign * scale,
                );
                let r = x.hypot(y);
                if r > 1.0 {
                    x /= r;
                    y /= r;
                }
                self.pos_stick = [x, y];
                self.mouse.0 = 0.0;
                self.mouse.1 = 0.0;
                return Mouse {
                    buttons,
                    x,
                    y,
                    dx,
                    dy,
                    menu_pad: PadState::default(),
                    ui_active: false,
                    minigame_override,
                };
            }
            self.pos_stick = [0.0; 2];
            self.pos_mode = 0;

            if !c.mouse || unlocked {
                return Mouse {
                    buttons,
                    dx,
                    dy,
                    minigame_override,
                    ..Default::default()
                };
            }
            // Smoothed over about 25 ms: the title reads the pad once a frame.
            let a = (dt / 0.025).min(1.0);
            self.mouse.0 += (dx as f32 / dt - self.mouse.0) * a;
            self.mouse.1 += (dy as f32 / dt - self.mouse.1) * a;
            // The direct 1:1 camera hook owns the look while it is live, and a
            // puzzle drag owns the mouse while its key is held; the emulated
            // stick contributes nothing then (no double application).
            let (x, y) = if (crate::mousehook::camera_live() || stick_drag_active())
                && !flight_mouse_active()
            {
                (0.0, 0.0)
            } else {
                // Slower while aiming an armed weapon (`VICTORY_ADS_SENS`).
                let scale = look_scale();
                mouse_stick(self.mouse.0 * scale, self.mouse.1 * scale, c)
            };
            Mouse {
                buttons,
                x,
                y,
                dx,
                dy,
                menu_pad: PadState::default(),
                ui_active: false,
                minigame_override,
            }
        }

        fn rumble(&mut self, slot: usize, low: u16, high: u16) {
            queue_rumble_slot(slot, low, high);
        }
    }

    /// A scripted key's virtual key: a letter, a digit, or `Enter`, `Esc`,
    /// `Tab`, `Back`, `Up`, `Down`, `Left`, `Right`.
    fn key_code(name: &str) -> Option<u8> {
        Some(match name.trim() {
            "Enter" => 0x0D,
            "Esc" => 0x1B,
            "Tab" => 0x09,
            "Back" => 0x08,
            "Up" => 0x26,
            "Down" => 0x28,
            "Left" => 0x25,
            "Right" => 0x27,
            k if k.len() == 1 && k.as_bytes()[0].is_ascii_alphanumeric() => {
                k.as_bytes()[0].to_ascii_uppercase()
            }
            _ => return None,
        })
    }

    /// Debugging aid: `VICTORY_KEYS=<seconds>:<key>,...` holds each key for
    /// 0.2 s that long after input starts (`<from>-<to>:<key>`: all that
    /// time), with or without focus. Keys as [`key_code`] names them (the
    /// stand-in pad's table maps them to buttons). Also supports
    /// `VICTORY_KEYS_UNTIL=<file>` (stops scripted keys once that file exists)
    /// and [`live`] (`VICTORY_KEYS_FILE`).
    fn scripted() -> Vec<u8> {
        use std::sync::atomic::Ordering::Relaxed;
        static SCRIPT: LazyLock<(Instant, Vec<(Duration, Duration, u8)>)> = LazyLock::new(|| {
            let list = std::env::var("VICTORY_KEYS").unwrap_or_default();
            let keys = list.split(',').filter_map(|entry| {
                let (at, key) = entry.split_once(':')?;
                let vk = key_code(key)?;
                let time = |t: &str| Duration::try_from_secs_f64(t.trim().parse().ok()?).ok();
                let (from, to) = match at.split_once('-') {
                    Some((from, to)) => (time(from)?, time(to)?),
                    None => (time(at)?, time(at)? + Duration::from_millis(200)),
                };
                Some((from, to, vk))
            });
            (Instant::now(), keys.collect())
        });
        static UNTIL: LazyLock<Option<std::path::PathBuf>> = LazyLock::new(|| {
            std::env::var_os("VICTORY_KEYS_UNTIL")
                .filter(|v| !v.is_empty())
                .map(Into::into)
        });
        static OVER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        let (start, keys) = &*SCRIPT;
        let mut down: Vec<u8> = if keys.is_empty() || OVER.load(Relaxed) {
            Vec::new()
        } else {
            let now = start.elapsed();
            let due: Vec<u8> = keys
                .iter()
                .filter(|&&(from, to, _)| (from..to).contains(&now))
                .map(|&(_, _, vk)| vk)
                .collect();
            if !due.is_empty() && UNTIL.as_ref().is_some_and(|file| file.exists()) {
                OVER.store(true, Relaxed);
                tracing::info!(
                    "VICTORY_KEYS: the file of VICTORY_KEYS_UNTIL is there, no more scripted keys"
                );
                Vec::new()
            } else {
                due
            }
        };
        for vk in live() {
            if !down.contains(&vk) {
                down.push(vk);
            }
        }
        down
    }

    /// A key [`live`] holds: from `from` for `hold`.
    struct LiveKey {
        from: Instant,
        hold: Duration,
        vk: u8,
    }

    /// One line of `VICTORY_KEYS_FILE`: `<key> [<hold s> [<after s>]]`, held
    /// 0.2 s by default, starting `after` seconds after it is read (0 by
    /// default). `None` for a line that says nothing of the kind.
    fn live_line(line: &str, read: Instant) -> Option<LiveKey> {
        let mut words = line.split_whitespace();
        let vk = key_code(words.next()?)?;
        let mut seconds = || {
            words
                .next()
                .and_then(|w| w.parse::<f64>().ok())
                .and_then(|s| Duration::try_from_secs_f64(s).ok())
        };
        let hold = seconds()
            .unwrap_or(Duration::from_millis(200))
            .min(Duration::from_secs(60));
        let after = seconds().unwrap_or_default().min(Duration::from_secs(600));
        Some(LiveKey {
            from: read + after,
            hold,
            vk,
        })
    }

    /// Debugging aid for a driver outside the process:
    /// `VICTORY_KEYS_FILE=<file>`, a text file the driver appends lines to
    /// while the title runs, each `<key> [<hold seconds> [<after seconds>]]`.
    fn live() -> Vec<u8> {
        use std::io::{Read, Seek, SeekFrom};
        use std::sync::Mutex;
        static KEYS: Mutex<Vec<LiveKey>> = Mutex::new(Vec::new());
        static STARTED: std::sync::Once = std::sync::Once::new();
        STARTED.call_once(|| {
            let Some(path) = std::env::var_os("VICTORY_KEYS_FILE") else {
                return;
            };
            tracing::info!(
                file = %std::path::Path::new(&path).display(),
                "keys are read from a file as it grows (VICTORY_KEYS_FILE)"
            );
            let _ = std::thread::Builder::new()
                .name("victory-keys-file".into())
                .spawn(move || {
                    let mut at = std::fs::metadata(&path).map_or(0, |m| m.len());
                    let mut rest = String::new();
                    loop {
                        std::thread::sleep(Duration::from_millis(50));
                        let Ok(mut file) = std::fs::File::open(&path) else {
                            continue;
                        };
                        let len = file.metadata().map_or(0, |m| m.len());
                        if len < at {
                            at = 0;
                            rest.clear();
                        }
                        if len == at || file.seek(SeekFrom::Start(at)).is_err() {
                            continue;
                        }
                        let mut bytes = Vec::new();
                        let Ok(n) = file.read_to_end(&mut bytes) else {
                            continue;
                        };
                        at += n as u64;
                        rest.push_str(&String::from_utf8_lossy(&bytes));
                        let read = Instant::now();
                        let Some(end) = rest.rfind('\n') else {
                            continue;
                        };
                        let lines: String = rest.drain(..=end).collect();
                        let mut keys = KEYS.lock().unwrap_or_else(|e| e.into_inner());
                        for line in lines.lines().filter(|l| !l.trim().is_empty()) {
                            match live_line(line, read) {
                                Some(key) => keys.push(key),
                                None => tracing::warn!(line, "VICTORY_KEYS_FILE: not a key line"),
                            }
                        }
                    }
                });
        });
        let now = Instant::now();
        let mut keys = KEYS.lock().unwrap_or_else(|e| e.into_inner());
        keys.retain(|k| now < k.from + k.hold);
        keys.iter().filter(|k| k.from <= now).map(|k| k.vk).collect()
    }

    /// The keyboard's keys held, from the keyboard's raw input
    /// (`VICTORY_RAW_KEYS=0`: every key asked at every poll, as before).
    ///
    /// Asking Windows about each of 240 keys every 8 ms was 30,000 calls a
    /// second (~0.4 core). Raw input tells of each press and release; at each
    /// poll only the keys held are asked about (a release raw input missed
    /// does not stick), and every [`FULL_EVERY`] polls, and when focus comes
    /// back, all of them. A key held that raw input never told of, three such
    /// times in a row: raw input is off for the rest of the run.
    mod keyboard {
        use windows_sys::Win32::Foundation::HWND;
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
        use windows_sys::Win32::UI::Input::{
            GetRawInputData, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RID_INPUT,
            RIDEV_INPUTSINK, RIM_TYPEKEYBOARD, RegisterRawInputDevices,
        };
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, DispatchMessageW, HWND_MESSAGE, MSG, PM_REMOVE,
            PeekMessageW, RI_KEY_BREAK, RI_KEY_E0, WM_INPUT,
        };

        /// Polls between askings about every key.
        const FULL_EVERY: u32 = 32;

        /// A key the title is told of: left/right modifier keys only, as
        /// devices report them; no mouse buttons (below 0x08).
        pub(super) fn counted(vk: u8) -> bool {
            (0x08..=0xFE).contains(&vk) && !(0x10..=0x12).contains(&vk)
        }

        fn down(vk: u8) -> bool {
            // SAFETY: a plain query.
            unsafe { GetAsyncKeyState(i32::from(vk)) < 0 }
        }

        /// The key of a raw keyboard report: shift, control and alt by side.
        pub(super) fn sided(vkey: u16, make: u16, flags: u32) -> Option<u8> {
            let e0 = flags & RI_KEY_E0 != 0;
            let vk = match vkey {
                0x10 if make == 0x36 => 0xA1,
                0x10 => 0xA0,
                0x11 if e0 => 0xA3,
                0x11 => 0xA2,
                0x12 if e0 => 0xA5,
                0x12 => 0xA4,
                other => u8::try_from(other).ok()?,
            };
            counted(vk).then_some(vk)
        }

        /// A message-only window of the polling thread's, given the
        /// keyboard's raw input even while another window has focus.
        struct Raw {
            window: usize,
            thread: std::thread::ThreadId,
        }

        impl Drop for Raw {
            fn drop(&mut self) {
                if self.window != 0 && std::thread::current().id() == self.thread {
                    // SAFETY: our own message-only window, destroyed on its creating thread.
                    unsafe { DestroyWindow(self.window as HWND) };
                }
            }
        }

        impl Raw {
            fn new() -> Option<Raw> {
                let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
                // SAFETY: a system class; a message-only window with no
                // procedure of ours.
                let window: HWND = unsafe {
                    CreateWindowExW(
                        0,
                        class.as_ptr(),
                        std::ptr::null(),
                        0,
                        0,
                        0,
                        0,
                        0,
                        HWND_MESSAGE,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null(),
                    )
                };
                if window.is_null() {
                    return None;
                }
                let device = RAWINPUTDEVICE {
                    usUsagePage: 1,
                    usUsage: 6,
                    dwFlags: RIDEV_INPUTSINK,
                    hwndTarget: window,
                };
                // SAFETY: one device description.
                if unsafe {
                    RegisterRawInputDevices(&device, 1, size_of::<RAWINPUTDEVICE>() as u32)
                } == 0
                {
                    // SAFETY: the window we just created on this thread.
                    unsafe { DestroyWindow(window) };
                    return None;
                }
                Some(Raw {
                    window: window as usize,
                    thread: std::thread::current().id(),
                })
            }

            /// Takes the reports that came, into `held`.
            fn drain(&self, held: &mut [bool; 256]) {
                // SAFETY: zeroed is a valid MSG.
                let mut msg: MSG = unsafe { std::mem::zeroed() };
                // SAFETY: our window, on its thread.
                while unsafe {
                    PeekMessageW(&mut msg, self.window as HWND, WM_INPUT, WM_INPUT, PM_REMOVE)
                } != 0
                {
                    let mut input = RAWINPUT::default();
                    let mut size = size_of::<RAWINPUT>() as u32;
                    // SAFETY: the report the message names, into room for one.
                    let got = unsafe {
                        GetRawInputData(
                            msg.lParam as HRAWINPUT,
                            RID_INPUT,
                            (&raw mut input).cast(),
                            &mut size,
                            size_of::<RAWINPUTHEADER>() as u32,
                        )
                    };
                    if got != u32::MAX && input.header.dwType == RIM_TYPEKEYBOARD {
                        // SAFETY: a keyboard report.
                        let k = unsafe { input.data.keyboard };
                        let flags = u32::from(k.Flags);
                        if let Some(vk) = sided(k.VKey, k.MakeCode, flags) {
                            held[usize::from(vk)] = flags & RI_KEY_BREAK == 0;
                        }
                    }
                    // The system's cleanup of the report.
                    // SAFETY: the message just taken.
                    unsafe { DispatchMessageW(&msg) };
                }
            }
        }

        pub(in super::super) struct Keyboard {
            raw: Option<Raw>,
            tried: bool,
            held: [bool; 256],
            was_focused: bool,
            polls: u32,
            /// Full askings in a row that found a key raw input missed.
            missed: u32,
        }

        impl Default for Keyboard {
            fn default() -> Keyboard {
                Keyboard {
                    raw: None,
                    tried: false,
                    held: [false; 256],
                    was_focused: false,
                    polls: 0,
                    missed: 0,
                }
            }
        }

        fn raw_on() -> bool {
            std::env::var_os("VICTORY_RAW_KEYS").is_none_or(|v| v != "0")
        }

        /// Raw input reaches the window: a press and release of F24 sent.
        #[test]
        #[ignore = "sends a key press (F24) to the desktop"]
        fn raw_input_tells_of_a_key_sent() {
            use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
                INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput,
            };
            let raw = Raw::new().expect("a raw input window");
            let key = |flags| INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: 0x87,
                        wScan: 0,
                        dwFlags: flags,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            let mut held = [false; 256];
            // SAFETY: one input description.
            unsafe { SendInput(1, &key(0), size_of::<INPUT>() as i32) };
            std::thread::sleep(std::time::Duration::from_millis(50));
            raw.drain(&mut held);
            assert!(held[0x87], "the press was told");
            // SAFETY: as above.
            unsafe { SendInput(1, &key(KEYEVENTF_KEYUP), size_of::<INPUT>() as i32) };
            std::thread::sleep(std::time::Duration::from_millis(50));
            raw.drain(&mut held);
            assert!(!held[0x87], "the release was told");
        }

        impl Keyboard {
            /// Appends currently held keys directly into `out` without an
            /// intermediate `Vec<u8>`, preserving our event-driven Raw Input
            /// `HWND_MESSAGE` tracker and 32-poll full reconciliation sweep.
            pub(in super::super) fn held_into(
                &mut self,
                focused: bool,
                out: &mut Vec<super::super::KeyState>,
                mut map_vk: impl FnMut(u8) -> super::super::KeyState,
            ) {
                let mut seen = [false; 256];
                for existing in out.iter() {
                    seen[usize::from(existing.virtual_key)] = true;
                }
                let mut push_unique =
                    |vk: u8, seen: &mut [bool; 256], out: &mut Vec<super::super::KeyState>| {
                        let i = usize::from(vk);
                        if !seen[i] {
                            seen[i] = true;
                            out.push(map_vk(vk));
                        }
                    };
                // Made on the thread that polls: the first poll is the
                // starter's, the rest the polling thread's.
                let here = std::thread::current().id();
                if raw_on()
                    && (!self.tried || self.raw.as_ref().is_some_and(|r| r.thread != here))
                {
                    self.tried = true;
                    self.raw = Raw::new();
                    self.was_focused = false;
                    if self.raw.is_none() {
                        tracing::info!("keyboard: no raw input, every key asked at every poll");
                    }
                }
                let Some(raw) = &self.raw else {
                    if focused {
                        for vk in 0x08..=0xFE_u8 {
                            if counted(vk) && down(vk) {
                                push_unique(vk, &mut seen, out);
                            }
                        }
                    }
                    return;
                };
                raw.drain(&mut self.held);
                if !focused {
                    self.was_focused = false;
                    return;
                }
                self.polls = self.polls.wrapping_add(1);
                if !self.was_focused || self.polls.is_multiple_of(FULL_EVERY) {
                    let mut missed_any = false;
                    let mut next = [false; 256];
                    for vk in 0x08..=0xFE_u8 {
                        if counted(vk) && down(vk) {
                            let i = usize::from(vk);
                            if self.was_focused && !self.held[i] {
                                missed_any = true;
                            }
                            next[i] = true;
                            push_unique(vk, &mut seen, out);
                        }
                    }
                    if missed_any {
                        self.missed += 1;
                        if self.missed >= 3 {
                            tracing::warn!(
                                "keyboard: raw input missed keys; every key asked at every poll from now on"
                            );
                            self.raw = None;
                        }
                    } else {
                        self.missed = 0;
                    }
                    self.held = next;
                    self.was_focused = true;
                    return;
                }
                // Asked about: a release raw input missed does not stick.
                for vk in 0x08..=0xFE_u8 {
                    let i = usize::from(vk);
                    if self.held[i] {
                        if !down(vk) {
                            self.held[i] = false;
                        } else if counted(vk) {
                            push_unique(vk, &mut seen, out);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn raw_keys_name_shift_control_and_alt_by_side() {
        use windows_sys::Win32::UI::WindowsAndMessaging::RI_KEY_E0;
        assert_eq!(keyboard::sided(0x10, 0x2A, 0), Some(0xA0));
        assert_eq!(keyboard::sided(0x10, 0x36, 0), Some(0xA1));
        assert_eq!(keyboard::sided(0x11, 0x1D, 0), Some(0xA2));
        assert_eq!(keyboard::sided(0x11, 0x1D, RI_KEY_E0), Some(0xA3));
        assert_eq!(keyboard::sided(0x12, 0x38, 0), Some(0xA4));
        assert_eq!(keyboard::sided(0x12, 0x38, RI_KEY_E0), Some(0xA5));
        assert_eq!(keyboard::sided(0x41, 0x1E, 0), Some(0x41));
        // A report's fake key, and mouse buttons: not keys.
        assert_eq!(keyboard::sided(0xFF, 0, 0), None);
        assert_eq!(keyboard::sided(0x01, 0, 0), None);
    }

    #[test]
    fn live_key_lines() {
        let t = Instant::now();
        let k = live_line("Enter", t).unwrap();
        assert_eq!((k.vk, k.from, k.hold), (0x0D, t, Duration::from_millis(200)));
        let k = live_line("  w 3  ", t).unwrap();
        assert_eq!((k.vk, k.hold), (b'W', Duration::from_secs(3)));
        let k = live_line("Up 0.5 2", t).unwrap();
        assert_eq!(
            (k.vk, k.from, k.hold),
            (0x26, t + Duration::from_secs(2), Duration::from_millis(500))
        );
        assert_eq!(live_line("S 999", t).unwrap().hold, Duration::from_secs(60));
        assert_eq!(
            live_line("D x", t).unwrap().hold,
            Duration::from_millis(200)
        );
        assert!(live_line("Shift", t).is_none());
        assert!(live_line("", t).is_none());
    }

    /// The foreground window is one of ours (the title's or our fallback).
    fn focused() -> bool {
        let mut process = 0;
        // SAFETY: plain queries; a null window gives process 0.
        unsafe {
            GetWindowThreadProcessId(GetForegroundWindow(), &mut process);
            process == GetCurrentProcessId()
        }
    }

    #[test]
    fn host_pads_convert_to_console_pads() {
        let pad = XINPUT_GAMEPAD {
            wButtons: XINPUT_GAMEPAD_A | XINPUT_GAMEPAD_START | XINPUT_GAMEPAD_DPAD_LEFT,
            bLeftTrigger: 255,
            sThumbLX: -32768,
            sThumbLY: 32767,
            ..Default::default()
        };
        let state = convert(&pad);
        assert_eq!(state.buttons, A | MENU | LEFT);
        assert_eq!(
            (
                state.left_trigger,
                state.left_x,
                state.left_y,
                state.right_x
            ),
            (1.0, -1.0, 1.0, 0.0)
        );
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::HleResolver;
    use crate::HostPolicy;
    use victory_loader::Provenance;
    use victory_pe::ImportSymbol;

    #[test]
    fn move_rows_are_where_the_driving_overrides_think_they_are() {
        assert_eq!(FUNCTIONS[MOVE_UP].0, "move_up");
        assert_eq!(FUNCTIONS[MOVE_DOWN].0, "move_down");
        assert_eq!(FUNCTIONS[MOVE_LEFT].0, "move_left");
        assert_eq!(FUNCTIONS[MOVE_RIGHT].0, "move_right");
        assert_eq!(FUNCTIONS[MOVE_UP].1, Does::Left(0, 1));
        assert_eq!(FUNCTIONS[MOVE_DOWN].1, Does::Left(0, -1));
    }

    #[test]
    fn wheel_steps_the_dpad_and_inverts() {
        assert_eq!(wheel_button(120, false), LEFT);
        assert_eq!(wheel_button(-120, false), RIGHT);
        assert_eq!(wheel_button(120, true), RIGHT);
        assert_eq!(wheel_button(-120, true), LEFT);
    }

    #[test]
    fn walk_shortens_the_stick_keeping_its_direction() {
        assert_eq!(walk_stick(0.0, 0.0, 0.4), (0.0, 0.0));
        let (x, y) = walk_stick(1.0, 0.0, 0.4);
        assert!((x - 0.4).abs() < 1e-6 && y.abs() < 1e-6);
        // A diagonal keeps its direction, shortened to the scale's length.
        let (x, y) = walk_stick(0.6, 0.8, 0.5);
        assert!((x.hypot(y) - 0.5).abs() < 1e-6);
        assert!((x / y - 0.6 / 0.8).abs() < 1e-5);
    }

    #[test]
    fn drag_places_a_stick_inside_the_unit_circle_and_lifts_past_the_dead_zone() {
        // Half the range right: a partial stick, lifted past the dead zone.
        let pos = drag_step((0.0, 0.0), 200.0, 0.0, 400.0, false);
        assert!((pos.0 - 0.5).abs() < 1e-6 && pos.1.abs() < 1e-6);
        let out = drag_output(pos);
        assert!(out.0 > DRAG_DEAD_ZONE && out.0 < 1.0);
        // Mouse up is stick up; invert_y flips it.
        assert!(drag_step((0.0, 0.0), 0.0, -100.0, 400.0, false).1 > 0.0);
        assert!(drag_step((0.0, 0.0), 0.0, -100.0, 400.0, true).1 < 0.0);
        // Past the range it stays on the rim (unit circle).
        let rim = drag_step((0.0, 0.0), 4000.0, 4000.0, 400.0, false);
        assert!((rim.0.hypot(rim.1) - 1.0).abs() < 1e-6);
        // A tiny drag stays centered.
        assert_eq!(drag_output((0.005, 0.0)), (0.0, 0.0));
    }

    #[test]
    fn advance_drag_recenters_on_release_and_follows_while_held() {
        let mut slot = None;
        assert_eq!(advance_drag(&mut slot, false, 100.0, 0.0, 400.0, false), None);
        let first = advance_drag(&mut slot, true, 200.0, 0.0, 400.0, false);
        assert!(first.is_some());
        // It accumulates from where it was, not from the center each poll.
        let second = advance_drag(&mut slot, true, 200.0, 0.0, 400.0, false).unwrap();
        assert!(second.0 > first.unwrap().0);
        // Released: gone.
        assert_eq!(advance_drag(&mut slot, false, 0.0, 0.0, 400.0, false), None);
    }

    #[test]
    fn controls_parse_the_convenience_lines() {
        let c = Controls::parse(
            "wheel 0\nwheel_invert 1\nwalk 10 A0\nwalk_scale 0.3\n\
             left_stick_drag 05\nright_stick_drag 06\nstick_drag_range 800\n",
        );
        assert!(!c.wheel);
        assert!(c.wheel_invert);
        assert_eq!(c.walk, [0x10, 0xA0]);
        assert!((c.walk_scale - 0.3).abs() < 1e-6);
        assert_eq!(c.left_drag, [0x05, 0]);
        assert_eq!(c.right_drag, [0x06, 0]);
        assert!((c.drag_range - 800.0).abs() < 1e-6);
        // Clamps and defaults.
        let d = Controls::parse("walk_scale 9\nstick_drag_range 10\n");
        assert!((d.walk_scale - 1.0).abs() < 1e-6);
        assert!((d.drag_range - 50.0).abs() < 1e-6);
        let e = Controls::default();
        assert!(e.wheel && !e.wheel_invert);
        assert_eq!(e.walk, [0, 0]);
        assert!((e.walk_scale - 0.4).abs() < 1e-6 && (e.drag_range - 400.0).abs() < 1e-6);
    }

    #[test]
    #[cfg(windows)]
    fn walk_and_drag_apply_in_the_fallback_pad() {
        let c = Controls {
            walk: [0x10, 0],      // Shift
            left_drag: [0x05, 0], // Mouse4
            ..Default::default()
        };
        // Walking: W held (left stick up) + Shift -> shortened.
        let keys = [key(b'W'), key(0xA0)];
        let p = fallback_with(&keys, &Mouse::default(), &c);
        assert!((p.left_y - 0.4).abs() < 1e-6, "walk shortened the stick: {}", p.left_y);
        // Drag held (Mouse4 in mouse.buttons): the mouse places the left stick.
        let mouse = Mouse { buttons: vec![0x05], dx: 200, dy: 0, ..Default::default() };
        let p = fallback_with(&[], &mouse, &c);
        assert!(p.left_x > DRAG_DEAD_ZONE, "drag placed the stick: {}", p.left_x);
        // Release: the drag recenters. (The held flag is global state other
        // tests reset, so only the pad is checked here.)
        let p = fallback_with(&[], &Mouse::default(), &c);
        assert_eq!((p.left_x, p.left_y), (0.0, 0.0));
    }

    #[test]
    fn flight_keys_fly_and_unclaimed_move_keys_still_steer() {
        let c = Controls::parse(
            "flight_pitch_up 49\nflight_pitch_down 4B\nflight_roll_left 41\nflight_roll_right 44\n\
             flight_throttle_up 57\nflight_throttle_down 53\nflight_yaw_left 51\nflight_yaw_right 45\n\
             flight_fire 20\nflight_gear 47\nmove_up 54\n",
        );
        let run = |held: &[u8]| {
            let mut pad = PadState::default();
            apply_flight_overrides(&mut pad, &c, &|vk: u8| held.contains(&vk));
            pad
        };
        // Roll right; pitch up pulls the stick back; throttle up / down.
        assert!((run(&[0x44]).left_x - 1.0).abs() < 1e-6);
        assert!((run(&[0x49]).left_y + 1.0).abs() < 1e-6);
        assert!((run(&[0x4B]).left_y - 1.0).abs() < 1e-6);
        assert_eq!(run(&[0x57]).right_trigger, 1.0);
        assert_eq!(run(&[0x53]).left_trigger, 1.0);
        // Yaw is X / B, fire is RB, the landing gear is the left stick click.
        assert_eq!(run(&[0x51]).buttons & X, X);
        assert_eq!(run(&[0x45]).buttons & B, B);
        assert_eq!(run(&[0x20]).buttons & RIGHT_SHOULDER, RIGHT_SHOULDER);
        assert_eq!(run(&[0x47]).buttons & LEFT_STICK, LEFT_STICK);
        // A move key no flight key claims still moves the left stick; a claimed
        // one does not (W is the throttle here, T is the move-up key).
        assert!((run(&[0x54]).left_y - 1.0).abs() < 1e-6);
        assert_eq!(run(&[0x57]).left_y, 0.0);
        // Opposite keys cancel.
        assert!(run(&[0x41, 0x44]).left_x.abs() < 1e-6);
    }

    #[derive(Default)]
    struct FakeHost {
        pads: [Option<PadState>; PADS],
        keys: Vec<KeyState>,
        rumble: Vec<(usize, u16, u16)>,
    }

    struct Fake(Arc<Mutex<FakeHost>>);

    impl Source for Fake {
        fn pad(&mut self, slot: usize) -> Option<PadState> {
            self.0.lock().unwrap().pads[slot]
        }
        fn keys(&mut self) -> Vec<KeyState> {
            self.0.lock().unwrap().keys.clone()
        }
        fn rumble(&mut self, slot: usize, low: u16, high: u16) {
            self.0.lock().unwrap().rumble.push((slot, low, high));
        }
    }

    fn fake() -> (&'static Hub, Arc<Mutex<FakeHost>>) {
        fake_with(false)
    }

    fn fake_with(one_pad: bool) -> (&'static Hub, Arc<Mutex<FakeHost>>) {
        let host = Arc::new(Mutex::new(FakeHost::default()));
        let hub = Hub::new(Box::new(Fake(Arc::clone(&host))), one_pad);
        hub.poll();
        (hub, host)
    }

    fn key(virtual_key: u8) -> KeyState {
        KeyState {
            scan_code: u32::from(virtual_key) + 0x100,
            virtual_key,
            ..Default::default()
        }
    }

    fn slot<F: Copy, T>(object: *const T, offset: usize) -> F {
        // SAFETY: our objects start with their table, which has the slot.
        let f = unsafe { *(*(object as *const *const *const ())).add(offset / 8) };
        // SAFETY: the caller names the slot's signature.
        unsafe { std::mem::transmute_copy(&f) }
    }

    /// Device callbacks seen: device index, current and previous status.
    type Log = Mutex<Vec<(usize, u32, u32)>>;

    extern "system" fn record(
        _token: u64,
        context: *mut c_void,
        device: *const Device,
        _timestamp: u64,
        current: u32,
        previous: u32,
    ) {
        // SAFETY: the test passes its log and one of the hub's devices.
        let (log, index) = unsafe { (&*(context as *const Log), (*device).index) };
        log.lock().unwrap().push((index, current, previous));
    }

    fn register(hub: &Hub, kind: u32, enumeration: u32, log: &Log) -> u64 {
        type Register = extern "system" fn(
            This,
            *const Device,
            u32,
            u32,
            u32,
            *mut c_void,
            Option<DeviceCallback>,
            *mut u64,
        ) -> HRESULT;
        let mut token = 0;
        let context = log as *const Log as *mut c_void;
        let register = slot::<Register, _>(&hub.object, 0x48);
        let hr = register(
            &hub.object,
            std::ptr::null(),
            kind,
            1,
            enumeration,
            context,
            Some(record),
            &mut token,
        );
        assert_eq!(hr, S_OK);
        assert_ne!(token, 0);
        token
    }

    fn result(hr: HRESULT, out: *const c_void) -> Result<*const Reading, HRESULT> {
        if hr == S_OK {
            Ok(out.cast())
        } else {
            assert!(out.is_null());
            Err(hr)
        }
    }

    fn current(hub: &Hub, kind: u32, device: usize) -> Result<*const Reading, HRESULT> {
        type Current = extern "system" fn(This, u32, *const Device, Out) -> HRESULT;
        let mut out = std::ptr::null();
        let hr = slot::<Current, _>(&hub.object, 0x20)(
            &hub.object,
            kind,
            &hub.devices[device],
            &mut out,
        );
        result(hr, out)
    }

    fn walk(hub: &Hub, offset: usize, from: *const Reading) -> Result<*const Reading, HRESULT> {
        type Walk = extern "system" fn(This, *const Reading, u32, *const Device, Out) -> HRESULT;
        let mut out = std::ptr::null();
        let device = reading(from).device;
        let hr =
            slot::<Walk, _>(&hub.object, offset)(&hub.object, from, GAMEPAD_KIND, device, &mut out);
        result(hr, out)
    }

    fn pad(reading: *const Reading) -> PadState {
        let mut state = PadState::default();
        let get =
            slot::<extern "system" fn(*const Reading, *mut PadState) -> bool, _>(reading, 0xb0);
        assert!(get(reading, &mut state));
        state
    }

    fn stamp(reading: *const Reading) -> (u64, u64) {
        let time = slot::<extern "system" fn(*const Reading) -> u64, _>(reading, 0x28);
        let sequence = slot::<extern "system" fn(*const Reading, u32) -> u64, _>(reading, 0x20);
        (time(reading), sequence(reading, GAMEPAD_KIND))
    }

    fn release(reading: *const Reading) {
        slot::<extern "system" fn(*const Reading) -> u32, _>(reading, 0x10)(reading);
    }

    #[test]
    fn ordinal_one_resolves_to_create() {
        let r = HleResolver::new(HostPolicy::none());
        assert_eq!(
            r.classify("GameInput.dll", &ImportSymbol::Ordinal(1)),
            Some(Provenance::Hle)
        );
        assert_eq!(r.classify("GameInput.dll", &ImportSymbol::Ordinal(2)), None);
    }

    #[test]
    fn pads_connect_report_and_disconnect() {
        let (hub, host) = fake();
        let log = Log::default();
        register(hub, GAMEPAD_KIND, 2, &log);
        // Blocking enumeration ran before registration returned: with no
        // host pad the keyboard's stand-in is the only one.
        assert_eq!(*log.lock().unwrap(), [(FALLBACK, STATUS_CONNECTED, 0)]);

        host.lock().unwrap().pads[1] = Some(PadState {
            buttons: A,
            left_x: 0.5,
            ..Default::default()
        });
        hub.poll();
        assert_eq!(
            log.lock().unwrap()[1..],
            [(1, STATUS_CONNECTED, 0), (FALLBACK, 0, STATUS_CONNECTED)]
        );

        let first = current(hub, GAMEPAD_KIND, 1).unwrap();
        assert_eq!(pad(first).buttons, A);
        assert_eq!(pad(first).left_x, 0.5);
        // No change, no new reading.
        hub.poll();
        let again = current(hub, GAMEPAD_KIND, 1).unwrap();
        assert_eq!(again, first);
        release(again);

        std::thread::sleep(Duration::from_millis(2));
        host.lock().unwrap().pads[1].as_mut().unwrap().buttons = B;
        hub.poll();
        let second = current(hub, GAMEPAD_KIND, 1).unwrap();
        assert_eq!(pad(second).buttons, B);
        let (t1, s1) = stamp(first);
        let (t2, s2) = stamp(second);
        assert!(t2 > t1 && s2 == s1 + 1);
        assert!(t2 <= now());

        // The title's edge check: previous of current, and back again.
        assert_eq!(walk(hub, 0x30, second), Ok(first));
        assert_eq!(walk(hub, 0x28, first), Ok(second));
        assert_eq!(walk(hub, 0x28, second), Err(READING_NOT_FOUND));
        assert_eq!(walk(hub, 0x30, first), Err(READING_NOT_FOUND));
        for r in [first, first, second, second] {
            release(r);
        }

        host.lock().unwrap().pads[1] = None;
        hub.poll();
        assert_eq!(
            log.lock().unwrap()[3..],
            [(1, 0, STATUS_CONNECTED), (FALLBACK, STATUS_CONNECTED, 0)]
        );
        assert_eq!(current(hub, GAMEPAD_KIND, 1), Err(DEVICE_DISCONNECTED));
        // The stand-in is back, at rest.
        let rest = current(hub, GAMEPAD_KIND, FALLBACK).unwrap();
        assert_eq!(pad(rest), PadState::default());
        release(rest);
    }

    #[test]
    fn the_controls_file_rebinds_keys_and_sets_the_mouse() {
        let c = Controls::parse(
            "a 20\nrt 43 2\nmouse 0\nsensitivity 2.5\ninvert_y 1\nmove_up 57 26\nnonsense 1\n",
        );
        let i = |name: &str| FUNCTIONS.iter().position(|(n, ..)| *n == name).unwrap();
        assert_eq!(c.keys[i("a")], [0x20, 0]);
        assert_eq!(c.keys[i("rt")], [0x43, 0x02]);
        assert_eq!(c.keys[i("move_up")], [b'W', 0x26]);
        assert_eq!(
            c.keys[i("b")],
            [0x08, 0],
            "what is not in the file keeps its default"
        );
        assert!(!c.mouse && c.invert_y && c.sensitivity == 2.5);
        // Space presses A now, Enter no longer; the right mouse button pulls
        // the right trigger; Shift is either Shift key.
        let mouse = Mouse {
            buttons: vec![0x02],
            ..Default::default()
        };
        let p = fallback_with(&[key(0x20), key(0x26)], &mouse, &c);
        // (Up stays the d-pad's too.)
        assert_eq!((p.buttons, p.right_trigger, p.left_y), (A | UP, 1.0, 1.0));
        assert_eq!(fallback_with(&[key(0x0D)], &Mouse::default(), &c).buttons, 0);
        let shift = Controls::parse("ls 10");
        assert_eq!(
            fallback_with(&[key(0xA1)], &Mouse::default(), &shift).buttons,
            LEFT_STICK
        );
    }

    #[test]
    fn the_mouse_moves_the_right_stick_past_the_dead_zone() {
        let c = Controls::default();
        assert_eq!(mouse_stick(0.0, 0.0, &c), (0.0, 0.0));
        // Slow movement still gets past the title's dead zone.
        let (x, y) = mouse_stick(60.0, 0.0, &c);
        assert!(x > c.deadzone && x < 0.3 && y == 0.0, "{x}");
        // Fast movement pushes it all the way; down on the mouse is down on the stick.
        let (x, y) = mouse_stick(0.0, 5000.0, &c);
        assert!(x == 0.0 && (y + 1.0).abs() < 1e-6, "{y}");
        let inverted = Controls {
            invert_y: true,
            ..Controls::default()
        };
        assert!(mouse_stick(0.0, 5000.0, &inverted).1 > 0.99);
        // A curve above 1: slow movement deflects less, full movement still all the way;
        // a later cap point: the same speed deflects less.
        let curved = Controls {
            curve: 2.0,
            ..Controls::default()
        };
        assert!(mouse_stick(300.0, 0.0, &curved).0 < mouse_stick(300.0, 0.0, &c).0);
        assert!((mouse_stick(5000.0, 0.0, &curved).0 - 1.0).abs() < 1e-6);
        let later = Controls {
            full_at: 4800.0,
            ..Controls::default()
        };
        assert!(mouse_stick(1200.0, 0.0, &later).0 < 0.99);
        let parsed = Controls::parse("curve 1.5\nfull_at 3000\n");
        assert!(parsed.curve == 1.5 && parsed.full_at == 3000.0);
        // A moving mouse beats keys held for the right stick, a still one does not.
        let held = [key(b'L')];
        assert_eq!(fallback_with(&held, &Mouse::default(), &c).right_x, 1.0);
        let moving = Mouse {
            x: 0.0,
            y: -1.0,
            ..Default::default()
        };
        let still = fallback_with(&held, &moving, &c);
        assert_eq!(
            (still.right_x, still.right_y),
            (1.0, 0.0),
            "equal pushes keep the keys'"
        );
        let fast = Mouse {
            x: -0.6,
            y: -0.9,
            ..Default::default()
        };
        let p = fallback_with(&held, &fast, &c);
        assert_eq!((p.right_x, p.right_y), (-0.6, -0.9));
    }

    #[test]
    fn padtape_records_and_replays_exact_pad_readings_and_wait_barrier() {
        let dir = tempfile::tempdir().unwrap();
        let tape = dir.path().join("pads.tape");
        let go = dir.path().join("pads.tape.go");
        let sample = PadState {
            buttons: A | LEFT_SHOULDER,
            left_trigger: 0.25,
            right_trigger: 0.75,
            left_x: -0.5,
            left_y: 0.875,
            right_x: 0.125,
            right_y: -0.625,
        };
        {
            let file = std::fs::File::create(&tape).unwrap();
            let mut rec = padtape::Record::new(file);
            let mut pads = [None; PADS];
            pads[0] = Some(sample);
            rec.write_changes(0x10, &pads);
            // Unchanged poll writes nothing duplicate.
            rec.write_changes(0x20, &pads);
            pads[0] = None;
            rec.write_changes(0x40, &pads);
        }
        let recorded = std::fs::read_to_string(&tape).unwrap();
        let script = format!("wait\n{recorded}");
        let mut replay = padtape::Replay::from_text(&script, go.clone());
        // Before `.go` exists, `wait` holds everything at neutral.
        assert_eq!(replay.step(0), [None; PADS]);
        assert_eq!(replay.step(500), [None; PADS]);
        std::fs::write(&go, b"").unwrap();
        // Next check after 250 ms passes `wait` and sets `from = 800`.
        assert_eq!(replay.step(800), [None; PADS]);
        // At 800 + 0x10, slot 0 has the exact recorded reading.
        let at_press = replay.step(800 + 0x10);
        assert_eq!(at_press[0], Some(sample));
        // At 800 + 0x40, slot 0 disconnects again.
        let at_release = replay.step(800 + 0x40);
        assert_eq!(at_release[0], None);
    }

    #[test]
    fn keys_feed_the_keyboard_and_the_stand_in_pad() {
        let (hub, host) = fake();
        let log = Log::default();
        register(hub, KEYBOARD_KIND, 2, &log);
        assert_eq!(*log.lock().unwrap(), [(KEYBOARD, STATUS_CONNECTED, 0)]);

        let keys = vec![key(b'W'), key(0x0D), key(b'L'), key(b'C')];
        host.lock().unwrap().keys = keys.clone();
        hub.poll();
        let r = current(hub, KEYBOARD_KIND, KEYBOARD).unwrap();
        let count = slot::<extern "system" fn(*const Reading) -> u32, _>(r, 0x70);
        let state =
            slot::<extern "system" fn(*const Reading, u32, *mut KeyState) -> u32, _>(r, 0x78);
        assert_eq!(count(r), 4);
        let mut got = [KeyState::default(); 8];
        assert_eq!(state(r, 8, got.as_mut_ptr()), 4);
        assert_eq!(got[..4], keys[..]);
        release(r);

        let r = current(hub, GAMEPAD_KIND, FALLBACK).unwrap();
        assert_eq!(
            pad(r),
            PadState {
                buttons: A,
                left_y: 1.0,
                right_x: 1.0,
                right_trigger: 1.0,
                ..Default::default()
            }
        );
        release(r);
        // A keyboard reading is no gamepad reading.
        assert_eq!(current(hub, GAMEPAD_KIND, KEYBOARD), Err(READING_NOT_FOUND));
    }

    #[test]
    fn a_host_pad_feeds_the_one_pad_which_never_goes() {
        let (hub, host) = fake_with(true);
        let log = Log::default();
        register(hub, GAMEPAD_KIND, 2, &log);
        assert_eq!(*log.lock().unwrap(), [(FALLBACK, STATUS_CONNECTED, 0)]);
        let pad = |hub: &Hub| match &hub.state().slots[FALLBACK].history.back().unwrap().value {
            Value::Pad(p) => *p,
            Value::Keys(_) => unreachable!(),
        };
        host.lock().unwrap().keys = vec![key(b'D')];
        hub.poll();
        assert_eq!(pad(hub).left_x, 1.0);
        // A pad is switched on, in any slot: its input arrives, beside the
        // keyboard's, and no device comes or goes.
        host.lock().unwrap().pads[2] = Some(PadState { buttons: A, left_y: -0.5, ..Default::default() });
        hub.poll();
        let p = pad(hub);
        assert_eq!((p.buttons, p.left_x, p.left_y), (A, 1.0, -0.5));
        let device: *const Device = &hub.devices[FALLBACK];
        set_rumble(device, &[1.0, 0.0, 0.0, 0.0]);
        assert_eq!(host.lock().unwrap().rumble, [(2, u16::MAX, 0)]);
        // And off again.
        host.lock().unwrap().pads[2] = None;
        host.lock().unwrap().keys.clear();
        hub.poll();
        assert_eq!(pad(hub), PadState::default());
        assert_eq!(log.lock().unwrap().len(), 1);
        assert!(!hub.state().slots[2].connected);
    }

    #[test]
    fn async_enumeration_waits_for_the_poll_and_unregistering_stops_callbacks() {
        let (hub, host) = fake();
        let log = Log::default();
        let token = register(hub, GAMEPAD_KIND, ASYNC_ENUMERATION, &log);
        assert!(log.lock().unwrap().is_empty());
        hub.poll();
        assert_eq!(*log.lock().unwrap(), [(FALLBACK, STATUS_CONNECTED, 0)]);

        let unregister = slot::<extern "system" fn(This, u64, u64) -> bool, _>(&hub.object, 0x68);
        assert!(unregister(&hub.object, token, 5000));
        host.lock().unwrap().pads[0] = Some(PadState::default());
        hub.poll();
        assert_eq!(log.lock().unwrap().len(), 1);
    }

    #[test]
    fn unregistering_waits_for_a_running_callback() {
        use std::sync::atomic::AtomicBool;
        static INSIDE: AtomicBool = AtomicBool::new(false);
        static LEAVE: AtomicBool = AtomicBool::new(false);
        static FROM_INSIDE: AtomicU32 = AtomicU32::new(0);
        extern "system" fn slow(
            token: u64,
            context: *mut c_void,
            _: *const Device,
            _: u64,
            _: u32,
            _: u32,
        ) {
            // From inside its own callback, unregistering fails at once.
            let unregister = slot::<extern "system" fn(This, u64, u64) -> bool, _>(context, 0x68);
            if !unregister(context.cast(), token, 0) {
                FROM_INSIDE.fetch_add(1, Ordering::SeqCst);
            }
            INSIDE.store(true, Ordering::SeqCst);
            while !LEAVE.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        let (hub, host) = fake();
        type Register = extern "system" fn(
            This,
            *const Device,
            u32,
            u32,
            u32,
            *mut c_void,
            Option<DeviceCallback>,
            *mut u64,
        ) -> HRESULT;
        let register = slot::<Register, _>(&hub.object, 0x48);
        let mut token = 0;
        let context = (&raw const hub.object).cast_mut().cast();
        assert_eq!(
            register(&hub.object, std::ptr::null(), GAMEPAD_KIND, 1, 0, context, Some(slow), &mut token),
            S_OK
        );
        host.lock().unwrap().pads[1] = Some(PadState::default());
        let poller = std::thread::spawn(|| hub.poll());
        while !INSIDE.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
        let unregister = slot::<extern "system" fn(This, u64, u64) -> bool, _>(&hub.object, 0x68);
        assert!(!unregister(&hub.object, token, 5000), "times out while it runs");
        let leave = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(50));
            LEAVE.store(true, Ordering::SeqCst);
        });
        let start = Instant::now();
        assert!(unregister(&hub.object, token, u64::MAX), "waits for it");
        assert!(start.elapsed() >= Duration::from_millis(40));
        assert_eq!(FROM_INSIDE.load(Ordering::SeqCst), 1);
        poller.join().unwrap();
        leave.join().unwrap();
    }

    #[test]
    fn devices_are_found_by_id_and_rumble_reaches_the_host() {
        let (hub, host) = fake();
        host.lock().unwrap().pads[2] = Some(PadState::default());
        hub.poll();
        let device = &hub.devices[2] as *const Device;
        let info = slot::<extern "system" fn(*const Device) -> *const u8, _>(device, 0x18);
        // SAFETY: the info has the id at +0x20.
        let id = unsafe { *(info(device).add(0x20) as *const [u8; 32]) };
        assert_ne!(id, [0; 32]);

        type Find = extern "system" fn(This, *const [u8; 32], Out) -> HRESULT;
        let find = slot::<Find, _>(&hub.object, 0x80);
        let mut out = std::ptr::null();
        assert_eq!(find(&hub.object, &id, &mut out), S_OK);
        assert_eq!(out, device.cast());
        assert_eq!(find(&hub.object, &[1; 32], &mut out), DEVICE_NOT_FOUND);
        assert!(out.is_null());

        type Rumble = extern "system" fn(*const Device, *const [f32; 4]);
        let rumble = slot::<Rumble, _>(device, 0x50);
        rumble(device, &[0.5, 1.0, 1.0, 1.0]);
        rumble(&hub.devices[FALLBACK], &[1.0; 4]);
        rumble(device, std::ptr::null());
        assert_eq!(host.lock().unwrap().rumble, [(2, 32767, 65535), (2, 0, 0)]);
    }

    #[test]
    fn dualsense_hooks_are_opt_in_and_shutdown_is_idempotent() {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                playstation::reset_releasing_for_test();
                #[cfg(windows)]
                haptics::reset_for_test();
            }
        }
        let _reset = Reset;

        // With no VICTORY_DS_* env vars set, all hooks stay off and touch no memory.
        assert!(!dualsense_triggers_hooks_enabled());
        assert!(!ps5_rumble_active());
        assert!(!vehicle_notch_active());
        assert!(!playstation_touchpad_map_enabled());
        assert!(!dualsense_haptics_live());
        let dummy = [0u8; 64];
        // SAFETY: `dummy` is valid for 64 bytes; hooks are disabled by default and bounds-checked.
        unsafe {
            assert!(!install_trigger_hooks(
                "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93",
                dummy.as_ptr() as usize,
                dummy.len(),
            ));
            assert!(!install_haptics_hooks(
                "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93",
                dummy.as_ptr() as usize,
                dummy.len(),
            ));
            assert!(!install_trigger_hooks(
                "0000000000000000",
                dummy.as_ptr() as usize,
                dummy.len(),
            ));
            assert!(!install_haptics_hooks(
                "0000000000000000",
                dummy.as_ptr() as usize,
                dummy.len(),
            ));
        }

        // Repeated shutdown before any Sony pad was opened is a fast no-op and never spawns haptics.
        shutdown();
        shutdown();
        assert!(!stop_playstation_rumble());
        #[cfg(windows)]
        assert!(!haptics::player_started_for_test());
    }

    #[test]
    fn extended_scan_code_flags_arrows_and_nav_keys() {
        for &(vk, raw) in &[
            (0x21u8, 0x49u32),
            (0x22, 0x51),
            (0x23, 0x4F),
            (0x24, 0x47),
            (0x25, 0x4B),
            (0x26, 0x48),
            (0x27, 0x4D),
            (0x28, 0x50),
            (0x2D, 0x52),
            (0x2E, 0x53),
            (0x5B, 0x5B),
            (0x5C, 0x5C),
            (0x5D, 0x5D),
            (0x6F, 0x35),
            (0xA3, 0x1D),
            (0xA5, 0x38),
        ] {
            assert_eq!(extended_scan_code(vk, raw), raw | 0xE000, "vk {vk:#x}");
        }
        for &(vk, raw) in &[
            (b'W', 0x11u32),
            (0x20, 0x39),
            (0x60, 0x52),
            (0xA0, 0x2A),
            (0xA2, 0x1D),
            (0xA4, 0x38),
        ] {
            assert_eq!(extended_scan_code(vk, raw), raw, "vk {vk:#x}");
        }
    }

    #[test]
    fn pad_state_pressed_and_raw_mouse_threshold_guard_last_input() {
        // Stick drift <= 0.25 does not count as pressed; > 0.25 or any button does.
        assert!(!PadState::default().pressed());
        assert!(
            !PadState {
                left_x: 0.25,
                right_y: -0.20,
                ..Default::default()
            }
            .pressed()
        );
        assert!(
            PadState {
                left_x: 0.26,
                ..Default::default()
            }
            .pressed()
        );
        assert!(
            PadState {
                buttons: A,
                ..Default::default()
            }
            .pressed()
        );
        // Raw mouse desk bump (< 4 counts) leaves LastInput unchanged; >= 4 switches.
        note_input(LastInput::PlayStationPad);
        note_mouse_raw(2, -1);
        assert_eq!(last_input(), Some(LastInput::PlayStationPad));
        note_mouse_raw(3, -1);
        assert_eq!(last_input(), Some(LastInput::KeyboardMouse));
    }

    #[test]
    fn controls_parse_supports_human_readable_names_and_ini_syntax() {
        let c = Controls::parse(
            "# comment\n\
             A = Shift, Enter\n\
             B = R, Backspace\n\
             X = Space, X\n\
             RT = Mouse1\n\
             LT = Mouse2\n\
             LS = Ctrl\n\
             Focus = CapsLock, Mouse4\n\
             Handbrake = Space\n\
             AircraftYawLeft = Q\n\
             AircraftYawRight = E\n\
             RightStickMouse = LAlt\n\
             DpadDown = Down\n\
             NativeActions = 1\n\
             InvertY = 1\n",
        );
        let idx = |name: &str| FUNCTIONS.iter().position(|(n, ..)| *n == name).unwrap();
        assert_eq!(c.keys[idx("a")], [0x10, 0x0D]);
        assert_eq!(c.keys[idx("b")], [b'R', 0x08]);
        assert_eq!(c.keys[idx("x")], [0x20, b'X']);
        assert_eq!(c.keys[idx("rt")], [0x01, 0]);
        assert_eq!(c.keys[idx("lt")], [0x02, 0]);
        assert_eq!(c.keys[idx("ls")], [0x11, 0]);
        assert_eq!(c.keys[idx("down")], [0x28, 0]);
        assert_eq!(c.focus, [0x14, 0x05]);
        assert_eq!(c.handbrake, 0x20);
        assert_eq!(c.aircraft_yaw_left, b'Q');
        assert_eq!(c.aircraft_yaw_right, b'E');
        assert_eq!(c.right_stick_mouse, 0xA4);
        assert_eq!(c.native_actions_enabled, Some(true));
        assert!(c.invert_y);
    }

    #[test]
    fn diagonal_wasd_normalizes_to_unit_circle_and_focus_presses_both_sticks() {
        let c = Controls::default();
        let pad = eval_fallback(
            &[key(b'W'), key(b'D'), key(0x14)],
            &Mouse::default(),
            &c,
            FallbackContext::default(),
        );
        let len = pad.left_x.hypot(pad.left_y);
        assert!((len - 1.0).abs() < 1e-5, "diagonal len={len}");
        assert!((pad.left_x - pad.left_y).abs() < 1e-5);
        assert_eq!(pad.buttons, LEFT_STICK | RIGHT_STICK);
    }

    #[test]
    fn driving_ergonomics_horn_handbrake_boats_cinematic_quick_nav_and_aircraft() {
        let c = Controls::parse(
            "A = Shift, Enter\n\
             B = R, Backspace\n\
             X = Space, X\n\
             LB = Tab\n\
             RB = Q, Mouse5\n\
             LS = Ctrl\n\
             RT = Mouse1\n\
             LT = Mouse2\n\
             DpadDown = Down\n\
             Handbrake = Space\n\
             AircraftYawLeft = Q\n\
             AircraftYawRight = E\n\
             SwitchShoulder = X\n",
        );
        let driver = FallbackContext {
            seat: EvalSeat::Driver,
            keyboard_driving: true,
            ..Default::default()
        };
        // Ctrl in a car leans back AND still presses LS (horn), while Shift leans without A.
        let horn = eval_fallback(&[key(0xA2)], &Mouse::default(), &c, driver);
        assert_eq!(horn.buttons, LEFT_STICK);
        assert_eq!(horn.left_y, -1.0);
        let shift = eval_fallback(&[key(0xA0)], &Mouse::default(), &c, driver);
        assert_eq!(shift.buttons, 0);
        assert_eq!(shift.left_y, 1.0);
        // Space is A handbrake in cars (not X), but stays X on boats and in Cinematic Camera.
        let car_space = eval_fallback(&[key(0x20)], &Mouse::default(), &c, driver);
        assert_eq!(car_space.buttons, A);
        let boat_space = eval_fallback(
            &[key(0x20)],
            &Mouse::default(),
            &c,
            FallbackContext {
                seat: EvalSeat::BoatDriver,
                keyboard_driving: true,
                ..Default::default()
            },
        );
        assert_eq!(boat_space.buttons, X);
        let cin_space = eval_fallback(
            &[key(0x20)],
            &Mouse::default(),
            &c,
            FallbackContext {
                cinematic: true,
                true_cinematic: true,
                ..driver
            },
        );
        assert_eq!(cin_space.buttons, X);
        // Hold D-Pad Down (Quick-Nav) yields Space back to X while keeping W gas.
        let qnav = eval_fallback(&[key(b'W'), key(0x28), key(0x20)], &Mouse::default(), &c, driver);
        assert_eq!(qnav.right_trigger, 1.0);
        assert_eq!(qnav.buttons, DOWN | X);
        // Normal driving: RMB does not brake or press LB; LMB fires RB unless radial wheel open.
        let rmb = eval_fallback(
            &[],
            &Mouse {
                buttons: vec![0x02],
                ..Default::default()
            },
            &c,
            driver,
        );
        assert_eq!(rmb.buttons, 0);
        assert_eq!(rmb.left_trigger, 0.0);
        let lmb = eval_fallback(
            &[],
            &Mouse {
                buttons: vec![0x01],
                ..Default::default()
            },
            &c,
            driver,
        );
        assert_eq!(lmb.buttons, RIGHT_SHOULDER);
        assert_eq!(lmb.right_trigger, 0.0);
        let lmb_wheel = eval_fallback(
            &[],
            &Mouse {
                buttons: vec![0x01],
                ..Default::default()
            },
            &c,
            FallbackContext {
                radial_wheel: true,
                ..driver
            },
        );
        assert_eq!(lmb_wheel.buttons, 0);
        // Default aircraft pilot (no custom flight_*): Q=X yaw, E=B yaw, Space=RB fire.
        let pilot = FallbackContext {
            seat: EvalSeat::AircraftPilot,
            keyboard_driving: true,
            ..Default::default()
        };
        assert_eq!(eval_fallback(&[key(b'Q')], &Mouse::default(), &c, pilot).buttons, X);
        assert_eq!(eval_fallback(&[key(b'E')], &Mouse::default(), &c, pilot).buttons, B);
        assert_eq!(
            eval_fallback(&[key(0x20)], &Mouse::default(), &c, pilot).buttons,
            RIGHT_SHOULDER
        );
        // On foot aiming with Layer 2 native actions: X does not jump while swapping shoulder.
        let aim_x = eval_fallback(
            &[key(b'X')],
            &Mouse {
                buttons: vec![0x02],
                ..Default::default()
            },
            &c,
            FallbackContext {
                seat: EvalSeat::None,
                native_actions_layer2: true,
                ..Default::default()
            },
        );
        assert_eq!(aim_x.left_trigger, 1.0);
        assert_eq!(aim_x.buttons, 0);
    }

    #[test]
    fn radio_skips_automatic_positional_stick_but_keeps_manual_alt() {
        for wheel in [false, true] {
            assert_eq!(positional_mode(wheel, false, true, true), 0);
            assert_eq!(positional_mode(wheel, true, false, true), 2);
        }
        assert_eq!(positional_mode(true, false, false, false), 1);
        assert_eq!(positional_mode(false, false, true, false), 3);
    }

    #[test]
    fn perf_key_triggers_on_rising_edge_and_strips_f9() {
        let held = AtomicBool::new(false);
        let mut count = 0usize;
        let out = perf_key_with(vec![key(b'W'), key(0x78)], &held, || count += 1);
        assert_eq!(count, 1);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].virtual_key, b'W');
        // Holding F9 does not re-trigger.
        let out2 = perf_key_with(vec![key(0x78)], &held, || count += 1);
        assert_eq!(count, 1);
        assert!(out2.is_empty());
        // Release then press again triggers a second time.
        let _ = perf_key_with(vec![], &held, || count += 1);
        let _ = perf_key_with(vec![key(0x78)], &held, || count += 1);
        assert_eq!(count, 2);
    }

    #[test]
    fn pad_cursor_hidden_hides_on_pad_and_shows_on_keyboard_or_unlock() {
        assert!(!pad_cursor_hidden(false, false, false, false));
        assert!(pad_cursor_hidden(false, true, false, false));
        assert!(pad_cursor_hidden(true, false, false, false));
        assert!(!pad_cursor_hidden(true, false, true, false));
        assert!(!pad_cursor_hidden(true, true, false, true));
    }

    #[test]
    #[cfg(windows)]
    fn focus_click_swallows_activating_client_click_only() {
        use windows_sys::Win32::UI::WindowsAndMessaging as wm;
        let activate = |hit: u32, mouse: u32| ((mouse as isize) << 16) | hit as isize;
        let client = activate(wm::HTCLIENT, wm::WM_LBUTTONDOWN);
        ACTIVATING.store(0, Ordering::Relaxed);
        FOCUS_CLICK.store(0, Ordering::Relaxed);

        assert!(!handle_focus_click(wm::WM_MOUSEACTIVATE, 0, client));
        assert_ne!(ignored_buttons() & (1 << 1), 0);
        assert!(handle_focus_click(wm::WM_LBUTTONDOWN, 0, 0));
        assert_eq!(FOCUS_CLICK.load(Ordering::Relaxed), 1 << 1);
        assert!(handle_focus_click(wm::WM_LBUTTONUP, 0, 0));
        assert_eq!(FOCUS_CLICK.load(Ordering::Relaxed), 0);

        // Next click while already focused goes through.
        assert!(!handle_focus_click(wm::WM_LBUTTONDOWN, 0, 0));
        assert!(!handle_focus_click(wm::WM_LBUTTONUP, 0, 0));

        // Title-bar caption click does not swallow the first client click.
        assert!(!handle_focus_click(
            wm::WM_MOUSEACTIVATE,
            0,
            activate(wm::HTCAPTION, wm::WM_NCLBUTTONDOWN)
        ));
        assert!(!handle_focus_click(wm::WM_LBUTTONDOWN, 0, 0));
        assert!(!handle_focus_click(wm::WM_LBUTTONUP, 0, 0));
        // Focus loss clears any pending activation state.
        assert!(!handle_focus_click(wm::WM_MOUSEACTIVATE, 0, client));
        assert!(!handle_focus_click(wm::WM_KILLFOCUS, 0, 0));
        assert_eq!(ACTIVATING.load(Ordering::Relaxed), 0);
        assert_eq!(FOCUS_CLICK.load(Ordering::Relaxed), 0);
    }
}
