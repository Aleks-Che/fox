//! DualSense / DualSense Edge / DualShock 4 output reports, adaptive-trigger
//! state, dynamic light bar, player indicator LEDs, and Wave 2 loader callback
//! coordination (`ps5_rumble`, `vehicle_notch`).
//!
//! All features here are strictly opt-in (default = off when environment
//! variables are unset, leaving existing `victory-hle` HID behavior unchanged):
//! - `VICTORY_DS_TRIGGERS=auto|1|2|3` (`0`/unset = off): forwards the title's
//!   PS5 adaptive-trigger effects, dynamic light bar, trigger rumble levels,
//!   R2 vehicle notch, and PS5 rumble curve. `2` = fixed strong test on both
//!   triggers; `3` = title PlayStation preset demo.
//! - `VICTORY_DS_TRIGGER_STRENGTH=strong|medium|weak|off`: scales adaptive
//!   trigger resistance and vibration amplitude (default `strong` when enabled).
//! - `VICTORY_DS_TRIGGER_RUMBLE=wall`: maps GameInput `SetRumble` trigger
//!   levels to rigid wall (`0x21`) instead of dynamic vibration (`0x26`).
//! - `VICTORY_DS_LIGHTBAR=<#RRGGBB|red|amber|magenta|white|blue|off|dynamic>`:
//!   sets a fixed RGB light bar colour or opts into the title's dynamic light
//!   bar effects (`dynamic`). Unset = untouched unless `VICTORY_DS_TRIGGERS` is
//!   active.
//! - `VICTORY_DS_PLAYER_LEDS=auto|on|1|p1..p4|0xXX` (`0`/unset = off): sets
//!   the DualSense's 5-LED player indicator bar.
//! - `VICTORY_PAD_EFFECTS_LOG=1`: enables diagnostic logging for the R2 vehicle
//!   notch producer (forwarded to `victory-loader::vehicle_notch` in Wave 2).
//!
//! Report layouts and CRC-32 follow Linux's `hid-playstation` and `hid-sony`
//! drivers. Ported from `FrancescoGelosoEterea/VIscosity` (`gameinput/hid.rs`,
//! commit `d8db7a0`) and `lobomfz/VIctory-xmem#273` (`pad_effects.rs`) via
//! `larp-main` (`crates/larp-hle/src/modules/gameinput/playstation.rs`),
//! GPL-3.0-or-later.

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex, PoisonError};

use super::ps5_trigger::Intensity;
use super::{MENU, PadState, VIEW};

/// Sony Interactive Entertainment USB vendor id.
pub(super) const SONY_VID: u16 = 0x054C;
/// DualShock 4 wireless USB adapter PID.
pub(super) const DONGLE_PID: u16 = 0x0BA0;

/// Default PlayStation blue restored by a type-2 light bar reset effect.
pub(super) const LIGHTBAR_DEFAULT: [u8; 3] = [0x00, 0x00, 0x40];

/// DualSense `player_leds` immediate bit (bit 5): disables fade-in animation.
pub(super) const PLAYER_LED_IMMEDIATE: u8 = 0x20;

/// Which PlayStation controller family a report belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Sony {
    DualShock4,
    DualSense,
}

impl Sony {
    /// Classifies a Sony controller by USB VID/PID (`None` for other devices).
    pub(super) fn of(vendor: u16, product: u16) -> Option<Self> {
        if vendor != SONY_VID {
            return None;
        }
        match product {
            // DualShock 4 v1, v2, and wireless USB adapter.
            0x05C4 | 0x09CC | DONGLE_PID => Some(Self::DualShock4),
            // DualSense and DualSense Edge.
            0x0CE6 | 0x0DF2 => Some(Self::DualSense),
            _ => None,
        }
    }
}

impl From<super::hid::Kind> for Sony {
    fn from(kind: super::hid::Kind) -> Self {
        match kind {
            super::hid::Kind::Ds4 => Self::DualShock4,
            super::hid::Kind::DualSense => Self::DualSense,
        }
    }
}

/// One DualSense adaptive-trigger effect: the eleven bytes Sony's output
/// report carries (mode byte, followed by ten parameter bytes).
pub(super) type Trigger = [u8; 11];

/// Desired adaptive-trigger effects for L2 and R2. Mode byte 0 means inactive.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Triggers {
    pub left: Trigger,
    pub right: Trigger,
}

/// PlayStation adaptive-trigger & light bar interoperability presets matching
/// the title's PS5 control settings for build 1.0.2.1.
pub(super) mod title_presets {
    use super::{Trigger, encode_multi_position};

    /// 10-zone `Strength` curves (`0` = disabled, `1..=8` = resistance level).
    pub const RIFLE_SHOTGUN_SNIPER: [u8; 10] = [1, 1, 1, 1, 1, 1, 1, 2, 2, 1];
    pub const VEH_BRAKE_HEAVY: [u8; 10] = [0, 0, 0, 2, 3, 5, 5, 3, 2, 2];

    /// Light bar RGB presets.
    pub const LIGHTBAR_MAGENTA: [u8; 3] = [0xF3, 0x30, 0xD9];
    pub const LIGHTBAR_RED: [u8; 3] = [0xFF, 0x00, 0x00];
    pub const LIGHTBAR_AMBER: [u8; 3] = [0x94, 0x4F, 0x00];
    pub const LIGHTBAR_WHITE: [u8; 3] = [0xFF, 0xFF, 0xFF];

    pub fn resistance(strengths: [u8; 10]) -> Trigger {
        encode_multi_position(0x21, strengths, 0)
    }
}

/// Parsed `VICTORY_DS_TRIGGERS` mode (default: `Off`, opt-in).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum TriggerSetting {
    Off = 0,
    Auto = 1,
    ForceOn = 2,
    Test = 3,
    Demo = 4,
}

pub(super) fn parse_trigger_setting(raw: Option<&str>) -> TriggerSetting {
    let Some(val) = raw.map(str::trim) else {
        return TriggerSetting::Off;
    };
    if val.is_empty()
        || val == "0"
        || val.eq_ignore_ascii_case("off")
        || val.eq_ignore_ascii_case("false")
        || val.eq_ignore_ascii_case("no")
    {
        return TriggerSetting::Off;
    }
    if val.eq_ignore_ascii_case("auto") {
        return TriggerSetting::Auto;
    }
    match val {
        "1" => TriggerSetting::ForceOn,
        "2" => TriggerSetting::Test,
        "3" => TriggerSetting::Demo,
        _ if val.eq_ignore_ascii_case("on")
            || val.eq_ignore_ascii_case("true")
            || val.eq_ignore_ascii_case("yes") =>
        {
            TriggerSetting::ForceOn
        }
        _ => TriggerSetting::Off,
    }
}

#[cfg(test)]
static TEST_TRIGGER_OVERRIDE: AtomicU8 = AtomicU8::new(0xFF);

fn trigger_setting() -> TriggerSetting {
    #[cfg(test)]
    {
        let ov = TEST_TRIGGER_OVERRIDE.load(Ordering::Acquire);
        if ov != 0xFF {
            return match ov {
                1 => TriggerSetting::Auto,
                2 => TriggerSetting::ForceOn,
                3 => TriggerSetting::Test,
                4 => TriggerSetting::Demo,
                _ => TriggerSetting::Off,
            };
        }
    }
    static SETTING: LazyLock<TriggerSetting> = LazyLock::new(|| {
        parse_trigger_setting(std::env::var("VICTORY_DS_TRIGGERS").ok().as_deref())
    });
    *SETTING
}

/// Trimmed boolean flag parser (`1`/`on`/`true`/`yes`).
pub(super) fn parse_flag(raw: Option<&str>) -> bool {
    raw.map(str::trim).is_some_and(|v| {
        v == "1"
            || v.eq_ignore_ascii_case("on")
            || v.eq_ignore_ascii_case("true")
            || v.eq_ignore_ascii_case("yes")
    })
}

pub(super) fn env_flag(name: &str) -> bool {
    parse_flag(std::env::var(name).ok().as_deref())
}

/// How raw Sony HID pads coexist with XInput (`VICTORY_HID_PADS`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HidPadsMode {
    /// `0` / `off` / `false`: XInput only.
    Off,
    /// Default (`auto` / `1` / unset): native Sony HID stands aside while any
    /// XInput slot is occupied (prevents double-input with DS4Windows / Steam Input).
    Auto,
    /// `both` / `all` / `force`: allow XInput and raw Sony HID simultaneously.
    Both,
}

