//! Vehicle controls for mouse and keyboard, build 1.0.2.1 only (RVAs from the
//! preferred base `0x140000000`; the image's BLAKE3 hash is checked, and the
//! bytes of the one call hooked). Everything is off by default: the title then
//! behaves as before.
//!
//! - Keyboard driving (`VICTORY_KEYBOARD_DRIVING=1`): in the driver's seat of a
//!   car, boat or bike (not an aircraft), the move up / down keys (W / S) are
//!   the right / left triggers (gas / brake), Shift / Ctrl lean (left stick up /
//!   down), and the mouse's left button is the right shoulder.
//!   `gameinput` applies it; [`seat`] tells it where the player sits.
//! - No vehicle camera auto-center (`VICTORY_VEHICLE_AUTO_CENTER=off`, or
//!   `auto`): the call to the follow camera's auto-center update is hooked;
//!   while the player is in a vehicle the camera is held where the player left
//!   it, its springs at rest. `auto` holds it free for 1.5 s after mouse motion.
//!   F8 cycles the mode while the hook is in.
//! - Weapon read (for `VICTORY_LMB_MELEE` and `VICTORY_ADS_SENS` in
//!   `gameinput` / `mousehook`): the equipped weapon hash.
//!
//! Not ported: the pilot-seat flight keys (`flight_*` bindings) and the map
//! check in [`in_play`] (we have no map-mouse hook).
//!
//! Ported (reduced) from Darner via larp-main (`vehicle.rs`, GPL-3.0,
//! TrustNo1; the same upstream as `crate::mousehook`): the seat read from the
//! title's entity / component state, and the auto-center bypass.

use std::cell::RefCell;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

use victory_loader::callhook::{self, Regs};

/// The first 16 hex digits of build 1.0.2.1's BLAKE3 hash.
const BUILD_1_0_2_1: &str = "b99f876b74d4a77f";

const UI_FRONTEND_ACTIVE: usize = 0x0984_8c01;
const USER_PAUSE: usize = 0x0abb_e2e0;
const MENU_PAUSE: usize = 0x0abb_e2e1;
const SYS_PAUSE: usize = 0x0744_6278;
const LOCAL_PLAYER: usize = 0x0ab5_6e38;

/// The follow camera's call to its auto-center update
/// (`0x1407c5ee1: call 0x140b69900`).
const AUTO_CENTER_CALL_SITE: usize = 0x007c_5ee1;
const AUTO_CENTER_UPDATE: usize = 0x00b6_9900;
/// `camInterface` camera director globals (`0x145715680`, `0x144e747b0`, `0x1450ea1c0`):
/// - `CAM_GAMEPLAY_DIRECTOR` (`0x099f_ece8`): `camGameplayDirector` (`0x3e9ed27f`)
/// - `CAM_CINEMATIC_DIRECTOR` (`0x098c_1470`): `camCinematicDirector` (`0xd9b9a56e`)
/// - `CAM_CINEMATIC_ALT_DIRECTOR` (`0x098c_1478`): secondary cinematic director (`0xfe7349f3`)
/// - `CAM_DOMINANT_DIRECTOR` (`0x098c_14e8`): `camInterface::ms_DominantRenderedDirector`
const CAM_GAMEPLAY_DIRECTOR: usize = 0x099f_ece8;
const CAM_CINEMATIC_DIRECTOR: usize = 0x098c_1470;
const CAM_CINEMATIC_ALT_DIRECTOR: usize = 0x098c_1478;
const CAM_DOMINANT_DIRECTOR: usize = 0x098c_14e8;
/// `camBaseDirector::m_RenderState` (`0=rendering, 1=in, 2=out, 3=not rendering`; `0x1401a1f1c`, `0x1420096c3`).
const CAM_DIR_RENDER_STATE_OFF: u64 = 0x258;
const CAM_DIR_PAUSED_OFF: u64 = 0x25e;
/// In `auto` mode, hold the vehicle camera free for 1.5 s after mouse motion,
/// then let the title smoothly auto-center behind the vehicle.
const AUTO_CENTER_IDLE_DELAY_US: u64 = 1_500_000;

const ENTITY_TYPE_VEHICLE: u8 = 2;
const ENTITY_TYPE_PED: u8 = 3;
const INVALID_HANDLE_IDX: u32 = 0x0001_ffff;
/// The vehicle's model info (`[veh + 0x20]`): `(u8 [+0x99] & 7) == 5` is a
/// vehicle's; `u32 [+0x1dc]` is `eVehicleType` (`0=car, 1=plane, 2=quad,
/// 5=heli, 6=blimp, 7=bike, 8=bicycle, 9..=11=boat, 12..=13=train`).
const MODEL_TYPE_MASK: u8 = 0x07;
const MODEL_TYPE_VEHICLE: u8 = 5;
const VEH_MODEL_TYPE_OFF: u64 = 0x1dc;
const VEH_TYPE_AIRCRAFT_MASK: u32 = 0x62;
const VEH_TYPE_BOAT_MASK: u32 = 0x0e00;
/// The peds' component table: stride (u32), map (*u16), pools.
const PED_COMP_STRIDE: usize = 0x0abb_eecc;
const PED_COMP_MAP: usize = 0x0abb_eed8;
const PED_COMP_POOLS: usize = 0x0abb_eee8;
const PED_COMP_VEH_ALT: usize = 0x46;
const PED_COMP_VEHICLE: usize = 0x47;
const PED_COMP_WEAPON: usize = 0x4b;
const PED_WEAPON_HASH_OFF: u64 = 0x1714;
const WEAPON_UNARMED_HASH: u32 = 0xa271_9263;
const PED_IN_VEHICLE_BIT: u32 = 0x20;
/// The ped pool, and the entity pools' ped entry.
const PED_POOL: usize = 0x0abb_6918;
const ENTITY_POOL_PED: usize = 0x0abb_e7d8;
/// The per-entity-type component registry; `+0x77` the seat component's slot.
const GLOBAL_COMP_REGISTRY: usize = 0x0abb_f3b0;
const GLOBAL_COMP_REG_STRIDE: usize = 0x238;
const VEH_SEAT_COMP_SLOT_OFF: usize = 0x77;
/// Vehicle ECS component table & tag manager (VODKA / LarpCity, GPL-3.0-or-later):
/// checks `joaat("wheelchair")` (`0xb9c8_d333`) in component `0x0d` (`+0x680` bitset)
/// so wheelchairs stay on on-foot LT/RT aim & shoot controls.
const VEH_COMP_STRIDE: usize = 0x0abb_dfe4;
const VEH_COMP_MAP: usize = 0x0abb_dff0;
const VEH_COMP_POOLS: usize = 0x0abb_e000;
const VEH_COMP_TAGS: usize = 0x0d;
const VEH_TAGS_BITSET_OFF: u64 = 0x680;
const VEH_TAG_MGR: usize = 0x0856_6280;
const VEH_TAG_WHEELCHAIR: u32 = 0xb9c8_d333;

