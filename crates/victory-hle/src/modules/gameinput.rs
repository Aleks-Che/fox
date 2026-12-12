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
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::{Condvar, LazyLock, Mutex, MutexGuard, PoisonError};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use super::xasync::{E_INVALIDARG, E_NOTIMPL};
use super::xgameruntime::{HRESULT, S_OK};
use crate::{HleExport, HleModule};

mod haptics;
mod hid;
mod playstation;
mod ps5_trigger;
mod taps;
#[cfg(any(windows, test))]
mod touchpad;

pub use playstation::DualSenseLoaderHooks;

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
        }
        0 // FALSE: continue to default handler after pads are released.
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
        }
    }
}

impl Controls {
    /// Lines `<function> <key> [<key>]` (keys in hex), and `mouse 0|1`,
    /// `sensitivity <x>`, `invert_y 0|1`, `deadzone <x>`, `curve <x>`,
    /// `full_at <n>`. What is not there keeps its default.
    fn parse(text: &str) -> Controls {
        let mut c = Controls::default();
        for line in text.lines() {
            let mut words = line.split_whitespace();
            let Some(name) = words.next() else { continue };
            let number =
                |w: Option<&str>| w.and_then(|v| v.parse::<f32>().ok()).filter(|v| v.is_finite());
            match name {
                "mouse" => c.mouse = words.next() != Some("0"),
                "invert_y" => c.invert_y = words.next() == Some("1"),
                "sensitivity" => {
                    c.sensitivity = number(words.next()).map_or(c.sensitivity, |v| v.clamp(0.05, 20.0))
                }
                "deadzone" => {
                    c.deadzone = number(words.next()).map_or(c.deadzone, |v| v.clamp(0.0, 0.9))
                }
                "curve" => c.curve = number(words.next()).map_or(c.curve, |v| v.clamp(0.3, 3.0)),
                "full_at" => {
                    c.full_at = number(words.next()).map_or(c.full_at, |v| v.clamp(200.0, 20000.0))
                }
                "wheel" => c.wheel = words.next() != Some("0"),
                "wheel_invert" => c.wheel_invert = words.next() == Some("1"),
                "walk" => c.walk = key_pair(words),
                "walk_scale" => {
                    c.walk_scale = number(words.next()).map_or(c.walk_scale, |v| v.clamp(0.05, 1.0))
                }
                "left_stick_drag" => c.left_drag = key_pair(words),
                "right_stick_drag" => c.right_drag = key_pair(words),
                "stick_drag_range" => {
                    c.drag_range = number(words.next()).map_or(c.drag_range, |v| v.clamp(50.0, 5000.0))
                }
                "flight_mouse" => c.flight_mouse = words.next() == Some("1"),
                _ => {
                    if let Some(i) = FLIGHT_NAMES.iter().position(|n| *n == name) {
                        c.flight[i] = key_pair(words);
                    } else if let Some(i) = FUNCTIONS.iter().position(|(n, ..)| *n == name) {
                        let mut keys = [0u8; 2];
                        for (key, word) in keys.iter_mut().zip(words) {
                            *key = u8::from_str_radix(word, 16).unwrap_or(0);
                        }
                        c.keys[i] = keys;
                    }
                }
            }
        }
        c
    }
}