pub(super) fn parse_hid_pads_mode(raw: Option<&str>) -> HidPadsMode {
    match raw.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        Some("0" | "off" | "false" | "no") => HidPadsMode::Off,
        Some("both" | "all" | "force") => HidPadsMode::Both,
        _ => HidPadsMode::Auto,
    }
}

pub(super) fn hid_pads_mode() -> HidPadsMode {
    static MODE: std::sync::OnceLock<HidPadsMode> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| parse_hid_pads_mode(std::env::var("VICTORY_HID_PADS").ok().as_deref()))
}

/// Whether raw Sony HID pads are enabled (`VICTORY_HID_PADS != 0`).
pub(super) fn hid_pads_enabled() -> bool {
    hid_pads_mode() != HidPadsMode::Off
}

/// Whether raw Sony HID should supply pads given whether any XInput slot is
/// currently occupied (`HidPadsMode::Auto` yields to XInput remappers).
pub(super) fn use_native_hid(any_xinput_connected: bool) -> bool {
    match hid_pads_mode() {
        HidPadsMode::Off => false,
        HidPadsMode::Auto => !any_xinput_connected,
        HidPadsMode::Both => true,
    }
}

/// Whether `VICTORY_PAD_EFFECTS_LOG=1` is set (diagnostic logging for R2 notch).
pub(super) fn pad_effects_log_enabled() -> bool {
    static LOG: LazyLock<bool> = LazyLock::new(|| env_flag("VICTORY_PAD_EFFECTS_LOG"));
    *LOG
}

/// Parsed `VICTORY_DS_LIGHTBAR` setting (default: `Unset`, opt-in).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LightbarSetting {
    Unset,
    Dynamic,
    Fixed([u8; 3]),
}

pub(super) fn parse_lightbar_color(raw: &str) -> Option<[u8; 3]> {
    let s = raw.trim();
    if s.eq_ignore_ascii_case("off") {
        return Some([0, 0, 0]);
    }
    if s.eq_ignore_ascii_case("blue") {
        return Some(LIGHTBAR_DEFAULT);
    }
    if s.eq_ignore_ascii_case("red") {
        return Some(title_presets::LIGHTBAR_RED);
    }
    if s.eq_ignore_ascii_case("amber") || s.eq_ignore_ascii_case("orange") {
        return Some(title_presets::LIGHTBAR_AMBER);
    }
    if s.eq_ignore_ascii_case("magenta") || s.eq_ignore_ascii_case("pink") {
        return Some(title_presets::LIGHTBAR_MAGENTA);
    }
    if s.eq_ignore_ascii_case("white") {
        return Some(title_presets::LIGHTBAR_WHITE);
    }
    let hex = s.strip_prefix('#').unwrap_or(s);
    if hex.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some([r, g, b])
}

pub(super) fn parse_lightbar_setting(raw: Option<&str>) -> LightbarSetting {
    let Some(s) = raw.map(str::trim) else {
        return LightbarSetting::Unset;
    };
    if s.is_empty() {
        return LightbarSetting::Unset;
    }
    if s.eq_ignore_ascii_case("dynamic") {
        return LightbarSetting::Dynamic;
    }
    match parse_lightbar_color(s) {
        Some(rgb) => LightbarSetting::Fixed(rgb),
        None => LightbarSetting::Unset,
    }
}

fn configured_lightbar_setting() -> LightbarSetting {
    static SETTING: LazyLock<LightbarSetting> = LazyLock::new(|| {
        parse_lightbar_setting(std::env::var("VICTORY_DS_LIGHTBAR").ok().as_deref())
    });
    *SETTING
}

/// DualSense 5-LED player indicator setting (`VICTORY_DS_PLAYER_LEDS`, opt-in).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PlayerLeds {
    Off,
    Auto,
    Mask(u8),
}

/// Standard DualSense 5-LED indicator bitmask for player slot `0..=3`
/// (following Linux `hid-playstation.c`: center LED for P1, symmetric pairs
/// for P2-P4, all 5 for 5+).
pub(super) fn player_led_mask(slot: usize) -> u8 {
    match slot {
        0 => 0x04, // ..*.. (Player 1)
        1 => 0x0A, // .*.*. (Player 2)
        2 => 0x15, // *.*.* (Player 3)
        3 => 0x1B, // **.** (Player 4)
        _ => 0x1F, // *****
    }
}

pub(super) fn parse_player_leds(raw: Option<&str>) -> PlayerLeds {
    let Some(val) = raw.map(str::trim) else {
        return PlayerLeds::Off;
    };
    if val.is_empty()
        || val == "0"
        || val.eq_ignore_ascii_case("off")
        || val.eq_ignore_ascii_case("false")
        || val.eq_ignore_ascii_case("no")
    {
        return PlayerLeds::Off;
    }
    if val == "1"
        || val.eq_ignore_ascii_case("on")
        || val.eq_ignore_ascii_case("auto")
        || val.eq_ignore_ascii_case("true")
        || val.eq_ignore_ascii_case("yes")
    {
        return PlayerLeds::Auto;
    }
    if val.eq_ignore_ascii_case("p1") {
        return PlayerLeds::Mask(player_led_mask(0) | PLAYER_LED_IMMEDIATE);
    }
    if val.eq_ignore_ascii_case("p2") {
        return PlayerLeds::Mask(player_led_mask(1) | PLAYER_LED_IMMEDIATE);
    }
    if val.eq_ignore_ascii_case("p3") {
        return PlayerLeds::Mask(player_led_mask(2) | PLAYER_LED_IMMEDIATE);
    }
    if val.eq_ignore_ascii_case("p4") {
        return PlayerLeds::Mask(player_led_mask(3) | PLAYER_LED_IMMEDIATE);
    }
    let hex = val
        .strip_prefix("0x")
        .or_else(|| val.strip_prefix("0X"))
        .or_else(|| val.strip_prefix("mask:"));
    if let Some(hex) = hex
        && let Ok(mask) = u8::from_str_radix(hex.trim(), 16)
    {
        return PlayerLeds::Mask(mask & 0x3F);
    }
    PlayerLeds::Off
}

fn configured_player_leds() -> PlayerLeds {
    static SETTING: LazyLock<PlayerLeds> = LazyLock::new(|| {
        parse_player_leds(std::env::var("VICTORY_DS_PLAYER_LEDS").ok().as_deref())
    });
    *SETTING
}

/// Optional live override for player LEDs (`None` = follow env).
static LIVE_PLAYER_LEDS: Mutex<Option<PlayerLeds>> = Mutex::new(None);

pub(super) fn set_live_player_leds(spec: Option<&str>) {
    let val = spec.map(|s| parse_player_leds(Some(s)));
    *LIVE_PLAYER_LEDS
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = val;
}

/// Desired DualSense `player_leds` byte for `slot`, or `None` when untouched.
pub(super) fn player_leds_for_slot(slot: Option<usize>) -> Option<u8> {
    if RELEASING.load(Ordering::Acquire) {
        return None;
    }
    let mode = LIVE_PLAYER_LEDS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .unwrap_or_else(configured_player_leds);
    match mode {
        PlayerLeds::Off => None,
        PlayerLeds::Auto => Some(player_led_mask(slot.unwrap_or(0)) | PLAYER_LED_IMMEDIATE),
        PlayerLeds::Mask(mask) => Some(mask),
    }
}

/// Whether a PlayStation pad is currently open/connected.
static CONNECTED_NOW: AtomicBool = AtomicBool::new(false);

/// Set during process exit so every open pad writes its release report (`0x05`
/// trigger off, motors 0) and ignores late trigger/rumble updates.
static RELEASING: AtomicBool = AtomicBool::new(false);

pub(super) fn is_releasing() -> bool {
    RELEASING.load(Ordering::Acquire)
}

/// Whether `VICTORY_DS_TRIGGERS` asks for the trigger / notch / rumble hooks
/// to be installed at startup (false when unset or `0`, or in `auto` mode when
/// `VICTORY_HID_PADS=0`).
pub(super) fn triggers_hooks_enabled() -> bool {
    match trigger_setting() {
        TriggerSetting::Off => false,
        TriggerSetting::ForceOn | TriggerSetting::Test | TriggerSetting::Demo => true,
        TriggerSetting::Auto => cfg!(windows) && hid_pads_enabled(),
    }
}