/// The image, once it is known to be build 1.0.2.1 and a feature is on (0: off).
static BASE: AtomicUsize = AtomicUsize::new(0);
static AC_AFTER: AtomicUsize = AtomicUsize::new(0);
static AC_HOOKED: AtomicBool = AtomicBool::new(false);
static KEYBOARD_DRIVING: AtomicBool = AtomicBool::new(false);
static AUTO_CENTER_MODE: AtomicU8 = AtomicU8::new(AutoCenterMode::On as u8);
static LAST_MOUSE_MOVE_US: AtomicU64 = AtomicU64::new(0);
static START: LazyLock<Instant> = LazyLock::new(Instant::now);

/// The vehicle camera's auto-center behaviour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoCenterMode {
    /// The title's own: the camera swings behind the vehicle.
    On,
    /// Held free for 1.5 s after mouse motion, then the title's own.
    Auto,
    /// Never: the camera stays where the player left it.
    Off,
}

impl AutoCenterMode {
    pub fn as_str(self) -> &'static str {
        match self {
            AutoCenterMode::On => "on",
            AutoCenterMode::Auto => "auto",
            AutoCenterMode::Off => "off",
        }
    }

    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => AutoCenterMode::Auto,
            2 => AutoCenterMode::Off,
            _ => AutoCenterMode::On,
        }
    }

    /// `on`, `auto` or `off` (`1`/`0` and `true`/`false` also read as on/off).
    pub fn parse(v: &str) -> Option<Self> {
        match v.trim().to_ascii_lowercase().as_str() {
            "on" | "1" | "true" => Some(AutoCenterMode::On),
            "auto" => Some(AutoCenterMode::Auto),
            "off" | "0" | "false" => Some(AutoCenterMode::Off),
            _ => None,
        }
    }
}

fn now_us() -> u64 {
    START.elapsed().as_micros() as u64 + 1
}

/// Records live mouse motion for `VICTORY_VEHICLE_AUTO_CENTER=auto` (1.5 s hold).
pub fn note_mouse_motion() {
    if AC_HOOKED.load(Ordering::Relaxed)
        && AUTO_CENTER_MODE.load(Ordering::Relaxed) == AutoCenterMode::Auto as u8
    {
        LAST_MOUSE_MOVE_US.store(now_us(), Ordering::Relaxed);
    }
}

/// Whether the vehicle camera auto-center call hook is installed (F8 cycles).
pub fn auto_center_hook_active() -> bool {
    AC_HOOKED.load(Ordering::Relaxed)
}

fn should_bypass_auto_center_at(mode: AutoCenterMode, last_move_us: u64, now: u64) -> bool {
    match mode {
        AutoCenterMode::Off => true,
        AutoCenterMode::On => false,
        AutoCenterMode::Auto => {
            last_move_us != 0 && now.saturating_sub(last_move_us) < AUTO_CENTER_IDLE_DELAY_US
        }
    }
}

fn should_bypass_auto_center() -> bool {
    let mode = AutoCenterMode::from_u8(AUTO_CENTER_MODE.load(Ordering::Relaxed));
    should_bypass_auto_center_at(mode, LAST_MOUSE_MOVE_US.load(Ordering::Relaxed), now_us())
}

/// Updates the live vehicle camera auto-center mode.
pub fn set_auto_center_mode(mode: AutoCenterMode) {
    AUTO_CENTER_MODE.store(mode as u8, Ordering::Release);
}

/// Cycles vehicle camera auto-center mode live (F8: `auto -> off -> on -> auto`).
pub fn cycle_auto_center() -> AutoCenterMode {
    let mut cur = AUTO_CENTER_MODE.load(Ordering::Acquire);
    let next = loop {
        let next_mode = match AutoCenterMode::from_u8(cur) {
            AutoCenterMode::Auto => AutoCenterMode::Off,
            AutoCenterMode::Off => AutoCenterMode::On,
            AutoCenterMode::On => AutoCenterMode::Auto,
        };
        match AUTO_CENTER_MODE.compare_exchange_weak(
            cur,
            next_mode as u8,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => break next_mode,
            Err(observed) => cur = observed,
        }
    };
    tracing::info!(
        mode = next.as_str(),
        "vehicle controls: camera auto-center cycled (F8)"
    );
    next
}

thread_local! {
    /// Auto-center updates under way on this thread, bypassed:
    /// `(real_ret, auto_center, heading, pitch)`.
    static AC_CALLS: RefCell<Vec<(u64, u64, f32, f32)>> = const { RefCell::new(Vec::new()) };
}

/// Where the local player sits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Seat {
    #[default]
    None,
    Driver,
    BoatDriver,
    AircraftPilot,
    Passenger,
}

fn ptr_ok(at: u64) -> bool {
    at >= 0x1_0000 && (at >> 47) == 0 && (at & 3) == 0
}

fn ptr_ok_u16(at: u64) -> bool {
    at >= 0x1_0000 && (at >> 47) == 0 && (at & 1) == 0
}

#[inline]
unsafe fn read_val<T: crate::memcheck::Plain>(at: usize) -> Option<T> {
    // SAFETY: forwarded to `memcheck::read` by caller's title-memory contract.
    unsafe { crate::memcheck::read::<T>(at) }
}

#[inline]
unsafe fn write_val<T: crate::memcheck::Plain>(at: usize, value: T) -> bool {
    // SAFETY: forwarded to `memcheck::write` by caller's title-memory contract.
    unsafe { crate::memcheck::write::<T>(at, value) }
}

/// Lets [`seat`], [`playing`], and [`is_cinematic_camera_active`] read the
/// image at `base` for readers outside this module's own options (`crate::fov`).
///
/// # Safety
/// `base` is the mapped build 1.0.2.1 image.
pub unsafe fn know_image(base: usize) {
    BASE.store(base, Ordering::Release);
}

/// Whether the title is in active gameplay (no front end, pause, or world map,
/// and a live local player).
pub fn playing() -> bool {
    let base = BASE.load(Ordering::Acquire);
    base != 0 && in_play(base)
}

/// Internal alias for [`playing`] used by `native_actions` and `gameinput`.
pub(crate) fn in_world() -> bool {
    playing()
}

/// Keyboard driving is on (and the build known).
pub fn keyboard_driving() -> bool {
    KEYBOARD_DRIVING.load(Ordering::Relaxed)
}

/// Updates keyboard driving live (when the build is hooked).
pub fn set_keyboard_driving(on: bool) {
    if BASE.load(Ordering::Acquire) != 0 {
        KEYBOARD_DRIVING.store(on, Ordering::Relaxed);
    }
}

