//! The gameplay camera's field of view, build 1.0.2.1 only: four independent
//! views (third and first person, on foot and in a vehicle).
//!
//! Ported from `larp-main` (`crates/larp-hle/src/fov.rs`, GPL-3.0-or-later).
//!
//! The title keeps the frame of the camera it renders (matrix, then at `+0x50`
//! the vertical field of view in degrees, near and far), copies it each tick
//! and makes the main viewport from the copy. The one call that does that is
//! redirected and the copy's field of view widened: the projection, culling,
//! the upscaler's and frame generation's camera all follow from the viewport,
//! and the title's own frame is not written, so nothing compounds. Cutscenes
//! and cinematic cameras are left alone.
//!
//! A value chosen is the horizontal field of view at 16:9 that the title's
//! normal view ([`TITLE_VERTICAL`]) becomes; other views are widened by the
//! same factor on the tangent of the half angle, less the more the title has
//! zoomed in (none from [`ZOOM_VERTICAL`] down, a weapon's scope). A choice
//! never narrows the title's view.
//!
//! Environment variables (initial defaults before live `live.toml` updates):
//! - `VICTORY_FOV_3P_FOOT`: `0` / `default`, or `80..=120` (16:9 horizontal deg)
//! - `VICTORY_FOV_3P_VEHICLE`: `0` / `default`, or `80..=120`
//! - `VICTORY_FOV_1P_FOOT`: `0` / `default`, or `80..=120`
//! - `VICTORY_FOV_1P_VEHICLE`: `0` / `default`, or `80..=120`

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, Once, PoisonError};
use std::time::Instant;

#[cfg(windows)]
use victory_loader::callhook::{self, Regs};

#[cfg(windows)]
use crate::vehicle::{self, Seat};

/// The first 16 hex digits of build 1.0.2.1's BLAKE3 hash.
const BUILD_1_0_2_1: &str = "b99f876b74d4a77f";

/// `0x144a24896: call 0x140874e80`, the viewport made from a camera frame
/// (`rcx` the viewport, `rdx` the frame).
#[cfg(windows)]
const VIEWPORT_CALL_SITE: usize = 0x04a2_4896;
#[cfg(windows)]
const VIEWPORT_FROM_FRAME: usize = 0x0087_4e80;
/// The vertical field of view in a camera frame, degrees (`f32`).
#[cfg(windows)]
const FRAME_FOV: usize = 0x50;

/// The title's normal gameplay field of view, vertical degrees: third person
/// on foot (49.6 read in play). First person reads about 54 on foot and 43 in
/// a vehicle, so a value chosen comes out wider or narrower there.
const TITLE_VERTICAL: f32 = 50.0;
/// At and below this the title is zoomed in: not widened.
const ZOOM_VERTICAL: f32 = 20.0;
/// No view is made wider than this, vertical degrees.
const WIDEST_VERTICAL: f32 = 130.0;
/// The time constant of the change from one view's factor to another's.
const EASE_SECONDS: f32 = 0.15;

/// Valid non-default horizontal 16:9 FOV range in degrees.
pub const MIN_HORIZONTAL_DEG: u32 = 80;
pub const MAX_HORIZONTAL_DEG: u32 = 120;

/// The four independent gameplay camera views.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum View {
    ThirdOnFoot,
    ThirdVehicle,
    FirstOnFoot,
    FirstVehicle,
}

impl View {
    pub const ALL: [View; 4] = [
        View::ThirdOnFoot,
        View::ThirdVehicle,
        View::FirstOnFoot,
        View::FirstVehicle,
    ];

    const fn slot(self) -> usize {
        match self {
            View::ThirdOnFoot => 0,
            View::ThirdVehicle => 1,
            View::FirstOnFoot => 2,
            View::FirstVehicle => 3,
        }
    }

    const fn env_var(self) -> &'static str {
        match self {
            View::ThirdOnFoot => "VICTORY_FOV_3P_FOOT",
            View::ThirdVehicle => "VICTORY_FOV_3P_VEHICLE",
            View::FirstOnFoot => "VICTORY_FOV_1P_FOOT",
            View::FirstVehicle => "VICTORY_FOV_1P_VEHICLE",
        }
    }
}