/// Whether dynamic title light bar decoding is opted into (either via
/// `VICTORY_DS_LIGHTBAR=dynamic` or via `VICTORY_DS_TRIGGERS` being enabled).
pub(super) fn dynamic_lightbar_enabled() -> bool {
    matches!(configured_lightbar_setting(), LightbarSetting::Dynamic) || triggers_enabled()
}

/// Whether the title's `.data` pad-apply slot hook should be installed at startup.
pub(super) fn any_hook_wanted() -> bool {
    triggers_hooks_enabled() || matches!(configured_lightbar_setting(), LightbarSetting::Dynamic)
}

/// Whether DualSense adaptive-trigger effects, trigger rumble levels, R2 notch,
/// and PS5 rumble curve are active right now.
pub(super) fn triggers_enabled() -> bool {
    if RELEASING.load(Ordering::Acquire) {
        return false;
    }
    match trigger_setting() {
        TriggerSetting::Off => false,
        TriggerSetting::ForceOn | TriggerSetting::Test | TriggerSetting::Demo => true,
        TriggerSetting::Auto => {
            cfg!(windows) && hid_pads_enabled() && CONNECTED_NOW.load(Ordering::Acquire)
        }
    }
}

/// Callbacks connecting `victory-hle`'s DualSense lifecycle to `victory-loader`'s
/// `ps5_rumble` and `vehicle_notch` hooks (registered in Wave 2 from `run.rs`).
#[derive(Clone, Copy, Default)]
pub struct DualSenseLoaderHooks {
    /// Called whenever PS5 rumble curve active state changes (`victory_loader::ps5_rumble::set_active`).
    pub set_ps5_rumble_active: Option<fn(bool)>,
    /// Called whenever R2 vehicle notch active state changes (`victory_loader::vehicle_notch::set_active`).
    pub set_vehicle_notch_active: Option<fn(bool)>,
    /// Called from `apply_hook` with the title's pad object address (`victory_loader::vehicle_notch::set_pad`).
    pub set_vehicle_notch_pad: Option<fn(usize)>,
}

static LOADER_HOOKS: Mutex<DualSenseLoaderHooks> = Mutex::new(DualSenseLoaderHooks {
    set_ps5_rumble_active: None,
    set_vehicle_notch_active: None,
    set_vehicle_notch_pad: None,
});
/// Lock-free function pointer copy for the hot `apply_hook` path (`fn(usize)`).
static NOTCH_PAD_CB: AtomicUsize = AtomicUsize::new(0);
/// Most recent pad object pointer observed by `apply_hook`.
static LAST_PAD_OBJECT: AtomicUsize = AtomicUsize::new(0);

pub(super) fn register_loader_hooks(hooks: DualSenseLoaderHooks) {
    {
        let mut guard = LOADER_HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *guard = hooks;
    }
    NOTCH_PAD_CB.store(
        hooks.set_vehicle_notch_pad.map_or(0, |f| f as usize),
        Ordering::Release,
    );
    sync_active_hooks();
    let pad = LAST_PAD_OBJECT.load(Ordering::Acquire);
    if pad != 0
        && let Some(cb) = hooks.set_vehicle_notch_pad
    {
        cb(pad);
    }
}

pub(super) fn set_ps5_rumble_callback(cb: fn(bool)) {
    {
        let mut guard = LOADER_HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.set_ps5_rumble_active = Some(cb);
    }
    cb(triggers_enabled());
}

pub(super) fn set_vehicle_notch_callback(cb: fn(bool)) {
    {
        let mut guard = LOADER_HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.set_vehicle_notch_active = Some(cb);
    }
    cb(triggers_enabled());
}

pub(super) fn set_vehicle_notch_pad_callback(cb: fn(usize)) {
    {
        let mut guard = LOADER_HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.set_vehicle_notch_pad = Some(cb);
    }
    NOTCH_PAD_CB.store(cb as usize, Ordering::Release);
    let pad = LAST_PAD_OBJECT.load(Ordering::Acquire);
    if pad != 0 {
        cb(pad);
    }
}

pub(super) fn last_pad_object() -> usize {
    LAST_PAD_OBJECT.load(Ordering::Acquire)
}

/// Lock-free hot-path notification from `ps5_trigger::apply_hook`.
#[cfg(any(windows, test))]
pub(super) fn notify_pad_object(pad: usize) {
    LAST_PAD_OBJECT.store(pad, Ordering::Release);
    let cb = NOTCH_PAD_CB.load(Ordering::Acquire);
    if cb != 0 {
        // SAFETY: stored from a valid `fn(usize)` in `register_loader_hooks` / `set_vehicle_notch_pad_callback`.
        let f: fn(usize) = unsafe { std::mem::transmute(cb) };
        f(pad);
    }
}

/// Pushes current `triggers_enabled()` state to registered Wave 2 callbacks.
pub(super) fn sync_active_hooks() {
    let active = triggers_enabled();
    let hooks = *LOADER_HOOKS
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(cb) = hooks.set_ps5_rumble_active {
        cb(active);
    }
    if let Some(cb) = hooks.set_vehicle_notch_active {
        cb(active);
    }
}

/// Refreshes `CONNECTED_NOW` from HID device paths (at hook install time).
#[cfg(windows)]
pub(super) fn refresh_connected_present() {
    CONNECTED_NOW.store(present(), Ordering::Release);
    sync_active_hooks();
}

/// Called by the HID backend when a PlayStation pad opens.
#[cfg(windows)]
pub(super) fn on_pad_connected() {
    let was = CONNECTED_NOW.swap(true, Ordering::AcqRel);
    sync_active_hooks();
    super::haptics::on_playstation_connected();
    if !was && triggers_enabled() {
        tracing::info!(
            "PlayStation pad active: DualSense adaptive triggers, light bar, R2 notch, and PS5 rumble curve enabled"
        );
    }
}

/// Called by the HID backend when a PlayStation pad closes.
#[cfg(windows)]
pub(super) fn on_pad_count_changed(remaining_open: usize) {
    let any = remaining_open > 0;
    CONNECTED_NOW.store(any, Ordering::Release);
    if !any {
        sync_active_hooks();
        if !triggers_enabled() {
            clear_effects();
        }
    }
}

/// Marks the process as exiting, clears effect state, and deactivates callbacks.
pub(super) fn begin_release() {
    RELEASING.store(true, Ordering::Release);
    CONNECTED_NOW.store(false, Ordering::Release);
    sync_active_hooks();
    clear_effects();
}

#[cfg(test)]
pub(super) fn reset_releasing_for_test() {
    RELEASING.store(false, Ordering::Release);
}

/// Clears queued hooked and `SetRumble`-derived adaptive trigger effects
/// (called when in-game Vibration & Haptics Strength is muted to 0).
pub(super) fn clear_triggers() {
    *HOOKED.lock().unwrap_or_else(PoisonError::into_inner) = Triggers::default();
    *LEVELS.lock().unwrap_or_else(PoisonError::into_inner) = Triggers::default();
}

pub(super) fn clear_effects() {
    clear_triggers();
    *TITLE_LIGHTBAR
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = None;
}