fn env_flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| v.trim() == "1")
}

/// The mode the environment asks for (`VICTORY_VEHICLE_AUTO_CENTER`, `on`).
fn wanted_auto_center_mode() -> AutoCenterMode {
    std::env::var("VICTORY_VEHICLE_AUTO_CENTER")
        .ok()
        .and_then(|v| AutoCenterMode::parse(&v))
        .unwrap_or(AutoCenterMode::On)
}

/// Turns on what the environment asks for, if the image is build 1.0.2.1
/// (`blake3_hex`).
///
/// # Safety
/// `base` is the mapped title image and no title thread runs yet.
pub unsafe fn install(blake3_hex: &str, base: usize) {
    let driving = env_flag("VICTORY_KEYBOARD_DRIVING");
    let ac_mode = wanted_auto_center_mode();
    let mnk_on = crate::modules::gameinput::mouse_look_active();
    let hook_auto_center = ac_mode != AutoCenterMode::On || crate::mousehook::active() || mnk_on;
    let weapon_read = env_flag("VICTORY_LMB_MELEE")
        || std::env::var("VICTORY_ADS_SENS")
            .ok()
            .and_then(|v| v.trim().parse::<f32>().ok())
            .is_some_and(|v| v.is_finite() && (v - 1.0).abs() > 1e-3);
    if !blake3_hex.to_ascii_lowercase().starts_with(BUILD_1_0_2_1) {
        if driving || hook_auto_center || weapon_read {
            tracing::warn!(
                "vehicle controls: not for this build, keyboard driving and the auto-center switch stay off"
            );
        }
        return;
    }
    // Always record base on build 1.0.2.1 so live `set_keyboard_driving`,
    // `fov`, `playing()`, and `is_cinematic_camera_active()` work anytime.
    BASE.store(base, Ordering::Release);
    AUTO_CENTER_MODE.store(ac_mode as u8, Ordering::Release);
    if driving {
        KEYBOARD_DRIVING.store(true, Ordering::Relaxed);
        tracing::info!(
            "vehicle controls: keyboard driving on (W / S are gas / brake at the wheel)"
        );
    }
    if hook_auto_center {
        // SAFETY: the caller's promise.
        unsafe { install_auto_center(base, ac_mode) };
    }
}

/// # Safety
/// As [`install`].
unsafe fn install_auto_center(base: usize, mode: AutoCenterMode) {
    let stub = match callhook::after_stub(ac_returned) {
        Ok(stub) => stub,
        Err(e) => {
            tracing::warn!(error = %e, "vehicle controls: auto-center not hooked (after_stub failed)");
            return;
        }
    };
    AC_AFTER.store(stub, Ordering::Relaxed);
    // SAFETY: the caller's promise; `redirect_call` checks the 5 bytes are
    // that call before it writes anything.
    match unsafe {
        callhook::redirect_call(
            base + AUTO_CENTER_CALL_SITE,
            base + AUTO_CENTER_UPDATE,
            ac_entered,
        )
    } {
        Ok(()) => {
            AC_HOOKED.store(true, Ordering::Release);
            tracing::info!(
                mode = mode.as_str(),
                "vehicle controls: camera auto-center hook installed (F8 cycles auto/off/on)"
            );
        }
        Err(e) => {
            tracing::warn!(error = %e, "vehicle controls: auto-center call not hooked, the title's auto-center stays")
        }
    }
}

/// Before the auto-center update `(rcx = auto_center, dl = flag)`: when it is
/// to be bypassed, the heading / pitch it follows now are kept and its
/// return taken, so [`ac_returned`] can put them back.
unsafe extern "C" fn ac_entered(regs: *mut Regs) {
    // SAFETY: `callhook`'s saved volatile registers and stack return slot.
    let regs = unsafe { &mut *regs };
    let Ok(Some((h, p))) = std::panic::catch_unwind(|| auto_center_state(regs.rcx, regs.rdx))
    else {
        return;
    };
    AC_CALLS.with(|c| c.borrow_mut().push((regs.ret, regs.rcx, h, p)));
    regs.ret = AC_AFTER.load(Ordering::Relaxed) as u64;
}

unsafe extern "C" fn ac_returned(_rax: u64, slot: *mut u64) {
    let Some((ret, ac, h, p)) = AC_CALLS.with(|c| c.borrow_mut().pop()) else {
        tracing::error!("vehicle controls: a return was lost (no matching auto-center entry)");
        return;
    };
    // SAFETY: the after stub's return-address slot on the stack.
    unsafe { *slot = ret };
    let _ = std::panic::catch_unwind(|| {
        // SAFETY: `ac` was checked in `auto_center_state` for this call.
        unsafe { hold(ac, h, p) };
    });
}

/// The heading / pitch the auto-center at `ac` follows, when its update is
/// to be bypassed (flag 0, the player in a vehicle).
fn auto_center_state(ac: u64, flag: u64) -> Option<(f32, f32)> {
    if !should_bypass_auto_center() || (flag & 0xff) != 0 || !ptr_ok(ac) || seat() == Seat::None {
        return None;
    }
    // SAFETY: `ac + 0xd8` / `ac + 0xe0` hold pointers to the current heading
    // and pitch (the auto-center's layout in 1.0.2.1), guarded through `memcheck`.
    let (h, p) = unsafe {
        let h_ptr = read_val::<u64>((ac + 0xd8) as usize)?;
        let p_ptr = read_val::<u64>((ac + 0xe0) as usize)?;
        if !ptr_ok(h_ptr) || !ptr_ok(p_ptr) {
            return None;
        }
        (
            read_val::<f32>(h_ptr as usize)?,
            read_val::<f32>(p_ptr as usize)?,
        )
    };
    (h.is_finite() && p.is_finite()).then_some((h, p))
}

/// A damped spring (0x1c bytes) at rest at `val`.
///
/// # Safety
/// `spring` is one.
unsafe fn reset_spring(spring: usize, val: f32) {
    // SAFETY: guarded through `memcheck::write`.
    unsafe {
        let _ = write_val::<f32>(spring, val);
        let _ = write_val::<f32>(spring + 0x04, 0.0);
        let _ = write_val::<f32>(spring + 0x10, val);
        let _ = write_val::<f32>(spring + 0x18, 1.0);
    }
}

/// The auto-center's outputs held at `(h, p)`, its springs at rest.
///
/// # Safety
/// `ac` is the live auto-center whose update just returned.
unsafe fn hold(ac: u64, h: f32, p: f32) {
    let out = [h, p, 0.0f32, 0.0f32];
    let a = ac as usize;
    // SAFETY: the caller's; guarded through `memcheck`.
    unsafe {
        if let Some(out_ptr) = read_val::<u64>(a + 0xe8)
            && ptr_ok(out_ptr)
        {
            let _ = write_val::<[f32; 4]>(out_ptr as usize, out);
        }
        let _ = write_val::<[f32; 4]>(a + 0xf0, out);
        reset_spring(a + 0x48, 0.0);
        reset_spring(a + 0x64, 0.0);
        reset_spring(a + 0x80, h);
        reset_spring(a + 0x9c, p);
        let _ = write_val::<f32>(a + 0x178, 0.0);
    }
}