/// The horizontal degrees chosen for each view, `f32` bits; `0` means the title's default.
static CHOSEN: [AtomicU32; 4] = [const { AtomicU32::new(0) }; 4];
/// Set when [`set_view`] explicitly wrote a slot so lazy env loading does not clobber it.
static EXPLICIT: [AtomicBool; 4] = [const { AtomicBool::new(false) }; 4];
static ENV_LOADED: Once = Once::new();
static INSTALLED: AtomicBool = AtomicBool::new(false);

/// Parses a horizontal 16:9 FOV setting:
/// - `"0"` / `"default"` / `"auto"` / `"off"` -> `Some(0)` (title default)
/// - numeric degrees `80..=120` (integer or float) -> `Some(deg)`
/// - anything else -> `None`
pub fn parse_degrees(raw: &str) -> Option<u32> {
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }
    if t.eq_ignore_ascii_case("default")
        || t.eq_ignore_ascii_case("auto")
        || t.eq_ignore_ascii_case("off")
        || t == "0"
    {
        return Some(0);
    }
    let val = t.parse::<f32>().ok()?;
    if !val.is_finite() {
        return None;
    }
    let rounded = val.round();
    if (MIN_HORIZONTAL_DEG as f32..=MAX_HORIZONTAL_DEG as f32).contains(&rounded) {
        Some(rounded as u32)
    } else {
        None
    }
}

fn ensure_env_loaded() {
    ENV_LOADED.call_once(|| {
        for view in View::ALL {
            let slot = view.slot();
            if EXPLICIT[slot].load(Ordering::Acquire) {
                continue;
            }
            if let Ok(raw) = std::env::var(view.env_var()) {
                match parse_degrees(&raw) {
                    Some(deg) => store_slot(slot, deg),
                    None => tracing::warn!(
                        var = view.env_var(),
                        value = raw,
                        "field of view: ignoring invalid value (expected default/0 or 80..=120)"
                    ),
                }
            }
        }
    });
}

fn store_slot(slot: usize, deg: u32) {
    let bits = if deg == 0 {
        0
    } else {
        (deg.clamp(MIN_HORIZONTAL_DEG, MAX_HORIZONTAL_DEG) as f32).to_bits()
    };
    CHOSEN[slot].store(bits, Ordering::Release);
}

/// Sets the horizontal 16:9 field of view for `view` live (`0` = title default,
/// otherwise clamped to `80..=120`).
pub fn set_view(view: View, deg: u32) {
    let slot = view.slot();
    EXPLICIT[slot].store(true, Ordering::Release);
    store_slot(slot, deg);
}

/// Returns the configured horizontal 16:9 degrees for `view` (`0` = title default).
pub fn view(view: View) -> u32 {
    ensure_env_loaded();
    let bits = CHOSEN[view.slot()].load(Ordering::Acquire);
    if bits == 0 {
        0
    } else {
        f32::from_bits(bits).round() as u32
    }
}

/// Whether any of the four views has a non-default horizontal FOV selected.
pub fn any_chosen() -> bool {
    ensure_env_loaded();
    CHOSEN.iter().any(|c| c.load(Ordering::Acquire) != 0)
}

/// Whether the build 1.0.2.1 viewport FOV hook is currently installed.
pub fn installed() -> bool {
    INSTALLED.load(Ordering::Acquire)
}

/// The factor on the tangent of the half angle that makes the title's normal
/// view `horizontal` degrees wide at 16:9; at least 1.
fn factor_of(horizontal: f32) -> f32 {
    if horizontal <= 0.0 {
        return 1.0;
    }
    let wanted = (horizontal.to_radians() / 2.0).tan() * 9.0 / 16.0;
    (wanted / (TITLE_VERTICAL.to_radians() / 2.0).tan()).max(1.0)
}

/// The title's vertical `fov` widened by `factor`.
fn widened(fov: f32, factor: f32) -> f32 {
    if factor <= 1.0 || !(1.0..WIDEST_VERTICAL).contains(&fov) {
        return fov;
    }
    let weight = ((fov - ZOOM_VERTICAL) / (TITLE_VERTICAL - ZOOM_VERTICAL)).clamp(0.0, 1.0);
    if weight == 0.0 {
        return fov;
    }
    let factor = 1.0 + (factor - 1.0) * weight;
    let wide = 2.0 * ((fov.to_radians() / 2.0).tan() * factor).atan();
    wide.to_degrees().min(WIDEST_VERTICAL)
}