/// Cleanly disables an adaptive trigger motor (DualSense mode `0x05`).
pub(super) const fn effect_off() -> Trigger {
    [0x05, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
}

/// Encodes a 10-zone `Strength` array (`0` = zone inactive, `1..=8` = force)
/// into DualSense's 11-byte multi-position payload (`0x21` Feedback, `0x25`
/// Weapon, or `0x26` Vibration with `frequency_hz` at byte 9).
pub(super) fn encode_multi_position(mode: u8, strengths: [u8; 10], frequency_hz: u8) -> Trigger {
    let mut effect = [0u8; 11];
    let mut mask = 0u16;
    let mut packed = 0u32;
    for (zone, &strength) in strengths.iter().enumerate() {
        if strength == 0 {
            continue;
        }
        mask |= 1u16 << zone;
        let force = u32::from(strength.min(8) - 1);
        packed |= force << (3 * zone);
    }
    if mask == 0 {
        return effect_off();
    }
    effect[0] = mode;
    effect[1] = (mask & 0xFF) as u8;
    effect[2] = ((mask >> 8) & 0x03) as u8;
    effect[3..7].copy_from_slice(&packed.to_le_bytes());
    effect[9] = frequency_hz;
    effect
}

/// Sony's uniform zone-bitmask form across all 10 zones (`force` in `0..=7`).
fn zone_effect(mode: u8, force: u8, frequency: u8) -> Trigger {
    let mut effect = [0u8; 11];
    effect[0] = mode;
    effect[1] = 0xFF; // zones 0..7
    effect[2] = 0x03; // zones 8..9
    let force = u32::from(force.min(7));
    let mut bits = 0u32;
    for zone in 0..10 {
        bits |= force << (3 * zone);
    }
    effect[3..7].copy_from_slice(&bits.to_le_bytes());
    effect[9] = frequency;
    effect
}

/// Fixed strong feedback test on both triggers (`VICTORY_DS_TRIGGERS=2`).
fn test_effect() -> Triggers {
    Triggers {
        left: zone_effect(0x21, 7, 0),
        right: zone_effect(0x21, 7, 0),
    }
}

/// Title PlayStation preset demo (`VICTORY_DS_TRIGGERS=3`: left = heavy brake,
/// right = rifle break).
fn title_demo_effect() -> Triggers {
    Triggers {
        left: title_presets::resistance(title_presets::VEH_BRAKE_HEAVY),
        right: title_presets::resistance(title_presets::RIFLE_SHOTGUN_SNIPER),
    }
}

static HOOKED: Mutex<Triggers> = Mutex::new(Triggers {
    left: [0; 11],
    right: [0; 11],
});
static LEVELS: Mutex<Triggers> = Mutex::new(Triggers {
    left: [0; 11],
    right: [0; 11],
});

fn lock_triggers(slot: &'static Mutex<Triggers>) -> Triggers {
    *slot.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(windows)]
pub(super) fn current_hooked_triggers() -> Triggers {
    lock_triggers(&HOOKED)
}

#[cfg(windows)]
pub(super) fn set_hooked_triggers(triggers: Triggers) {
    *HOOKED.lock().unwrap_or_else(PoisonError::into_inner) = triggers;
}

/// Live PS5-style trigger intensity (`0xFF` = follow `VICTORY_DS_TRIGGER_STRENGTH`).
static LIVE_TRIGGER_INTENSITY: AtomicU8 = AtomicU8::new(0xFF);

fn configured_trigger_intensity() -> Intensity {
    static INTENSITY: LazyLock<Intensity> = LazyLock::new(|| {
        Intensity::parse(
            std::env::var("VICTORY_DS_TRIGGER_STRENGTH")
                .ok()
                .as_deref(),
        )
    });
    *INTENSITY
}

pub(super) fn trigger_intensity() -> Intensity {
    let raw = LIVE_TRIGGER_INTENSITY.load(Ordering::Acquire);
    if raw == 0xFF {
        configured_trigger_intensity()
    } else {
        Intensity::from_raw(raw)
    }
}

pub(super) fn set_live_trigger_intensity(spec: &str) {
    let intensity = Intensity::parse(Some(spec));
    LIVE_TRIGGER_INTENSITY.store(intensity as u8, Ordering::Release);
}

/// Desired trigger effects right now, scaled by [`trigger_intensity`].
pub(super) fn triggers() -> Triggers {
    if RELEASING.load(Ordering::Acquire)
        || !super::Feedback::current().enabled()
        || !triggers_enabled()
    {
        return Triggers::default();
    }
    match trigger_setting() {
        TriggerSetting::Test => return test_effect(),
        TriggerSetting::Demo => return title_demo_effect(),
        _ => {}
    }
    let intensity = trigger_intensity();
    if intensity == Intensity::Off {
        return Triggers::default();
    }
    let raw = per_trigger(lock_triggers(&HOOKED), lock_triggers(&LEVELS));
    Triggers {
        left: super::ps5_trigger::scale_encoded(raw.left, intensity),
        right: super::ps5_trigger::scale_encoded(raw.right, intensity),
    }
}

/// Combines hooked title trigger effects with `SetRumble` trigger levels: a
/// title effect on one trigger does not mask `SetRumble` on the other.
fn per_trigger(built: Triggers, levels: Triggers) -> Triggers {
    let pick = |own: Trigger, level: Trigger| if own[0] != 0 { own } else { level };
    Triggers {
        left: pick(built.left, levels.left),
        right: pick(built.right, levels.right),
    }
}

/// Resolves hardware trigger payloads across consecutive reports: whenever an
/// active trigger (`mode != 0 && mode != 0x05`) drops to inactive (`0`), emits
/// [`effect_off`] (`0x05`) so the DualSense motor releases cleanly.
pub(super) fn resolve_trigger_transition(sent: Triggers, wanted: Triggers) -> Triggers {
    let transition = |prev: Trigger, next: Trigger| -> Trigger {
        if next[0] != 0 {
            next
        } else if prev[0] != 0 && prev[0] != 0x05 {
            effect_off()
        } else {
            [0u8; 11]
        }
    };
    Triggers {
        left: transition(sent.left, wanted.left),
        right: transition(sent.right, wanted.right),
    }
}

/// Records the title's scalar trigger rumble levels from GameInput `SetRumble`.
pub(super) fn set_levels(left: f32, right: f32) {
    let feedback = super::Feedback::current();
    if RELEASING.load(Ordering::Acquire) || !feedback.enabled() {
        return;
    }
    let next = Triggers {
        left: vibration(left),
        right: vibration(right),
    };
    let mut levels = LEVELS.lock().unwrap_or_else(PoisonError::into_inner);
    if feedback.allows() {
        *levels = next;
    }
}

/// `VICTORY_DS_TRIGGER_RUMBLE=wall` parser.
pub(super) fn parse_wall_mode(raw: Option<&str>) -> bool {
    raw.map(str::trim)
        .is_some_and(|v| v.eq_ignore_ascii_case("wall"))
}

fn trigger_rumble_wall() -> bool {
    static WALL: LazyLock<bool> = LazyLock::new(|| {
        parse_wall_mode(std::env::var("VICTORY_DS_TRIGGER_RUMBLE").ok().as_deref())
    });
    *WALL
}

fn vibration(level: f32) -> Trigger {
    vibration_for_mode(level, trigger_rumble_wall())
}

/// Maps a scalar trigger rumble level (`0.0..=1.0`) to DualSense adaptive
/// trigger vibration (`0x26`, `28..=80` Hz), or rigid wall (`0x21`) when
/// `wall == true`. Never emits all-zones-enabled mode with `force == 0` (which
/// DualSense hardware latches as resistance level 1).
fn vibration_for_mode(level: f32, wall: bool) -> Trigger {
    if !level.is_finite() || level <= 0.0 {
        return [0u8; 11];
    }
    let clamped = level.clamp(0.0, 1.0);
    let force = (clamped * 7.0).round() as u8;
    if force == 0 {
        return [0u8; 11];
    }
    if wall {
        zone_effect(0x21, force, 0)
    } else {
        let freq = (28.0 + clamped * 52.0).round() as u8;
        zone_effect(0x26, force, freq)
    }
}

/// Last light bar colour sent by the title's target-4 effect object.
static TITLE_LIGHTBAR: Mutex<Option<[u8; 3]>> = Mutex::new(None);

/// Optional live light bar override:
/// - `None`: follow `VICTORY_DS_LIGHTBAR` env, else title
/// - `Some(None)`: explicitly `dynamic` (follow title)
/// - `Some(Some(rgb))`: fixed colour (or `off` `[0, 0, 0]`)
static LIVE_LIGHTBAR: Mutex<Option<Option<[u8; 3]>>> = Mutex::new(None);

#[cfg(windows)]
pub(super) fn set_title_lightbar(rgb: [u8; 3]) {
    *TITLE_LIGHTBAR
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(rgb);
}

/// Updates the DualSense/DS4 light bar colour live (`None` or `"dynamic"`
/// returns control to the title's live PS5 light bar effects).
pub(super) fn set_live_lightbar(spec: Option<&str>) {
    let parsed = spec.and_then(|s| {
        let s = s.trim();
        if s.is_empty() || s.eq_ignore_ascii_case("dynamic") {
            None
        } else {
            parse_lightbar_color(s)
        }
    });
    if parsed.is_none() {
        let mut title = TITLE_LIGHTBAR
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if title.is_none() {
            *title = Some(LIGHTBAR_DEFAULT);
        }
    }
    *LIVE_LIGHTBAR
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(parsed);
}

/// The light bar colour to send now (`None` = leave the pad's light bar untouched).
pub(super) fn lightbar() -> Option<[u8; 3]> {
    let live = *LIVE_LIGHTBAR
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    match live {
        Some(Some(rgb)) => Some(rgb),
        Some(None) => *TITLE_LIGHTBAR
            .lock()
            .unwrap_or_else(PoisonError::into_inner),
        None => match configured_lightbar_setting() {
            LightbarSetting::Fixed(rgb) => Some(rgb),
            LightbarSetting::Dynamic => *TITLE_LIGHTBAR
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
            LightbarSetting::Unset => {
                if triggers_enabled() {
                    *TITLE_LIGHTBAR
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                } else {
                    None
                }
            }
        },
    }
}

/// IEEE CRC-32 over multiple slices (used to sign Bluetooth HID output reports
/// with the `0xA2` output report seed).
pub(super) fn crc32(parts: &[&[u8]]) -> u32 {
    let mut crc = !0u32;
    for byte in parts.iter().flat_map(|p| p.iter()) {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

/// Builds a PlayStation HID output report carrying rumble motors (`low` = left
/// heavy motor, `high` = right light motor), DualSense adaptive-trigger
/// payloads, RGB light bar, and DualSense 5-LED player indicators.
///
/// Over Bluetooth the report is 78 bytes ending in its IEEE CRC-32 at `[74..78]`
/// (seeded with `0xA2`), then zero-padded to `length.max(78)`.
pub(super) fn output_report(
    pad: Sony,
    bluetooth: bool,
    length: usize,
    low: u16,
    high: u16,
    triggers: Triggers,
    lightbar: Option<[u8; 3]>,
    player_leds: Option<u8>,
    seq: u8,
) -> Vec<u8> {
    let (low, high) = ((low >> 8) as u8, (high >> 8) as u8);
    let min_usb = match pad {
        Sony::DualSense => 48,
        Sony::DualShock4 => 32,
    };
    let mut r = vec![0u8; if bluetooth { 78 } else { length.max(min_usb) }];
    let common = match (pad, bluetooth) {
        (Sony::DualSense, false) => {
            r[0] = 0x02;
            1
        }
        (Sony::DualSense, true) => {
            r[0] = 0x31;
            r[1] = (seq & 0x0F) << 4;
            r[2] = 0x10; // DualSense BT output tag
            3
        }
        (Sony::DualShock4, false) => {
            r[0] = 0x05;
            1
        }
        (Sony::DualShock4, true) => {
            r[0] = 0x11;
            r[1] = 0xC0; // HID report + CRC
            3
        }
    };
    r[common] = match pad {
        Sony::DualSense => 0x03, // compatible vibration + haptics select
        Sony::DualShock4 => 0x01, // motors valid
    };
    let motors = match pad {
        Sony::DualSense => common + 2,
        Sony::DualShock4 => common + 3,
    };
    r[motors] = high;
    r[motors + 1] = low;

    match pad {
        Sony::DualSense => {
            if triggers.right[0] != 0 {
                r[common] |= 0x04;
                r[common + 10..common + 21].copy_from_slice(&triggers.right);
            }
            if triggers.left[0] != 0 {
                r[common] |= 0x08;
                r[common + 21..common + 32].copy_from_slice(&triggers.left);
            }
            if let Some(leds) = player_leds
                && r.len() > common + 43
            {
                // DS_OUTPUT_VALID_FLAG1_PLAYER_INDICATOR_CONTROL_ENABLE (0x10)
                r[common + 1] |= 0x10;
                r[common + 43] = leds & 0x3F;
            }
            if let Some([red, green, blue]) = lightbar
                && r.len() > common + 46
            {
                // DS_OUTPUT_VALID_FLAG1_LIGHTBAR_CONTROL_ENABLE (0x04)
                r[common + 1] |= 0x04;
                r[common + 38] |= 0x02; // lightbar setup enable
                r[common + 41] = 0x02; // enable LEDs immediately
                r[common + 44] = red;
                r[common + 45] = green;
                r[common + 46] = blue;
            }
        }
        Sony::DualShock4 => {
            if let Some([red, green, blue]) = lightbar
                && r.len() > common + 7
            {
                // DS4_OUTPUT_VALID_FLAG0_LED (0x02)
                r[common] |= 0x02;
                r[common + 5] = red;
                r[common + 6] = green;
                r[common + 7] = blue;
            }
        }
    }

    if bluetooth {
        let crc = crc32(&[&[0xA2], &r[..74]]);
        r[74..78].copy_from_slice(&crc.to_le_bytes());
        r.resize(length.max(78), 0);
    }
    r
}

/// Convenience wrapper matching `output_report` with no player LEDs and seq 0.
#[cfg(test)]
pub(super) fn rumble_report_with_lightbar(
    pad: Sony,
    bluetooth: bool,
    length: usize,
    low: u16,
    high: u16,
    triggers: Triggers,
    lightbar: Option<[u8; 3]>,
) -> Vec<u8> {
    output_report(pad, bluetooth, length, low, high, triggers, lightbar, None, 0)
}

/// Shutdown/disconnect release report with explicit Bluetooth sequence counter.
pub(super) fn release_report_with_seq(
    pad: Sony,
    bluetooth: bool,
    length: usize,
    reset_lightbar: bool,
    reset_player_leds: bool,
    seq: u8,
) -> Vec<u8> {
    output_report(
        pad,
        bluetooth,
        length,
        0,
        0,
        Triggers {
            left: effect_off(),
            right: effect_off(),
        },
        reset_lightbar.then_some(LIGHTBAR_DEFAULT),
        reset_player_leds.then_some(PLAYER_LED_IMMEDIATE),
        seq,
    )
}

/// Shutdown/disconnect release report: stops both motors, explicitly releases
/// both DualSense adaptive triggers (`0x05`), optionally resets the light bar
/// to [`LIGHTBAR_DEFAULT`], and optionally clears player indicator LEDs.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn release_report(
    pad: Sony,
    bluetooth: bool,
    length: usize,
    reset_lightbar: bool,
    reset_player_leds: bool,
) -> Vec<u8> {
    release_report_with_seq(pad, bluetooth, length, reset_lightbar, reset_player_leds, 0)
}

/// Byte offsets of `(sticks, triggers, buttons)` inside a Sony HID input report.
fn report_offsets(pad: Sony, report_id: u8, bluetooth: bool) -> Option<(usize, usize, usize)> {
    match (pad, report_id, bluetooth) {
        (Sony::DualSense, 0x01, false) => Some((1, 5, 8)),
        (Sony::DualSense, 0x31, true) => Some((2, 6, 9)),
        (Sony::DualSense, 0x01, true) => Some((1, 8, 5)),
        (Sony::DualShock4, 0x01, _) => Some((1, 8, 5)),
        (Sony::DualShock4, 0x11, _) => Some((3, 10, 7)),
        _ => None,
    }
}

/// Extracts raw `(create_or_share_held, touchpad_click_held)` bits from a Sony
/// HID input report for split-click touchpad handling.
#[cfg(any(windows, test))]
pub(super) fn raw_clicks(pad: Sony, report: &[u8], bluetooth: bool) -> (bool, bool) {
    let Some(&report_id) = report.first() else {
        return (false, false);
    };
    let Some((_, _, buttons)) = report_offsets(pad, report_id, bluetooth) else {
        return (false, false);
    };
    if report.len() < buttons + 3 {
        return (false, false);
    }
    let bytes = &report[buttons..buttons + 3];
    (bytes[1] & 0x10 != 0, bytes[2] & 0x02 != 0)
}

/// Applies a split-click right-half override (`VIEW` -> `MENU`) while keeping
/// `VIEW` set if Create/Share is held simultaneously.
#[cfg(any(windows, test))]
pub(super) fn apply_split_click(state: &mut PadState, create_held: bool) {
    if !create_held {
        state.buttons &= !VIEW;
    }
    state.buttons |= MENU;
}

/// Identifies a PlayStation controller from its Windows HID device path
/// (`vid_054c&pid_0ce6` on USB, `vid&0002054c_pid&0ce6` on Bluetooth).
pub(super) fn in_path(path: &str) -> Option<Sony> {
    let path = path.to_ascii_lowercase();
    let hex = |key: &str| -> Option<u16> {
        let at = path.find(key)? + key.len();
        u16::from_str_radix(path.get(at..at + 4)?, 16).ok()
    };
    let vendor = hex("vid_").or_else(|| hex("vid&0002"))?;
    let product = hex("pid_").or_else(|| hex("pid&"))?;
    Sony::of(vendor, product)
}

/// Lists all present Windows HID device interface paths (without opening devices).
#[cfg(windows)]
pub(super) fn hid_paths() -> Vec<Vec<u16>> {
    use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
        DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, SP_DEVICE_INTERFACE_DATA,
        SP_DEVICE_INTERFACE_DETAIL_DATA_W, SetupDiDestroyDeviceInfoList,
        SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailW,
    };
    use windows_sys::Win32::Devices::HumanInterfaceDevice::HidD_GetHidGuid;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;

    let mut paths = Vec::new();
    // SAFETY: plain SetupAPI queries into owned buffers; info list destroyed before returning.
    unsafe {
        let mut guid = std::mem::zeroed();
        HidD_GetHidGuid(&mut guid);
        let set = SetupDiGetClassDevsW(
            &guid,
            std::ptr::null(),
            std::ptr::null_mut(),
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        );
        if set == INVALID_HANDLE_VALUE as isize {
            return paths;
        }
        for index in 0.. {
            let mut interface = SP_DEVICE_INTERFACE_DATA {
                cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
                ..std::mem::zeroed()
            };
            if SetupDiEnumDeviceInterfaces(set, std::ptr::null(), &guid, index, &mut interface) == 0
            {
                break;
            }
            let mut size = 0;
            SetupDiGetDeviceInterfaceDetailW(
                set,
                &interface,
                std::ptr::null_mut(),
                0,
                &mut size,
                std::ptr::null_mut(),
            );
            if size == 0 {
                continue;
            }
            let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
            let detail = buffer
                .as_mut_ptr()
                .cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
            (*detail).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
            if SetupDiGetDeviceInterfaceDetailW(
                set,
                &interface,
                detail,
                size,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            ) == 0
            {
                continue;
            }
            let start = std::ptr::addr_of!((*detail).DevicePath).cast::<u16>();
            let room = (size as usize
                - std::mem::offset_of!(SP_DEVICE_INTERFACE_DETAIL_DATA_W, DevicePath))
                / 2;
            let wide = std::slice::from_raw_parts(start, room);
            let end = wide.iter().position(|&c| c == 0).unwrap_or(room);
            paths.push(wide[..end].to_vec());
        }
        SetupDiDestroyDeviceInfoList(set);
    }
    paths
}

/// Whether a PlayStation pad (DualSense, DualSense Edge, or DualShock 4) is
/// currently present on HID (checked by device path without opening handles).
#[cfg(windows)]
pub(super) fn present() -> bool {
    hid_pads_enabled()
        && hid_paths()
            .iter()
            .any(|path| in_path(&String::from_utf16_lossy(path)).is_some())
}

#[cfg(not(windows))]
pub(super) fn present() -> bool {
    false
}

/// Whether PlayStation capacitive touchpad world-map navigation should install
/// the `mapmouse` camera hooks even without `VICTORY_MAP_MOUSE`.
pub(super) fn touchpad_map_enabled() -> bool {
    #[cfg(windows)]
    {
        hid_pads_enabled() && super::touchpad::mode().map_enabled()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static STATE_LOCK: Mutex<()> = Mutex::new(());

    struct StateReset;
    impl Drop for StateReset {
        fn drop(&mut self) {
            TEST_TRIGGER_OVERRIDE.store(0xFF, Ordering::Release);
            LIVE_TRIGGER_INTENSITY.store(0xFF, Ordering::Release);
            RELEASING.store(false, Ordering::Release);
            CONNECTED_NOW.store(false, Ordering::Release);
            *LIVE_LIGHTBAR.lock().unwrap_or_else(PoisonError::into_inner) = None;
            *LIVE_PLAYER_LEDS
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = None;
            register_loader_hooks(DualSenseLoaderHooks::default());
            LAST_PAD_OBJECT.store(0, Ordering::Release);
            clear_effects();
        }
    }

    #[test]
    fn env_parsers_are_strictly_opt_in_and_trim_whitespace() {
        // Default when unset / empty / invalid is strictly Off.
        assert_eq!(parse_trigger_setting(None), TriggerSetting::Off);
        assert_eq!(parse_trigger_setting(Some("")), TriggerSetting::Off);
        assert_eq!(parse_trigger_setting(Some("   ")), TriggerSetting::Off);
        assert_eq!(parse_trigger_setting(Some("0")), TriggerSetting::Off);
        assert_eq!(parse_trigger_setting(Some("0 ")), TriggerSetting::Off);
        assert_eq!(parse_trigger_setting(Some(" off ")), TriggerSetting::Off);
        assert_eq!(parse_trigger_setting(Some("FALSE")), TriggerSetting::Off);
        assert_eq!(parse_trigger_setting(Some("auto")), TriggerSetting::Auto);
        assert_eq!(parse_trigger_setting(Some(" AUTO ")), TriggerSetting::Auto);
        assert_eq!(parse_trigger_setting(Some("1 ")), TriggerSetting::ForceOn);
        assert_eq!(
            parse_trigger_setting(Some(" true ")),
            TriggerSetting::ForceOn
        );
        assert_eq!(parse_trigger_setting(Some("2 ")), TriggerSetting::Test);
        assert_eq!(parse_trigger_setting(Some(" 3 ")), TriggerSetting::Demo);

        assert_eq!(parse_lightbar_setting(None), LightbarSetting::Unset);
        assert_eq!(parse_lightbar_setting(Some("")), LightbarSetting::Unset);
        assert_eq!(
            parse_lightbar_setting(Some(" dynamic ")),
            LightbarSetting::Dynamic
        );
        assert_eq!(
            parse_lightbar_setting(Some("off")),
            LightbarSetting::Fixed([0, 0, 0])
        );
        assert_eq!(
            parse_lightbar_setting(Some("blue")),
            LightbarSetting::Fixed(LIGHTBAR_DEFAULT)
        );
        assert_eq!(
            parse_lightbar_setting(Some("#FF0080")),
            LightbarSetting::Fixed([0xFF, 0x00, 0x80])
        );
        assert_eq!(
            parse_lightbar_setting(Some("red ")),
            LightbarSetting::Fixed(title_presets::LIGHTBAR_RED)
        );
        assert_eq!(
            parse_lightbar_setting(Some("invalid")),
            LightbarSetting::Unset
        );

        assert_eq!(parse_player_leds(None), PlayerLeds::Off);
        assert_eq!(parse_player_leds(Some("0")), PlayerLeds::Off);
        assert_eq!(parse_player_leds(Some("auto")), PlayerLeds::Auto);
        assert_eq!(parse_player_leds(Some("1")), PlayerLeds::Auto);
        assert_eq!(
            parse_player_leds(Some("p1")),
            PlayerLeds::Mask(0x04 | PLAYER_LED_IMMEDIATE)
        );
        assert_eq!(
            parse_player_leds(Some("p4")),
            PlayerLeds::Mask(0x1B | PLAYER_LED_IMMEDIATE)
        );
        assert_eq!(parse_player_leds(Some("0x1F")), PlayerLeds::Mask(0x1F));
        assert_eq!(parse_player_leds(Some("mask:2A")), PlayerLeds::Mask(0x2A));

        assert!(parse_flag(Some("1")));
        assert!(parse_flag(Some(" true ")));
        assert!(!parse_flag(Some("0 ")));
        assert!(!parse_flag(None));

        assert!(parse_wall_mode(Some("wall")));
        assert!(parse_wall_mode(Some(" WALL ")));
        assert!(!parse_wall_mode(Some("0")));
        assert!(!parse_wall_mode(None));
    }

    #[test]
    fn dualsense_and_ds4_output_reports_serialize_triggers_lightbar_leds_and_crc() {
        // DualSense USB with motors, both triggers, light bar, and player LEDs.
        let tr = Triggers {
            right: [0x25, 0x44, 0x00, 0x07, 0, 0, 0, 0, 0, 0, 0],
            left: [0x21, 0xFF, 0x03, 1, 2, 3, 4, 0, 0, 0, 0],
        };
        let usb = output_report(
            Sony::DualSense,
            false,
            48,
            0xFF00,
            0x8000,
            tr,
            Some(title_presets::LIGHTBAR_MAGENTA),
            Some(player_led_mask(0) | PLAYER_LED_IMMEDIATE),
            0,
        );
        assert_eq!(usb.len(), 48);
        assert_eq!(usb[0], 0x02);
        assert_eq!(usb[1], 0x03 | 0x04 | 0x08); // motors + R2 + L2
        assert_eq!(usb[2], 0x04 | 0x10); // lightbar + player LEDs
        assert_eq!((usb[3], usb[4]), (0x80, 0xFF)); // right, left motors
        assert_eq!(&usb[11..22], &tr.right);
        assert_eq!(&usb[22..33], &tr.left);
        assert_eq!(usb[39] & 0x02, 0x02); // lightbar setup flag
        assert_eq!(usb[42], 0x02); // immediate LED enable
        assert_eq!(usb[44], 0x24); // player 1 center LED + immediate
        assert_eq!(&usb[45..48], &[0xF3, 0x30, 0xD9]);

        // DualSense Bluetooth: header shifted by 2 bytes (common=3), seq nibble, CRC-32 at [74..78].
        let bt = output_report(
            Sony::DualSense,
            true,
            547,
            0x4000,
            0x2000,
            tr,
            Some(title_presets::LIGHTBAR_RED),
            Some(player_led_mask(1) | PLAYER_LED_IMMEDIATE),
            5,
        );
        assert_eq!(bt.len(), 547);
        assert_eq!(&bt[..5], &[0x31, 0x50, 0x10, 0x03 | 0x04 | 0x08, 0x04 | 0x10]);
        assert_eq!((bt[5], bt[6]), (0x20, 0x40));
        assert_eq!(&bt[13..24], &tr.right);
        assert_eq!(&bt[24..35], &tr.left);
        assert_eq!(bt[46], 0x2A); // player 2 LEDs + immediate
        assert_eq!(&bt[47..50], &[0xFF, 0x00, 0x00]);
        let crc = crc32(&[&[0xA2], &bt[..74]]);
        assert_eq!(&bt[74..78], &crc.to_le_bytes());
        assert!(bt[78..].iter().all(|&b| b == 0));

        // DualShock 4 USB & BT: motors + RGB lightbar, no adaptive triggers.
        let ds4_usb = rumble_report_with_lightbar(
            Sony::DualShock4,
            false,
            32,
            0x8000,
            0x4000,
            tr,
            Some(title_presets::LIGHTBAR_AMBER),
        );
        assert_eq!(ds4_usb[0], 0x05);
        assert_eq!(ds4_usb[1], 0x03); // motors + LED
        assert_eq!((ds4_usb[4], ds4_usb[5]), (0x40, 0x80));
        assert_eq!(&ds4_usb[6..9], &title_presets::LIGHTBAR_AMBER);

        let ds4_bt = rumble_report_with_lightbar(
            Sony::DualShock4,
            true,
            547,
            0x2000,
            0x1000,
            Triggers::default(),
            Some(title_presets::LIGHTBAR_WHITE),
        );
        assert_eq!(&ds4_bt[..4], &[0x11, 0xC0, 0x00, 0x03]);
        assert_eq!((ds4_bt[6], ds4_bt[7]), (0x10, 0x20));
        assert_eq!(&ds4_bt[8..11], &title_presets::LIGHTBAR_WHITE);
        let crc = crc32(&[&[0xA2], &ds4_bt[..74]]);
        assert_eq!(&ds4_bt[74..78], &crc.to_le_bytes());
    }

    #[test]
    fn exit_release_report_clears_triggers_motors_and_optional_leds() {
        let usb = release_report(Sony::DualSense, false, 48, false, false);
        assert_eq!(usb[0], 0x02);
        assert_eq!(usb[1], 0x03 | 0x04 | 0x08);
        assert_eq!(usb[2], 0);
        assert_eq!((usb[3], usb[4]), (0, 0));
        assert_eq!(&usb[11..22], &effect_off());
        assert_eq!(&usb[22..33], &effect_off());

        let bt = release_report(Sony::DualSense, true, 547, true, true);
        assert_eq!(bt[0], 0x31);
        assert_eq!(bt[3], 0x03 | 0x04 | 0x08);
        assert_eq!(bt[4], 0x04 | 0x10);
        assert_eq!(bt[46], PLAYER_LED_IMMEDIATE);
        assert_eq!(&bt[47..50], &LIGHTBAR_DEFAULT);
        assert_eq!(&bt[13..24], &effect_off());
        assert_eq!(&bt[24..35], &effect_off());
        let crc = crc32(&[&[0xA2], &bt[..74]]);
        assert_eq!(&bt[74..78], &crc.to_le_bytes());

        let ds4 = release_report(Sony::DualShock4, false, 32, true, false);
        assert_eq!(ds4[1], 0x03);
        assert_eq!((ds4[4], ds4[5]), (0, 0));
        assert_eq!(&ds4[6..9], &LIGHTBAR_DEFAULT);
    }

    #[test]
    fn trigger_transitions_and_vibration_avoid_zero_force_latch() {
        let vib = vibration_for_mode(1.0, false);
        assert_eq!(vib[0], 0x26);
        assert_eq!(&vib[1..3], &[0xFF, 0x03]);
        assert_eq!(&vib[3..7], &[0xFF, 0xFF, 0xFF, 0x3F]);
        assert_eq!(vib[9], 80);

        let wall = vibration_for_mode(1.0, true);
        assert_eq!(wall[0], 0x21);
        assert_eq!(wall[9], 0);

        // Zero or sub-threshold rumble (rounds to force 0) must stay inactive.
        assert_eq!(vibration_for_mode(0.0, false), [0; 11]);
        assert_eq!(vibration_for_mode(0.05, false), [0; 11]);
        assert_eq!(vibration_for_mode(0.05, true), [0; 11]);
        assert_eq!(vibration_for_mode(f32::NAN, false), [0; 11]);

        let active = Triggers {
            left: vib,
            right: [0; 11],
        };
        let released = resolve_trigger_transition(active, Triggers::default());
        assert_eq!(released.left, effect_off());
        assert_eq!(released.right, [0; 11]);
        // Already released (`0x05`) -> no repeated release needed.
        assert_eq!(
            resolve_trigger_transition(released, Triggers::default()),
            Triggers::default()
        );
    }

    #[test]
    fn per_trigger_merges_title_effects_with_rumble_levels_independently() {
        let weapon = super::super::ps5_trigger::encode(super::super::ps5_trigger::Trigger::Weapon {
            start: 2,
            end: 6,
            strength: 8,
        });
        let level = vibration_for_mode(0.6, false);
        let built = Triggers {
            left: [0; 11],
            right: weapon,
        };
        let levels = Triggers {
            left: level,
            right: level,
        };
        assert_eq!(
            per_trigger(built, levels),
            Triggers {
                left: level,
                right: weapon
            }
        );
        assert_eq!(per_trigger(Triggers::default(), levels), levels);
        assert_eq!(per_trigger(built, Triggers::default()), built);
    }

    #[test]
    fn title_presets_encode_10_zone_curves() {
        let brake = title_presets::resistance(title_presets::VEH_BRAKE_HEAVY);
        assert_eq!(brake[0], 0x21);
        // Zones 0..=2 disabled (0), zones 3..=9 active -> 0b11_1111_1000 = 0x03F8.
        assert_eq!(&brake[1..3], &[0xF8, 0x03]);

        let rifle = title_presets::resistance(title_presets::RIFLE_SHOTGUN_SNIPER);
        assert_eq!(rifle[0], 0x21);
        assert_eq!(&rifle[1..3], &[0xFF, 0x03]);
        let packed = u32::from_le_bytes(rifle[3..7].try_into().unwrap());
        assert_eq!((packed >> (3 * 7)) & 7, 1); // zone 7 strength 2 -> encoded 1
        assert_eq!((packed >> (3 * 6)) & 7, 0); // zone 6 strength 1 -> encoded 0
    }

    #[test]
    fn device_paths_and_vid_pid_classify_sony_controllers() {
        assert_eq!(Sony::of(0x054C, 0x0CE6), Some(Sony::DualSense));
        assert_eq!(Sony::of(0x054C, 0x0DF2), Some(Sony::DualSense));
        assert_eq!(Sony::of(0x054C, 0x05C4), Some(Sony::DualShock4));
        assert_eq!(Sony::of(0x054C, 0x09CC), Some(Sony::DualShock4));
        assert_eq!(Sony::of(0x054C, 0x0BA0), Some(Sony::DualShock4));
        assert_eq!(Sony::of(0x054C, 0x0268), None); // DualShock 3
        assert_eq!(Sony::of(0x045E, 0x0B12), None); // Xbox

        let usb = r"\\?\HID#VID_054C&PID_0CE6&MI_03#8&1a2b3c&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        let bt = r"\\?\hid#{00001124-0000-1000-8000-00805f9b34fb}_vid&0002054c_pid&0ce6#9&2b3c4d&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        let edge = r"\\?\HID#VID_054C&PID_0DF2#7&aa&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        let ds4 = r"\\?\HID#VID_054C&PID_09CC#7&bb&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        let xbox = r"\\?\HID#VID_045E&PID_0B13&IG_00#7&cc&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        assert_eq!(in_path(usb), Some(Sony::DualSense));
        assert_eq!(in_path(bt), Some(Sony::DualSense));
        assert_eq!(in_path(edge), Some(Sony::DualSense));
        assert_eq!(in_path(ds4), Some(Sony::DualShock4));
        assert_eq!(in_path(xbox), None);
        assert_eq!(in_path("no ids"), None);
    }

    #[test]
    fn split_click_preserves_create_view_bit_when_both_held() {
        let mut only_touchpad = PadState {
            buttons: VIEW,
            ..Default::default()
        };
        apply_split_click(&mut only_touchpad, false);
        assert_eq!(only_touchpad.buttons, MENU);

        let mut with_create = PadState {
            buttons: VIEW,
            ..Default::default()
        };
        apply_split_click(&mut with_create, true);
        assert_eq!(with_create.buttons, VIEW | MENU);

        // Verify raw_clicks extraction across USB and Bluetooth layouts.
        let mut ds_usb = [0u8; 64];
        ds_usb[0] = 0x01;
        ds_usb[9] = 0x10; // Create
        ds_usb[10] = 0x02; // Touchpad click
        assert_eq!(raw_clicks(Sony::DualSense, &ds_usb, false), (true, true));

        let mut ds_bt = [0u8; 78];
        ds_bt[0] = 0x31;
        ds_bt[11] = 0x02; // Touchpad click only
        assert_eq!(raw_clicks(Sony::DualSense, &ds_bt, true), (false, true));

        let mut ds4_usb = [0u8; 64];
        ds4_usb[0] = 0x01;
        ds4_usb[6] = 0x10; // Share
        assert_eq!(raw_clicks(Sony::DualShock4, &ds4_usb, false), (true, false));

        let mut ds4_bt = [0u8; 78];
        ds4_bt[0] = 0x11;
        ds4_bt[8] = 0x10; // Share
        ds4_bt[9] = 0x02; // Touchpad click
        assert_eq!(raw_clicks(Sony::DualShock4, &ds4_bt, true), (true, true));
    }

    #[test]
    fn live_intensity_lightbar_leds_and_wave2_callbacks_work_end_to_end() {
        let _guard = STATE_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let _reset = StateReset;

        static RUMBLE_ACTIVE: AtomicBool = AtomicBool::new(false);
        static NOTCH_ACTIVE: AtomicBool = AtomicBool::new(false);
        static NOTCH_PAD: AtomicUsize = AtomicUsize::new(0);
        fn on_rumble(on: bool) {
            RUMBLE_ACTIVE.store(on, Ordering::SeqCst);
        }
        fn on_notch(on: bool) {
            NOTCH_ACTIVE.store(on, Ordering::SeqCst);
        }
        fn on_pad(pad: usize) {
            NOTCH_PAD.store(pad, Ordering::SeqCst);
        }

        RUMBLE_ACTIVE.store(false, Ordering::SeqCst);
        NOTCH_ACTIVE.store(false, Ordering::SeqCst);
        NOTCH_PAD.store(0, Ordering::SeqCst);

        register_loader_hooks(DualSenseLoaderHooks {
            set_ps5_rumble_active: Some(on_rumble),
            set_vehicle_notch_active: Some(on_notch),
            set_vehicle_notch_pad: Some(on_pad),
        });
        assert!(!RUMBLE_ACTIVE.load(Ordering::SeqCst));
        assert!(!NOTCH_ACTIVE.load(Ordering::SeqCst));

        // Simulate `VICTORY_DS_TRIGGERS=auto` + pad connect.
        TEST_TRIGGER_OVERRIDE.store(TriggerSetting::Auto as u8, Ordering::Release);
        CONNECTED_NOW.store(true, Ordering::Release);
        sync_active_hooks();
        assert!(RUMBLE_ACTIVE.load(Ordering::SeqCst));
        assert!(NOTCH_ACTIVE.load(Ordering::SeqCst));

        notify_pad_object(0x1234_5678);
        assert_eq!(NOTCH_PAD.load(Ordering::SeqCst), 0x1234_5678);
        assert_eq!(last_pad_object(), 0x1234_5678);

        let weapon = super::super::ps5_trigger::encode(super::super::ps5_trigger::Trigger::Weapon {
            start: 2,
            end: 6,
            strength: 8,
        });
        *HOOKED.lock().unwrap_or_else(PoisonError::into_inner) = Triggers {
            left: [0; 11],
            right: weapon,
        };
        set_live_trigger_intensity("strong");
        assert_eq!(triggers().right[3], 7);
        set_live_trigger_intensity("medium");
        assert_eq!(triggers().right[3], 4);
        set_live_trigger_intensity("weak");
        assert_eq!(triggers().right[3], 2);
        set_live_trigger_intensity("off");
        assert_eq!(triggers(), Triggers::default());
        set_live_trigger_intensity("strong");
        assert_eq!(triggers().right, weapon);

        // Live light bar & player LEDs.
        set_live_lightbar(Some("magenta"));
        assert_eq!(lightbar(), Some(title_presets::LIGHTBAR_MAGENTA));
        set_live_lightbar(Some("dynamic"));
        assert_eq!(lightbar(), Some(LIGHTBAR_DEFAULT));

        set_live_player_leds(Some("auto"));
        assert_eq!(player_leds_for_slot(Some(0)), Some(0x24));
        assert_eq!(player_leds_for_slot(Some(2)), Some(0x35));
        set_live_player_leds(Some("off"));
        assert_eq!(player_leds_for_slot(Some(0)), None);

        // Begin release clears effects and deactivates Wave 2 callbacks.
        begin_release();
        assert!(!RUMBLE_ACTIVE.load(Ordering::SeqCst));
        assert!(!NOTCH_ACTIVE.load(Ordering::SeqCst));
        assert_eq!(triggers(), Triggers::default());
        // Late `set_levels` during release must stay dropped.
        set_levels(1.0, 1.0);
        assert_eq!(triggers(), Triggers::default());
    }

    #[test]
    fn hid_pads_mode_parses_off_auto_and_both() {
        assert_eq!(parse_hid_pads_mode(None), HidPadsMode::Auto);
        assert_eq!(parse_hid_pads_mode(Some("1")), HidPadsMode::Auto);
        assert_eq!(parse_hid_pads_mode(Some("auto")), HidPadsMode::Auto);
        assert_eq!(parse_hid_pads_mode(Some("0")), HidPadsMode::Off);
        assert_eq!(parse_hid_pads_mode(Some("off")), HidPadsMode::Off);
        assert_eq!(parse_hid_pads_mode(Some("both")), HidPadsMode::Both);
        assert_eq!(parse_hid_pads_mode(Some("FORCE")), HidPadsMode::Both);
    }
}