/// The title is in play: no front end, pause or map, and a local player.
fn in_play(base: usize) -> bool {
    if crate::mapmouse::is_map_active() {
        return false;
    }
    // SAFETY: `.data` globals of the 1.0.2.1 image, guarded through `memcheck`.
    unsafe {
        read_val::<u8>(base + UI_FRONTEND_ACTIVE) == Some(0)
            && read_val::<u8>(base + USER_PAUSE) == Some(0)
            && read_val::<u8>(base + MENU_PAUSE) == Some(0)
            && read_val::<u8>(base + SYS_PAUSE) == Some(0)
            && read_val::<u64>(base + LOCAL_PLAYER).is_some_and(|p| p != 0)
    }
}

/// Where the local player sits: none on foot, out of play, or when neither
/// feature is on.
pub fn seat() -> Seat {
    static LAST: AtomicU8 = AtomicU8::new(0);
    static LAST_WHEELCHAIR: AtomicBool = AtomicBool::new(false);
    let base = BASE.load(Ordering::Acquire);
    let (seat, veh_type, wheelchair) = if base == 0 || !in_play(base) {
        (Seat::None, None, false)
    } else {
        // SAFETY: the 1.0.2.1 image's local player, then its entity state,
        // each pointer guarded through `memcheck`.
        unsafe {
            let Some(player) = read_val::<u64>(base + LOCAL_PLAYER) else {
                return Seat::None;
            };
            if !ptr_ok(player) {
                (Seat::None, None, false)
            } else if let Some(handle) = read_val::<u32>((player + 0x9c) as usize) {
                match vehicle_ped_is_in(base, player, handle) {
                    None => (Seat::None, None, false),
                    Some(veh) if is_driver_of(base, veh, player) => {
                        let vt = vehicle_model_type(veh);
                        // Wheelchairs keep the player in seat 0 while using on-foot
                        // LT/RT aim & shoot controls; report `Passenger` so driving
                        // remaps stay off and auto-center holds.
                        if is_wheelchair_veh(base, veh) {
                            (Seat::Passenger, vt, true)
                        } else {
                            (classify_driver_seat(vt), vt, false)
                        }
                    }
                    Some(veh) => (Seat::Passenger, vehicle_model_type(veh), false),
                }
            } else {
                (Seat::None, None, false)
            }
        }
    };
    let code = seat as u8;
    if LAST.swap(code, Ordering::Relaxed) != code {
        tracing::debug!(?seat, ?veh_type, wheelchair, "vehicle controls: seat changed");
    }
    if LAST_WHEELCHAIR.swap(wheelchair, Ordering::Relaxed) != wheelchair && wheelchair {
        tracing::info!(
            ?veh_type,
            "vehicle controls: wheelchair detected, keeping on-foot LT/RT aim and shoot"
        );
    }
    seat
}

unsafe fn director_rendering(dir: u64, dominant: u64) -> bool {
    if !ptr_ok(dir) {
        return false;
    }
    if dir == dominant {
        return true;
    }
    // SAFETY: `dir` is a pointer-checked `camBaseDirector*` from `.data`; `+0x258` is
    // `m_RenderState` (`< 3` = rendering / blending) and `+0x25e` is `m_Paused` (`0x1420096c3`).
    unsafe {
        let Some(render_state) = read_val::<u32>((dir + CAM_DIR_RENDER_STATE_OFF) as usize) else {
            return false;
        };
        let Some(paused) = read_val::<u8>((dir + CAM_DIR_PAUSED_OFF) as usize) else {
            return false;
        };
        paused == 0 && render_state < 3
    }
}

unsafe fn cinematic_camera_active_in(base: usize) -> (bool, &'static str) {
    // SAFETY: caller guarantees `base` points to the validated v1.0.2.1 image
    // (or a test arena covering all director pointer slots).
    unsafe {
        let dominant = read_val::<u64>(base + CAM_DOMINANT_DIRECTOR).unwrap_or(0);
        let gameplay = read_val::<u64>(base + CAM_GAMEPLAY_DIRECTOR).unwrap_or(0);
        let cin_a = read_val::<u64>(base + CAM_CINEMATIC_DIRECTOR).unwrap_or(0);
        let cin_b = read_val::<u64>(base + CAM_CINEMATIC_ALT_DIRECTOR).unwrap_or(0);
        if director_rendering(cin_a, dominant) {
            (true, "cinematic_1470")
        } else if director_rendering(cin_b, dominant) {
            (true, "cinematic_1478")
        } else if ptr_ok(dominant) && ptr_ok(gameplay) && dominant != gameplay {
            (true, "non_gameplay")
        } else {
            (false, "gameplay")
        }
    }
}

/// Returns `true` when the title's Cinematic Camera (or another non-gameplay camera
/// director) is rendering (`0x144e747b0`, `0x1420096c3`, `0x14123ede3`).
pub fn is_cinematic_camera_active() -> bool {
    static LAST: AtomicBool = AtomicBool::new(false);
    let base = BASE.load(Ordering::Acquire);
    let (active, director) = if base == 0 || !in_play(base) {
        (false, "inactive")
    } else {
        // SAFETY: `BASE` is set only for build 1.0.2.1; all director globals lie in `.data`.
        unsafe { cinematic_camera_active_in(base) }
    };
    if LAST.swap(active, Ordering::Relaxed) != active {
        tracing::debug!(cinematic = active, director, "vehicle controls: cinematic camera changed");
    }
    active
}

/// True only when one of the dedicated `camCinematicDirector` instances (`0x098c_1470`
/// or `0x098c_1478`) is actively rendering (excludes scripted minigame directors).
pub fn is_true_cinematic_camera_active() -> bool {
    let base = BASE.load(Ordering::Acquire);
    if base == 0 || !in_play(base) {
        return false;
    }
    // SAFETY: `BASE` is set only for build 1.0.2.1; director globals lie in `.data`.
    unsafe {
        let dominant = read_val::<u64>(base + CAM_DOMINANT_DIRECTOR).unwrap_or(0);
        let cin_a = read_val::<u64>(base + CAM_CINEMATIC_DIRECTOR).unwrap_or(0);
        let cin_b = read_val::<u64>(base + CAM_CINEMATIC_ALT_DIRECTOR).unwrap_or(0);
        director_rendering(cin_a, dominant) || director_rendering(cin_b, dominant)
    }
}