/// Up to two virtual keys in hex, as the controls file writes them (0: none).
fn key_pair<'a>(words: impl Iterator<Item = &'a str>) -> [u8; 2] {
    let mut keys = [0u8; 2];
    for (key, word) in keys.iter_mut().zip(words) {
        *key = u8::from_str_radix(word, 16).unwrap_or(0);
    }
    keys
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
    }
    static ENV: std::sync::OnceLock<Env> = std::sync::OnceLock::new();
    let env = ENV.get_or_init(|| {
        let num = |name: &str| {
            std::env::var(name)
                .ok()
                .and_then(|v| v.trim().parse::<f32>().ok())
                .filter(|v| v.is_finite())
        };
        Env {
            walk_key: std::env::var("VICTORY_WALK_KEY")
                .ok()
                .and_then(|v| u8::from_str_radix(v.trim(), 16).ok())
                .unwrap_or(0),
            walk_scale: num("VICTORY_WALK_SCALE").map(|v| v.clamp(0.05, 1.0)),
            drag_range: num("VICTORY_STICK_DRAG_RANGE").map(|v| v.clamp(50.0, 5000.0)),
            wheel_invert: std::env::var("VICTORY_WHEEL_INVERT").is_ok_and(|v| v.trim() == "1"),
            flight_mouse: std::env::var("VICTORY_FLIGHT_MOUSE").is_ok_and(|v| v.trim() == "1"),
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
    c
}

/// The controls in effect: the file's, looked at again every half second.
pub(crate) fn controls() -> Controls {
    struct Read {
        looked: Option<Instant>,
        stamp: Option<std::time::SystemTime>,
        controls: Controls,
    }
    static READ: Mutex<Read> = Mutex::new(Read {
        looked: None,
        stamp: None,
        controls: Controls {
            keys: [[0; 2]; 24],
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
        },
    });
    let mut read = lock(&READ);
    if read
        .looked
        .is_none_or(|t| t.elapsed() >= Duration::from_millis(500))
    {
        let first = read.looked.is_none();
        read.looked = Some(Instant::now());
        let path = std::env::var_os("VICTORY_CONTROLS_FILE");
        let stamp = path
            .as_ref()
            .and_then(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok());
        if first || stamp != read.stamp {
            read.stamp = stamp;
            read.controls = match path.as_ref().and_then(|p| std::fs::read_to_string(p).ok()) {
                Some(text) => with_env(Controls::parse(&text)),
                None => with_env(Controls::default()),
            };
            if !first {
                tracing::info!("controls read again from VICTORY_CONTROLS_FILE");
            }
        }
    }
    read.controls.clone()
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
}

/// Alt held forces the emulated right stick even while the direct camera is
/// live (a temporary fallback the player can hold).
#[cfg(windows)]
pub(crate) fn right_stick_mouse_active() -> bool {
    // SAFETY: a plain key query.
    unsafe { windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(0x12) < 0 }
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
}

/// Mouse movement the title's window was told of since the last poll
/// (raw input, `lifecycle`).
#[cfg(windows)]
static MOUSE_MOVED: [std::sync::atomic::AtomicI32; 2] =
    [const { std::sync::atomic::AtomicI32::new(0) }; 2];

#[cfg(windows)]
pub(crate) fn mouse_moved(dx: i32, dy: i32) {
    MOUSE_MOVED[0].fetch_add(dx, Ordering::Relaxed);
    MOUSE_MOVED[1].fetch_add(dy, Ordering::Relaxed);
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

fn fallback_with(keys: &[KeyState], mouse: &Mouse, c: &Controls) -> PadState {
    let has = |vk: u8| keys.iter().any(|k| k.virtual_key == vk);
    // Shift, Ctrl and Alt as either of their keys; mouse buttons from the mouse.
    let down = |vk: u8| match vk {
        0 => false,
        0x01..=0x06 => mouse.buttons.contains(&vk),
        0x10 => has(0xA0) || has(0xA1),
        0x11 => has(0xA2) || has(0xA3),
        0x12 => has(0xA4) || has(0xA5),
        _ => has(vk),
    };
    let mut pad = PadState::default();
    // At the wheel with keyboard driving on: W / S are gas / brake, Shift / Ctrl
    // lean, and the mouse buttons are the shoulders; none does its on-foot job.
    #[cfg(windows)]
    let driving = crate::vehicle::keyboard_driving()
        && crate::vehicle::seat() == crate::vehicle::Seat::Driver;
    #[cfg(not(windows))]
    let driving = false;
    #[cfg(windows)]
    let cinematic = driving && crate::vehicle::is_cinematic_camera_active();
    #[cfg(not(windows))]
    let cinematic = false;
    // In the pilot's seat with flight keys bound, those keys fly and do not do
    // their on-foot job.
    let claims = |vk: u8| c.flight.iter().any(|keys| keys.contains(&vk));
    #[cfg(windows)]
    let flying = c.flight.iter().any(|keys| keys.iter().any(|&vk| vk != 0))
        && crate::vehicle::seat() == crate::vehicle::Seat::AircraftPilot;
    #[cfg(not(windows))]
    let flying = false;
    for (i, (_, does, _)) in FUNCTIONS.iter().enumerate() {
        if !c.keys[i].iter().any(|&vk| down(vk)) {
            continue;
        }
        if flying && c.keys[i].iter().any(|&vk| claims(vk)) {
            continue;
        }
        if driving {
            // W / S are the triggers below, not the left stick.
            if i == MOVE_UP || i == MOVE_DOWN {
                continue;
            }
            let lean = c.keys[i].iter().any(|&vk| matches!(vk, 0x10 | 0x11 | 0xA0..=0xA3));
            let mouse_button = c.keys[i].iter().any(|&vk| matches!(vk, 0x01 | 0x02));
            match does {
                // Lean keys lean instead of pressing their button.
                Does::Button(_) if lean => continue,
                // The mouse buttons are the shoulders, not the triggers.
                Does::LeftTrigger | Does::RightTrigger if mouse_button && !cinematic => continue,
                _ => {}
            }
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
    if flying {
        apply_flight_overrides(&mut pad, c, &down);
    }
    if driving {
        let on = |i: usize| -> f32 {
            if c.keys[i].iter().any(|&vk| down(vk)) { 1.0 } else { 0.0 }
        };
        let axis = |vk: u8| if down(vk) { 1.0 } else { 0.0 };
        pad.left_trigger = pad.left_trigger.max(on(MOVE_DOWN));
        pad.right_trigger = pad.right_trigger.max(on(MOVE_UP));
        pad.left_y = axis(0x10) - axis(0x11);
        if !cinematic {
            // In Cinematic Camera the mouse buttons stay the triggers, so the
            // title's `SPEED 1 / 2 / 3 [RMB] [LMB]` prompts work beside W / S.
            if mouse.buttons.contains(&0x01) {
                pad.buttons |= RIGHT_SHOULDER;
            }
            if mouse.buttons.contains(&0x02) {
                pad.buttons |= LEFT_SHOULDER;
            }
        }
    }
    let clamp = |v: f32| v.clamp(-1.0, 1.0);
    (pad.left_x, pad.left_y) = (clamp(pad.left_x), clamp(pad.left_y));
    (pad.right_x, pad.right_y) = (clamp(pad.right_x), clamp(pad.right_y));
    // The mouse's stick where it is pushed further than the keys'.
    if mouse.x.hypot(mouse.y) > pad.right_x.hypot(pad.right_y) {
        (pad.right_x, pad.right_y) = (mouse.x, mouse.y);
    }
    // In the pilot's seat with `flight_mouse`, the mouse flies: its stick is
    // the left stick (pitch / roll) and it does not turn the camera.
    if flying && c.flight_mouse {
        if mouse.x.abs() > pad.left_x.abs() {
            pad.left_x = mouse.x;
        }
        if mouse.y.abs() > pad.left_y.abs() {
            pad.left_y = mouse.y;
        }
        (pad.right_x, pad.right_y) = (0.0, 0.0);
    }
    // The wheel steps the weapon / radio D-pad for one poll (a tap keeps it
    // visible to the title's next read). Only while a controls file is active,
    // and not while the open world map takes the wheel for its zoom.
    let wheel = WHEEL_ACCUM.swap(0, Ordering::Relaxed);
    #[cfg(windows)]
    let map_wheel = crate::mapmouse::takes_wheel();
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
            advance_drag(&mut d.left, left_held, mouse.dx as f32, mouse.dy as f32, c.drag_range, c.invert_y),
            advance_drag(&mut d.right, right_held, mouse.dx as f32, mouse.dy as f32, c.drag_range, c.invert_y),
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
        let on_foot = extras && crate::vehicle::seat() == crate::vehicle::Seat::None;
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
            // Low and high frequency.
            rumble_motors: if index <= FALLBACK { 0x3 } else { 0 },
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
    fn new(source: Box<dyn Source>, one_pad: bool) -> &'static Hub {
        let hub = Box::into_raw(Box::new(Hub {
            object: Object {
                vtable: &INPUT,
                hub: std::ptr::null(),
            },
            devices: std::array::from_fn(Device::new),
            source: Mutex::new(source),
            one_pad,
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

    /// A hub over the host's input, polled from now on.
    fn start(source: Box<dyn Source>) -> &'static Hub {
        let hub = Hub::new(source, one_pad());
        hub.poll();
        std::thread::spawn(move || {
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
        let (pads, keys, mouse) = {
            let mut source = lock(&self.source);
            let mut pads: [_; PADS] = std::array::from_fn(|slot| source.pad(slot));
            padtape::apply(&mut pads);
            (pads, source.keys(), source.mouse(&c))
        };
        let events = self
            .state()
            .poll(&self.devices, self.one_pad, pads, keys, &mouse, &c);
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
    fn poll(
        &mut self,
        devices: &[Device; DEVICES],
        one_pad: bool,
        pads: [Option<PadState>; PADS],
        keys: Vec<KeyState>,
        mouse: &Mouse,
        c: &Controls,
    ) -> Vec<Event> {
        let now = now();
        let mut events = std::mem::take(&mut self.pending);
        if one_pad {
            // Keep short KB/M taps visible until the title reads the merged pad.
            let kbm = self.taps.poll(fallback_with(&keys, mouse, c), true, now);
            let pad = pads.into_iter().flatten().fold(kbm, merged);
            self.update(devices, FALLBACK, Some(Value::Pad(pad)), now, &mut events);
            self.update(devices, KEYBOARD, Some(Value::Keys(keys)), now, &mut events);
            return events;
        }
        let any_pad = pads.iter().any(Option::is_some);
        for (slot, pad) in pads.into_iter().enumerate() {
            self.update(devices, slot, pad.map(Value::Pad), now, &mut events);
        }
        let fallback = (!any_pad)
            .then(|| Value::Pad(self.taps.poll(fallback_with(&keys, mouse, c), true, now)));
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
    let mut source = lock(&device.hub().source);
    if one_pad {
        // The one pad is every host pad.
        for slot in 0..PADS {
            if source.pad(slot).is_some() {
                source.rumble(slot, speed(low), speed(high));
            }
        }
    } else {
        source.rumble(device.index, speed(low), speed(high));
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

/// Host input: XInput pads, the keyboard while our process has focus.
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

    /// Asking XInput about an empty slot is slow; look again this often.
    const EMPTY_SLOT_RECHECK: Duration = Duration::from_secs(1);

    /// XInput slots observed connected so [`stop_xinput_rumble`] only touches live slots.
    static XINPUT_CONNECTED: [AtomicBool; PADS] = [const { AtomicBool::new(false) }; PADS];

    /// Zeroes rumble motors on any XInput slot previously seen connected (idempotent).
    pub(super) fn stop_xinput_rumble() {
        let zero = XINPUT_VIBRATION {
            wLeftMotorSpeed: 0,
            wRightMotorSpeed: 0,
        };
        for (slot, connected) in XINPUT_CONNECTED.iter().enumerate() {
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

    #[derive(Default)]
    pub(super) struct Host {
        /// Slots last reported empty by XInput and the deadline to probe them again.
        empty_until: [Option<Instant>; PADS],
        /// The mouse's velocity (counts a second) and when it was last read.
        mouse: (f32, f32, Option<Instant>),
        /// Sony pads on raw HID, in the slots XInput leaves free.
        hid: hid::devices::Pads,
        /// Event-driven Raw Input keyboard tracker (with automatic polling fallback).
        keyboard: keyboard::Keyboard,
    }

    impl Host {
        /// A Sony pad in `slot`, when XInput has none there and
        /// `VICTORY_HID_PADS` allows them.
        fn hid_pad(&mut self, slot: usize) -> Option<PadState> {
            static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            if !*ON.get_or_init(|| std::env::var_os("VICTORY_HID_PADS").is_none_or(|v| v != "0")) {
                return None;
            }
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
            if self.empty_until[slot].is_some_and(|until| Instant::now() < until) {
                return self.hid_pad(slot);
            }
            let mut state = XINPUT_STATE::default();
            // SAFETY: room for the state.
            if unsafe { XInputGetState(slot as u32, &mut state) } != 0 {
                XINPUT_CONNECTED[slot].store(false, Ordering::Relaxed);
                self.empty_until[slot] = Some(Instant::now() + EMPTY_SLOT_RECHECK);
                return self.hid_pad(slot);
            }
            XINPUT_CONNECTED[slot].store(true, Ordering::Relaxed);
            if self.empty_until[slot].take().is_some() {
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

        fn keys(&mut self) -> Vec<KeyState> {
            let mut down = scripted();
            for vk in self.keyboard.held(focused()) {
                if !down.contains(&vk) {
                    down.push(vk);
                }
            }
            down.into_iter()
                .map(|vk| KeyState {
                    // SAFETY: plain query.
                    scan_code: unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC_EX) },
                    virtual_key: vk,
                    // shortcut: no characters (code point 0);
                    // the title reads scan codes and virtual keys only.
                    ..Default::default()
                })
                .collect()
        }

        fn mouse(&mut self, c: &Controls) -> Mouse {
            use std::sync::atomic::Ordering::Relaxed;
            // Refresh the direct camera's radial-wheel hint off the camera thread.
            if crate::mousehook::active() {
                crate::mousehook::refresh_radial_wheel_cache();
            }
            let (dx, dy) = (
                MOUSE_MOVED[0].swap(0, Relaxed),
                MOUSE_MOVED[1].swap(0, Relaxed),
            );
            // The open world map has the mouse (`VICTORY_MAP_MOUSE=full`): the
            // cursor is free, its clicks are the map's pad pulses, and nothing
            // of the mouse drives the stand-in pad or the camera.
            if crate::mapmouse::has_mouse() {
                return Mouse::default();
            }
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
                return Mouse::default();
            }
            let buttons = [0x01_u8, 0x02, 0x04, 0x05, 0x06]
                .into_iter()
                // SAFETY: plain queries.
                .filter(|&vk| unsafe { GetAsyncKeyState(i32::from(vk)) } < 0)
                .collect();
            if !c.mouse {
                return Mouse {
                    buttons,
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
            Mouse { buttons, x, y, dx, dy }
        }

        fn rumble(&mut self, slot: usize, low: u16, high: u16) {
            if self.empty_until[slot].is_some() {
                self.hid.rumble(slot, low, high);
                return;
            }
            let speeds = XINPUT_VIBRATION {
                wLeftMotorSpeed: low,
                wRightMotorSpeed: high,
            };
            // SAFETY: a valid vibration; an empty slot just fails.
            unsafe { XInputSetState(slot as u32, &speeds) };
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

        /// Every key the title is told of that is down, asked one by one.
        fn all_down() -> Vec<u8> {
            (0..=0xFF_u8).filter(|&vk| counted(vk) && down(vk)).collect()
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
            /// The keys held; none without focus.
            pub(in super::super) fn held(&mut self, focused: bool) -> Vec<u8> {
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
                    return if focused { all_down() } else { Vec::new() };
                };
                raw.drain(&mut self.held);
                if !focused {
                    self.was_focused = false;
                    return Vec::new();
                }
                self.polls = self.polls.wrapping_add(1);
                if !self.was_focused || self.polls.is_multiple_of(FULL_EVERY) {
                    let all = all_down();
                    if self.was_focused && all.iter().any(|&vk| !self.held[usize::from(vk)]) {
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
                    self.held = [false; 256];
                    for &vk in &all {
                        self.held[usize::from(vk)] = true;
                    }
                    self.was_focused = true;
                    return all;
                }
                // Asked about: a release raw input missed does not stick.
                (0..=0xFF_u8)
                    .filter(|&vk| {
                        let i = usize::from(vk);
                        if self.held[i] && !down(vk) {
                            self.held[i] = false;
                        }
                        self.held[i] && counted(vk)
                    })
                    .collect()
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
}