#[cfg(windows)]
fn view_of(first_person: bool, seat: Seat) -> View {
    match (first_person, seat != Seat::None) {
        (false, false) => View::ThirdOnFoot,
        (false, true) => View::ThirdVehicle,
        (true, false) => View::FirstOnFoot,
        (true, true) => View::FirstVehicle,
    }
}

struct Eased {
    /// The view in play last seen, held while a menu or pause is up.
    view: Option<View>,
    factor: f32,
    at: Option<Instant>,
}

impl Eased {
    /// The factor for this tick: eased from one view to another, at once into
    /// and out of a camera that is not ours (a cut).
    fn step(&mut self, view: Option<View>, wanted: f32, seconds: f32) -> f32 {
        let cut = self.view.is_none() || view.is_none();
        self.view = view;
        let part = if cut {
            1.0
        } else {
            1.0 - (-seconds / EASE_SECONDS).exp()
        };
        self.factor += (wanted - self.factor) * part;
        if (self.factor - wanted).abs() < 0.001 {
            self.factor = wanted;
        }
        self.factor
    }
}

#[cfg(windows)]
static EASED: Mutex<Eased> = Mutex::new(Eased {
    view: None,
    factor: 1.0,
    at: None,
});

/// The view the title renders now; `None` for a cutscene or cinematic camera,
/// or before the first tick in play.
#[cfg(windows)]
fn current_view(held: Option<View>) -> Option<View> {
    if !vehicle::playing() {
        return held;
    }
    if vehicle::is_cinematic_camera_active() {
        return None;
    }
    Some(view_of(crate::firstperson::on(), vehicle::seat()))
}

#[cfg(windows)]
fn adjusted(fov: f32) -> f32 {
    let mut eased = EASED.lock().unwrap_or_else(PoisonError::into_inner);
    let view = current_view(eased.view);
    let wanted = view.map_or(1.0, |v| {
        factor_of(f32::from_bits(CHOSEN[v.slot()].load(Ordering::Acquire)))
    });
    let now = Instant::now();
    let seconds = eased
        .at
        .replace(now)
        .map_or(0.0, |was| now.duration_since(was).as_secs_f32());
    let factor = eased.step(view, wanted, seconds);
    widened(fov, factor)
}

/// Before the viewport is made: the camera frame's field of view widened.
#[cfg(windows)]
unsafe extern "C" fn making_viewport(regs: *mut Regs) {
    // SAFETY: `callhook`'s saved registers.
    let frame = unsafe { (*regs).rdx } as usize;
    if frame == 0 {
        return;
    }
    let Some(at) = frame.checked_add(FRAME_FOV) else {
        return;
    };
    // SAFETY: title camera frame copy passed in `rdx`; guarded via `memcheck`.
    let Some(fov) = (unsafe { crate::memcheck::read::<f32>(at) }) else {
        return;
    };
    if let Ok(made) = std::panic::catch_unwind(|| adjusted(fov))
        && made != fov
    {
        // SAFETY: as above.
        unsafe {
            let _ = crate::memcheck::write::<f32>(at, made);
        }
    }
}

/// Redirects the call that makes the main viewport on build 1.0.2.1 (`build_hash`).
/// Installed unconditionally on build 1.0.2.1 so live changes via `live.toml`
/// from `Default` to any `80..=120` FOV work mid-run without restarting.
///
/// # Safety
/// `base` is the mapped title image and no title thread runs yet.
#[cfg(windows)]
pub unsafe fn install(base: usize, build_hash: &str) -> bool {
    ensure_env_loaded();
    if !build_hash.trim().to_ascii_lowercase().starts_with(BUILD_1_0_2_1) {
        tracing::warn!("field of view: not for this build, the FOV options do nothing");
        return false;
    }
    // SAFETY: the caller's promise; the bytes are checked to be that call first.
    match unsafe {
        callhook::redirect_call(
            base + VIEWPORT_CALL_SITE,
            base + VIEWPORT_FROM_FRAME,
            making_viewport,
        )
    } {
        Ok(()) => {
            // SAFETY: the caller's image, of the build checked above.
            unsafe { vehicle::know_image(base) };
            INSTALLED.store(true, Ordering::Release);
            tracing::info!(
                third_foot = view(View::ThirdOnFoot),
                third_vehicle = view(View::ThirdVehicle),
                first_foot = view(View::FirstOnFoot),
                first_vehicle = view(View::FirstVehicle),
                "field of view: 4-view viewport hook installed (build 1.0.2.1)"
            );
            true
        }
        Err(e) => {
            tracing::warn!(error = %e, "field of view: not hooked, the FOV options do nothing");
            false
        }
    }
}