/// # Safety
/// `map` and `pools` may be any values.
unsafe fn ecs_slot_ptr_with_size(
    ent_idx: usize,
    stride: usize,
    map: u64,
    pools: u64,
    comp_id: usize,
) -> Option<(u64, u64)> {
    if ent_idx == INVALID_HANDLE_IDX as usize
        || !(1..=512).contains(&stride)
        || comp_id >= stride
        || !ptr_ok_u16(map)
        || !ptr_ok(pools)
    {
        return None;
    }
    // SAFETY: pointer-shaped tables guarded through `memcheck`.
    unsafe {
        let slot_at = (map as usize).checked_add((ent_idx * stride + comp_id).checked_mul(2)?)?;
        let slot = read_val::<u16>(slot_at)?;
        if slot == 0xffff {
            return None;
        }
        let pool_entry = (pools as usize).checked_add(comp_id * 16)?;
        let pool_base = read_val::<u64>(pool_entry)?;
        let elem_size = read_val::<u64>(pool_entry + 8)?;
        if !ptr_ok(pool_base) || !(1..=0x4_0000).contains(&elem_size) {
            return None;
        }
        let comp = pool_base.checked_add(u64::from(slot).checked_mul(elem_size)?)?;
        ptr_ok(comp).then_some((comp, elem_size))
    }
}

/// # Safety
/// `map` and `pools` may be any values.
unsafe fn ecs_slot_ptr(
    ent_idx: usize,
    stride: usize,
    map: u64,
    pools: u64,
    comp_id: usize,
) -> Option<u64> {
    // SAFETY: forwarded to `ecs_slot_ptr_with_size`.
    unsafe { ecs_slot_ptr_with_size(ent_idx, stride, map, pools, comp_id).map(|(ptr, _)| ptr) }
}

/// # Safety
/// `base` is the 1.0.2.1 image.
unsafe fn ped_comp_with_size(base: usize, ped_handle: u32, comp_id: usize) -> Option<(u64, u64)> {
    if (ped_handle & 0x003e_0000) != 0x0006_0000 {
        return None;
    }
    // SAFETY: `.data` globals of the image, guarded through `memcheck`.
    unsafe {
        let stride = read_val::<u32>(base + PED_COMP_STRIDE)? as usize;
        let map = read_val::<u64>(base + PED_COMP_MAP)?;
        let pools = read_val::<u64>(base + PED_COMP_POOLS)?;
        ecs_slot_ptr_with_size(
            (ped_handle & INVALID_HANDLE_IDX) as usize,
            stride,
            map,
            pools,
            comp_id,
        )
    }
}

/// # Safety
/// `base` is the 1.0.2.1 image.
unsafe fn ped_comp(base: usize, ped_handle: u32, comp_id: usize) -> Option<u64> {
    // SAFETY: forwarded to `ped_comp_with_size`.
    unsafe { ped_comp_with_size(base, ped_handle, comp_id).map(|(ptr, _)| ptr) }
}

/// # Safety
/// `base` is the 1.0.2.1 image.
unsafe fn ped_from_pool_ref(base: usize, ped_ref: u32) -> Option<u64> {
    let idx = ped_ref & INVALID_HANDLE_IDX;
    if idx == INVALID_HANDLE_IDX {
        return None;
    }
    // SAFETY: the ped pool (a `.data` global), guarded through `memcheck`.
    unsafe {
        let mut pool = read_val::<u64>(base + PED_POOL).unwrap_or(0);
        if !ptr_ok(pool) {
            pool = read_val::<u64>(base + ENTITY_POOL_PED).unwrap_or(0);
        }
        if !ptr_ok(pool) {
            return None;
        }
        let storage = read_val::<u64>(pool as usize)?;
        let elem_size = u64::from(read_val::<u32>((pool + 0x08) as usize)?);
        let flags_ptr = read_val::<u64>((pool + 0x28) as usize)?;
        let occ_mask = read_val::<u32>((pool + 0x30) as usize)?;
        if !ptr_ok(storage)
            || !ptr_ok(flags_ptr)
            || occ_mask == 0
            || !(1..=0x4_0000).contains(&elem_size)
        {
            return None;
        }
        let flag = read_val::<u32>((flags_ptr + u64::from(idx) * 4) as usize)?;
        if (flag & occ_mask) != occ_mask || (flag & 0x07fe_0000) != (ped_ref & 0xfffe_0000) {
            return None;
        }
        let ped = storage.checked_add(u64::from(idx).checked_mul(elem_size)?)?;
        (ptr_ok(ped) && read_val::<u8>((ped + 0x30) as usize) == Some(ENTITY_TYPE_PED))
            .then_some(ped)
    }
}

/// # Safety
/// `base` is the 1.0.2.1 image; `player` a checked pointer.
unsafe fn vehicle_ped_is_in(base: usize, player: u64, ped_handle: u32) -> Option<u64> {
    // SAFETY: the player checked a ped, then its vehicle components, guarded via `memcheck`.
    unsafe {
        if read_val::<u8>((player + 0x30) as usize) != Some(ENTITY_TYPE_PED) {
            return None;
        }
        if let Some(comp) = ped_comp(base, ped_handle, PED_COMP_VEHICLE)
            && let Some(flags) = read_val::<u32>((comp + 0x10) as usize)
            && let Some(veh) = read_val::<u64>((comp + 0x898) as usize)
            && flags & PED_IN_VEHICLE_BIT != 0
            && ptr_ok(veh)
            && read_val::<u8>((veh + 0x30) as usize) == Some(ENTITY_TYPE_VEHICLE)
        {
            return Some(veh);
        }
        if let Some(comp) = ped_comp(base, ped_handle, PED_COMP_VEH_ALT)
            && read_val::<u8>((comp + 0xdb2) as usize).is_some_and(|b| b & 1 != 0)
            && let Some(veh) = read_val::<u64>((comp + 0xda0) as usize)
            && ptr_ok(veh)
            && read_val::<u8>((veh + 0x30) as usize) == Some(ENTITY_TYPE_VEHICLE)
        {
            return Some(veh);
        }
        None
    }
}

/// # Safety
/// `base` is the 1.0.2.1 image.
unsafe fn veh_seat_comp(base: usize, veh_handle: u32) -> Option<u64> {
    if (veh_handle & 0x003e_0000) != 0x0004_0000 {
        return None;
    }
    let ent_idx = (veh_handle & INVALID_HANDLE_IDX) as usize;
    let type_idx = ((veh_handle >> 17) & 0x1f) as usize;
    // SAFETY: the registry, in the image's `.data` (32 entries), guarded via `memcheck`.
    unsafe {
        let reg = base + GLOBAL_COMP_REGISTRY + type_idx * GLOBAL_COMP_REG_STRIDE;
        let stride = read_val::<u32>(reg + 0x14)? as usize;
        let comp_slot = read_val::<u8>(reg + VEH_SEAT_COMP_SLOT_OFF)? as usize;
        if comp_slot == 0xff {
            return None;
        }
        let map = read_val::<u64>(reg + 0x20)?;
        let pools = read_val::<u64>(reg + 0x30)?;
        ecs_slot_ptr(ent_idx, stride, map, pools, comp_slot)
    }
}

/// # Safety
/// `base` is the 1.0.2.1 image; `veh` a checked vehicle.
unsafe fn is_driver_of(base: usize, veh: u64, player: u64) -> bool {
    // SAFETY: the vehicle's seat manager (`seat_comp + 0x40`) and its driver's ped.
    unsafe {
        let Some(veh_handle) = read_val::<u32>((veh + 0x9c) as usize) else {
            return false;
        };
        let Some(seat_comp) = veh_seat_comp(base, veh_handle) else {
            return false;
        };
        let seat_mgr = seat_comp + 0x40;
        let Some(driver_seat) = read_val::<u8>(seat_mgr as usize) else {
            return false;
        };
        let driver_seat = driver_seat as usize;
        if driver_seat > 0x0f {
            return false;
        }
        let Some(ped_ref) = read_val::<u32>((seat_mgr + 0x44 + (driver_seat * 4) as u64) as usize)
        else {
            return false;
        };
        ped_from_pool_ref(base, ped_ref) == Some(player)
    }
}

fn classify_driver_seat(veh_type: Option<u32>) -> Seat {
    match veh_type {
        Some(t) if t <= 31 && (VEH_TYPE_AIRCRAFT_MASK >> t) & 1 != 0 => Seat::AircraftPilot,
        Some(t) if t <= 31 && (VEH_TYPE_BOAT_MASK >> t) & 1 != 0 => Seat::BoatDriver,
        _ => Seat::Driver,
    }
}

unsafe fn veh_has_tag(base: usize, veh_handle: u32, tag_hash: u32) -> bool {
    if (veh_handle & 0x003e_0000) != 0x0004_0000 {
        return false;
    }
    let ent_idx = (veh_handle & INVALID_HANDLE_IDX) as usize;
    // SAFETY: build 1.0.2.1 vehicle ECS component `0x0d` and tag bitset lookup,
    // guarded via `memcheck`.
    unsafe {
        let Some(stride) = read_val::<u32>(base + VEH_COMP_STRIDE).map(|v| v as usize) else {
            return false;
        };
        let Some(map) = read_val::<u64>(base + VEH_COMP_MAP) else {
            return false;
        };
        let Some(pools) = read_val::<u64>(base + VEH_COMP_POOLS) else {
            return false;
        };
        let Some((comp, elem_size)) =
            ecs_slot_ptr_with_size(ent_idx, stride, map, pools, VEH_COMP_TAGS)
        else {
            return false;
        };
        let Some(mgr) = read_val::<u64>(base + VEH_TAG_MGR) else {
            return false;
        };
        if !ptr_ok(mgr) {
            return false;
        }
        let Some(table) = read_val::<u64>((mgr + 0x10) as usize) else {
            return false;
        };
        let Some(limit) = read_val::<i32>((mgr + 0x3c) as usize) else {
            return false;
        };
        if !ptr_ok(table) || limit <= 0 {
            return false;
        }
        let Some(count) = read_val::<u32>((table + 0x14) as usize) else {
            return false;
        };
        let Some(hashes) = read_val::<u64>((table + 0x18) as usize) else {
            return false;
        };
        if count == 0 || count > 8192 || !ptr_ok(hashes) {
            return false;
        }
        let max_bits = (limit as u32).min(4096);
        let Some(bit) = (0..count)
            .find(|&i| read_val::<u32>((hashes + u64::from(i) * 4) as usize) == Some(tag_hash))
        else {
            return false;
        };
        if bit >= max_bits {
            return false;
        }
        let word_off = VEH_TAGS_BITSET_OFF + u64::from(bit >> 5) * 4;
        if word_off.checked_add(4).is_none_or(|end| end > elem_size) {
            return false;
        }
        read_val::<u32>((comp + word_off) as usize).is_some_and(|word| (word >> (bit & 31)) & 1 != 0)
    }
}

unsafe fn is_wheelchair_veh(base: usize, veh: u64) -> bool {
    let veh = veh & !0x0f;
    if !ptr_ok(veh) {
        return false;
    }
    // SAFETY: pointer-checked `CVehicle`; `+0x9c` is its ECS handle.
    unsafe {
        read_val::<u32>((veh + 0x9c) as usize)
            .is_some_and(|veh_handle| veh_has_tag(base, veh_handle, VEH_TAG_WHEELCHAIR))
    }
}

unsafe fn vehicle_model_type(veh: u64) -> Option<u32> {
    let veh = veh & !0x0f;
    if !ptr_ok(veh) {
        return None;
    }
    // SAFETY: pointer-checked `CVehicleModelInfo`, guarded via `memcheck`.
    unsafe {
        let model_info = read_val::<u64>((veh + 0x20) as usize)?;
        if !ptr_ok(model_info)
            || read_val::<u8>((model_info + 0x99) as usize)? & MODEL_TYPE_MASK != MODEL_TYPE_VEHICLE
        {
            return None;
        }
        read_val::<u32>((model_info + VEH_MODEL_TYPE_OFF) as usize)
    }
}

/// # Safety
/// `veh` may be any value.
#[cfg(test)]
unsafe fn is_aircraft(veh: u64) -> bool {
    // SAFETY: forwarded to `vehicle_model_type`.
    classify_driver_seat(unsafe { vehicle_model_type(veh) }) == Seat::AircraftPilot
}

/// # Safety
/// `base` must point to a validated build 1.0.2.1 image (or synthetic test arena
/// covering `.data` slots `LOCAL_PLAYER` and `PED_COMP_*`).
unsafe fn equipped_weapon_hash_in(base: usize) -> Option<u32> {
    // SAFETY: caller guarantees `base` has valid `.data` slots; all dereferenced
    // pointers pass `ptr_ok`, entity type, `elem_size`, and `memcheck` checks.
    unsafe {
        let player = read_val::<u64>(base + LOCAL_PLAYER)?;
        if !ptr_ok(player) || read_val::<u8>((player + 0x30) as usize) != Some(ENTITY_TYPE_PED) {
            return None;
        }
        let ped_handle = read_val::<u32>((player + 0x9c) as usize)?;
        let (comp, elem_size) = ped_comp_with_size(base, ped_handle, PED_COMP_WEAPON)?;
        if elem_size < PED_WEAPON_HASH_OFF + 4 {
            return None;
        }
        read_val::<u32>((comp + PED_WEAPON_HASH_OFF) as usize)
    }
}