#[cfg(not(windows))]
pub unsafe fn install(_base: usize, _build_hash: &str) -> bool {
    ensure_env_loaded();
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn horizontal_at_16_by_9(vertical: f32) -> f32 {
        (2.0 * ((vertical.to_radians() / 2.0).tan() * 16.0 / 9.0).atan()).to_degrees()
    }

    #[test]
    fn the_titles_normal_view_becomes_the_width_chosen() {
        for chosen in [80.0, 100.0, 120.0] {
            let made = widened(TITLE_VERTICAL, factor_of(chosen));
            assert!(
                (horizontal_at_16_by_9(made) - chosen).abs() < 0.01,
                "{chosen}: {made}"
            );
        }
    }

    #[test]
    fn the_titles_view_is_untouched_by_default_and_never_narrowed() {
        assert_eq!(widened(TITLE_VERTICAL, factor_of(0.0)), TITLE_VERTICAL);
        assert_eq!(widened(TITLE_VERTICAL, factor_of(60.0)), TITLE_VERTICAL);
    }

    #[test]
    fn a_zoomed_view_is_widened_less_and_a_scope_not_at_all() {
        let factor = factor_of(120.0);
        assert_eq!(widened(ZOOM_VERTICAL, factor), ZOOM_VERTICAL);
        assert_eq!(widened(8.0, factor), 8.0);
        let aiming = widened(35.0, factor);
        assert!(
            aiming > 35.0 && aiming < widened(TITLE_VERTICAL, factor),
            "{aiming}"
        );
        assert!(widened(100.0, factor) <= WIDEST_VERTICAL);
    }

    #[test]
    fn the_factor_eases_between_views_and_cuts_to_a_cutscene() {
        let mut eased = Eased {
            view: None,
            factor: 1.0,
            at: None,
        };
        assert_eq!(eased.step(Some(View::ThirdOnFoot), 1.5, 0.0), 1.5);
        let next = eased.step(Some(View::ThirdVehicle), 2.0, 0.016);
        assert!(next > 1.5 && next < 2.0, "{next}");
        assert_eq!(eased.step(None, 1.0, 0.016), 1.0);
    }

    #[test]
    fn each_view_has_its_own_slot_and_live_setters_clamp_cleanly() {
        #[cfg(windows)]
        {
            assert_eq!(view_of(false, Seat::None), View::ThirdOnFoot);
            assert_eq!(view_of(false, Seat::Passenger), View::ThirdVehicle);
            assert_eq!(view_of(false, Seat::BoatDriver), View::ThirdVehicle);
            assert_eq!(view_of(true, Seat::None), View::FirstOnFoot);
            assert_eq!(view_of(true, Seat::AircraftPilot), View::FirstVehicle);
        }
        let slots = View::ALL.map(View::slot);
        assert_eq!(slots, [0, 1, 2, 3]);

        assert_eq!(parse_degrees("default"), Some(0));
        assert_eq!(parse_degrees("0"), Some(0));
        assert_eq!(parse_degrees("100"), Some(100));
        assert_eq!(parse_degrees("80"), Some(80));
        assert_eq!(parse_degrees("120"), Some(120));
        assert_eq!(parse_degrees("79"), None);
        assert_eq!(parse_degrees("121"), None);
        assert_eq!(parse_degrees("bad"), None);

        for v in View::ALL {
            set_view(v, 0);
        }
        assert!(!any_chosen());
        set_view(View::FirstOnFoot, 105);
        assert!(any_chosen());
        assert_eq!(view(View::FirstOnFoot), 105);
        set_view(View::FirstOnFoot, 50);
        assert_eq!(view(View::FirstOnFoot), 80);
        set_view(View::FirstOnFoot, 150);
        assert_eq!(view(View::FirstOnFoot), 120);
        set_view(View::FirstOnFoot, 0);
        assert!(!any_chosen());
    }
}