/// Returns the local player's currently equipped weapon hash from ECS component
/// `0x4b` (`+0x1714`), or `None` when out of play or on unsupported builds.
pub fn equipped_weapon_hash() -> Option<u32> {
    let base = BASE.load(Ordering::Acquire);
    if base == 0 || !in_play(base) {
        return None;
    }
    // SAFETY: `BASE` is set only for build 1.0.2.1 and `in_play` verified active gameplay.
    unsafe { equipped_weapon_hash_in(base) }
}

/// Returns `Some(true)` when the local player is unarmed (`WEAPON_UNARMED`),
/// `Some(false)` when holding a weapon, or `None` when unknown / out of play.
pub fn is_unarmed() -> Option<bool> {
    static LAST: AtomicU8 = AtomicU8::new(u8::MAX);
    let unarmed = equipped_weapon_hash().map(|h| h == WEAPON_UNARMED_HASH);
    let code = match unarmed {
        None => 0,
        Some(false) => 1,
        Some(true) => 2,
    };
    if LAST.swap(code, Ordering::Relaxed) != code {
        tracing::debug!(?unarmed, "vehicle controls: local player unarmed state changed");
    }
    unarmed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_u64(buf: &mut [u8], off: usize, val: u64) {
        buf[off..off + 8].copy_from_slice(&val.to_ne_bytes());
    }

    fn write_u32(buf: &mut [u8], off: usize, val: u32) {
        buf[off..off + 4].copy_from_slice(&val.to_ne_bytes());
    }

    #[test]
    fn auto_center_mode_parses_its_aliases() {
        assert_eq!(AutoCenterMode::parse("on"), Some(AutoCenterMode::On));
        assert_eq!(AutoCenterMode::parse(" AUTO "), Some(AutoCenterMode::Auto));
        assert_eq!(AutoCenterMode::parse("off"), Some(AutoCenterMode::Off));
        assert_eq!(AutoCenterMode::parse("0"), Some(AutoCenterMode::Off));
        assert_eq!(AutoCenterMode::parse("maybe"), None);
        assert_eq!(AutoCenterMode::from_u8(1), AutoCenterMode::Auto);
        assert_eq!(AutoCenterMode::from_u8(2), AutoCenterMode::Off);
        assert_eq!(AutoCenterMode::from_u8(7), AutoCenterMode::On);
    }

    #[test]
    fn helicopter_model_uses_aircraft_controls() {
        // is_aircraft clears the vehicle pointer's low four flag bits.
        #[repr(align(16))]
        struct Vehicle([u8; 0x30]);

        let mut vehicle = Vehicle([0; 0x30]);
        let mut model = [0u32; 0x80];
        model[0x99 / 4] = u32::from_ne_bytes([0, MODEL_TYPE_VEHICLE, 0, 0]);
        write_u64(&mut vehicle.0, 0x20, model.as_ptr() as u64);
        for (vehicle_type, aircraft) in [(0, false), (1, true), (5, true), (6, true), (9, false)] {
            model[VEH_MODEL_TYPE_OFF as usize / 4] = vehicle_type;
            // SAFETY: vehicle and model cover the offsets read by is_aircraft.
            assert_eq!(unsafe { is_aircraft(vehicle.0.as_ptr() as u64) }, aircraft);
        }
    }

    #[test]
    fn auto_center_mode_delays_for_1_5s_and_cycles() {
        assert!(!should_bypass_auto_center_at(AutoCenterMode::On, 100, 200));
        assert!(should_bypass_auto_center_at(AutoCenterMode::Off, 0, 10_000_000));
        // Auto mode: no mouse motion yet -> allow centering.
        assert!(!should_bypass_auto_center_at(AutoCenterMode::Auto, 0, 500_000));
        // Within 1.5 s of mouse motion -> hold camera free.
        assert!(should_bypass_auto_center_at(
            AutoCenterMode::Auto,
            1_000_000,
            2_499_999
        ));
        // At/after 1.5 s idle -> smoothly auto-center.
        assert!(!should_bypass_auto_center_at(
            AutoCenterMode::Auto,
            1_000_000,
            2_500_000
        ));
        AUTO_CENTER_MODE.store(AutoCenterMode::On as u8, Ordering::SeqCst);
        assert_eq!(cycle_auto_center(), AutoCenterMode::Auto);
        assert_eq!(cycle_auto_center(), AutoCenterMode::Off);
        assert_eq!(cycle_auto_center(), AutoCenterMode::On);
    }

    #[test]
    fn cinematic_camera_active_matches_dominant_director_pointer() {
        let mut arena = vec![0u8; CAM_GAMEPLAY_DIRECTOR + 16];
        let base = arena.as_ptr() as usize;
        let mut cin_a = vec![0u64; 0x60];
        let mut cin_b = vec![0u64; 0x60];
        let gameplay = vec![0u64; 0x60];
        let other = vec![0u64; 0x60];
        let set_rs = |dir: &mut Vec<u64>, val: u32| {
            // SAFETY: `dir` holds 0x60 u64s (0x300 bytes), covering `+0x258`.
            let bytes = unsafe {
                std::slice::from_raw_parts_mut(dir.as_mut_ptr().cast::<u8>(), dir.len() * 8)
            };
            write_u32(bytes, CAM_DIR_RENDER_STATE_OFF as usize, val);
        };
        set_rs(&mut cin_a, 3);
        set_rs(&mut cin_b, 3);
        let cin_a_ptr = cin_a.as_ptr() as u64;
        let cin_b_ptr = cin_b.as_ptr() as u64;
        let game_ptr = gameplay.as_ptr() as u64;
        let other_ptr = other.as_ptr() as u64;
        unsafe {
            assert!(!cinematic_camera_active_in(base).0);
            write_u64(&mut arena, CAM_GAMEPLAY_DIRECTOR, game_ptr);
            write_u64(&mut arena, CAM_CINEMATIC_DIRECTOR, cin_a_ptr);
            write_u64(&mut arena, CAM_CINEMATIC_ALT_DIRECTOR, cin_b_ptr);
            write_u64(&mut arena, CAM_DOMINANT_DIRECTOR, game_ptr);
            assert!(!cinematic_camera_active_in(base).0);
            write_u64(&mut arena, CAM_DOMINANT_DIRECTOR, cin_a_ptr);
            assert_eq!(cinematic_camera_active_in(base), (true, "cinematic_1470"));
            write_u64(&mut arena, CAM_DOMINANT_DIRECTOR, cin_b_ptr);
            assert_eq!(cinematic_camera_active_in(base), (true, "cinematic_1478"));
            write_u64(&mut arena, CAM_DOMINANT_DIRECTOR, game_ptr);
            set_rs(&mut cin_b, 1);
            assert_eq!(cinematic_camera_active_in(base), (true, "cinematic_1478"));
            set_rs(&mut cin_b, 3);
            write_u64(&mut arena, CAM_DOMINANT_DIRECTOR, other_ptr);
            assert_eq!(cinematic_camera_active_in(base), (true, "non_gameplay"));
            write_u64(&mut arena, CAM_GAMEPLAY_DIRECTOR, 0);
            write_u64(&mut arena, CAM_CINEMATIC_DIRECTOR, 0x100);
            write_u64(&mut arena, CAM_CINEMATIC_ALT_DIRECTOR, 0x100);
            write_u64(&mut arena, CAM_DOMINANT_DIRECTOR, 0x100);
            assert!(!cinematic_camera_active_in(base).0);
        }
    }

    #[test]
    fn equipped_weapon_hash_detects_unarmed_and_pistol() {
        let mut arena = vec![0u8; PED_COMP_POOLS + 16];
        let mut player = vec![0u8; 0x100];
        player[0x30] = ENTITY_TYPE_PED;
        let ped_idx = 1usize;
        let ped_handle = 0x0046_0000 | ped_idx as u32;
        write_u32(&mut player, 0x9c, ped_handle);

        let stride = PED_COMP_WEAPON + 2;
        let mut comp_map = vec![0xffffu16; (ped_idx + 1) * stride];
        comp_map[ped_idx * stride + PED_COMP_WEAPON] = 0;

        let elem_size = 0x1930usize;
        let mut comp_pool = vec![0u8; elem_size];
        write_u32(&mut comp_pool, PED_WEAPON_HASH_OFF as usize, WEAPON_UNARMED_HASH);

        let mut pools = vec![0u64; stride * 2];
        pools[PED_COMP_WEAPON * 2] = comp_pool.as_ptr() as u64;
        pools[PED_COMP_WEAPON * 2 + 1] = elem_size as u64;

        write_u64(&mut arena, LOCAL_PLAYER, player.as_ptr() as u64);
        write_u32(&mut arena, PED_COMP_STRIDE, stride as u32);
        write_u64(&mut arena, PED_COMP_MAP, comp_map.as_ptr() as u64);
        write_u64(&mut arena, PED_COMP_POOLS, pools.as_ptr() as u64);

        let base = arena.as_ptr() as usize;
        // SAFETY: `arena` covers all `.data` globals read by `equipped_weapon_hash_in`.
        unsafe {
            assert_eq!(equipped_weapon_hash_in(base), Some(WEAPON_UNARMED_HASH));
            write_u32(&mut comp_pool, PED_WEAPON_HASH_OFF as usize, 0xd5dc_4865);
            assert_eq!(equipped_weapon_hash_in(base), Some(0xd5dc_4865));
        }
    }

    #[test]
    fn classify_driver_seat_separates_aircraft_boats_and_land_vehicles() {
        for air in [1, 5, 6] {
            assert_eq!(classify_driver_seat(Some(air)), Seat::AircraftPilot);
        }
        for boat in [9, 10, 11] {
            assert_eq!(classify_driver_seat(Some(boat)), Seat::BoatDriver);
        }
        for land in [0, 2, 7, 8, 12, 13] {
            assert_eq!(classify_driver_seat(Some(land)), Seat::Driver);
        }
        assert_eq!(classify_driver_seat(None), Seat::Driver);
        assert_eq!(classify_driver_seat(Some(99)), Seat::Driver);
    }

    #[test]
    fn wheelchair_tag_matches_engine_bitset_layout_and_bounds() {
        let mut arena = vec![0u8; VEH_COMP_POOLS + 16];
        let base = arena.as_ptr() as usize;
        let stride = 0x10usize;
        let ent_idx = 3usize;
        let slot = 2u16;
        let elem_size = 0x700u64;

        let mut comp_map = vec![0xffffu16; (ent_idx + 1) * stride];
        comp_map[ent_idx * stride + VEH_COMP_TAGS] = slot;

        let mut pool_buf = vec![0u64; ((slot as usize + 1) * elem_size as usize) / 8];
        let mut pools = vec![0u64; stride * 2];
        pools[VEH_COMP_TAGS * 2] = pool_buf.as_ptr() as u64;
        pools[VEH_COMP_TAGS * 2 + 1] = elem_size;

        let mut hashes = [0x1111_1111u32; 40];
        let tag_bit: usize = 37;
        hashes[tag_bit] = VEH_TAG_WHEELCHAIR; // word 1, bit 5

        let mut table = vec![0u64; 8];
        let table_bytes = unsafe {
            std::slice::from_raw_parts_mut(table.as_mut_ptr().cast::<u8>(), table.len() * 8)
        };
        write_u32(table_bytes, 0x14, hashes.len() as u32);
        write_u64(table_bytes, 0x18, hashes.as_ptr() as u64);

        let mut mgr = vec![0u64; 10];
        let mgr_bytes = unsafe {
            std::slice::from_raw_parts_mut(mgr.as_mut_ptr().cast::<u8>(), mgr.len() * 8)
        };
        write_u64(mgr_bytes, 0x10, table.as_ptr() as u64);
        write_u32(mgr_bytes, 0x3c, 64);

        write_u32(&mut arena, VEH_COMP_STRIDE, stride as u32);
        write_u64(&mut arena, VEH_COMP_MAP, comp_map.as_ptr() as u64);
        write_u64(&mut arena, VEH_COMP_POOLS, pools.as_ptr() as u64);
        write_u64(&mut arena, VEH_TAG_MGR, mgr.as_ptr() as u64);

        let veh_handle = 0x0004_0000u32 | ent_idx as u32;
        let ped_handle = 0x0006_0000u32 | ent_idx as u32;
        let comp_off = (slot as usize) * (elem_size as usize);
        let word_off = comp_off + VEH_TAGS_BITSET_OFF as usize + (tag_bit >> 5) * 4;

        unsafe {
            assert!(!veh_has_tag(base, veh_handle, VEH_TAG_WHEELCHAIR));
            assert!(!veh_has_tag(base, ped_handle, VEH_TAG_WHEELCHAIR));

            let pool_bytes = std::slice::from_raw_parts_mut(
                pool_buf.as_mut_ptr().cast::<u8>(),
                pool_buf.len() * 8,
            );
            write_u32(pool_bytes, word_off, 1u32 << (37 & 31));
            assert!(veh_has_tag(base, veh_handle, VEH_TAG_WHEELCHAIR));

            write_u32(mgr_bytes, 0x3c, 37);
            assert!(!veh_has_tag(base, veh_handle, VEH_TAG_WHEELCHAIR));
            write_u32(mgr_bytes, 0x3c, 64);
            assert!(veh_has_tag(base, veh_handle, VEH_TAG_WHEELCHAIR));

            pools[VEH_COMP_TAGS * 2 + 1] = VEH_TAGS_BITSET_OFF + 4;
            assert!(!veh_has_tag(base, veh_handle, VEH_TAG_WHEELCHAIR));
        }
    }
}
