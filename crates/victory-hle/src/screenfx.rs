//! Zero-shader screen effects toggle for build 1.0.2.1: vignette, film grain,
//! and lens flares.
//!
//! Ported from `larp-main` (`crates/larp-hle/src/screenfx.rs`, GPL-3.0-or-later).
//!
//! Once a frame the title builds its post-processing settings from the frame's
//! time-of-day values (one `f32` per variable) and the vignettes requested for
//! that frame. The one call that does it (`0x0162_dda4 -> 0x0162_ddb0`) is
//! redirected: with an effect turned off, its values are neutralized before the
//! call and restored when it returns, so nothing else the title does with them
//! changes — and toggling off and back on mid-run restores everything cleanly
//! with zero shader modification and zero shader cache invalidation.
//!
//! Made to do nothing when turned off (`false`):
//! - **Vignette (`VICTORY_VIGNETTE=0`)**: `postfx_vignette_intensity` (`0x2e5`)
//!   -> `0.0`, the screen gradient (`postfx_grad_*` ranges `0x2af..+9`,
//!   `0x2bb..+6`, `0x2c5..+9`, `0x2d1..+6`) -> `1.0`, and both requested
//!   vignette tables (`VIGNETTE_TABLES = [0x0765_9a80, 0x0765_9b90]`) cleared
//!   for the duration of the builder call.
//! - **Film grain (`VICTORY_FILM_GRAIN=0`)**: `postfx_noise` (`0x28f`) -> `0.0`.
//! - **Lens flares (`VICTORY_LENS_FLARES=0`)**: `postfx_lens_flares_intensity`
//!   (`0x33c`) -> `0.0`.
//!
//! All three default to `true` (ON): when all are ON, the hook performs a
//! single relaxed atomic load and returns immediately without touching
//! `after_stub`.

#[cfg(windows)]
use std::cell::RefCell;
use std::sync::Once;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[cfg(windows)]
use victory_loader::callhook::{self, Regs};

/// The first 16 hex digits of build 1.0.2.1's BLAKE3 hash.
const BUILD_1_0_2_1: &str = "b99f876b74d4a77f";

/// `0x14162dda4: call 0x14162ddb0`, the post-processing settings built.
#[cfg(windows)]
const BUILD_CALL_SITE: usize = 0x0162_dda4;
#[cfg(windows)]
const BUILDER: usize = 0x0162_ddb0;
/// The frame's values, one `f32` per variable, by the variable's index.
#[cfg(windows)]
const VALUES: usize = 0x0ab4_8d40;
/// The vignettes asked for: two tables, each four entries of `0x40` bytes
/// from `+0x10`.
#[cfg(windows)]
const VIGNETTE_TABLES: [usize; 2] = [0x0765_9a80, 0x0765_9b90];

/// Variables as `(first_index, count, neutral_value)`.
type Neutral = (usize, usize, f32);

const VIGNETTE: &[Neutral] = &[
    // postfx_vignette_intensity
    (0x2e5, 1, 0.0),
    // The screen gradient from top to bottom: its colours, their factors.
    (0x2af, 9, 1.0),
    (0x2bb, 6, 1.0),
    // And from side to side.
    (0x2c5, 9, 1.0),
    (0x2d1, 6, 1.0),
];

/// `postfx_noise`.
const FILM_GRAIN: &[Neutral] = &[(0x28f, 1, 0.0)];
/// `postfx_lens_flares_intensity`.
const LENS_FLARES: &[Neutral] = &[(0x33c, 1, 0.0)];

/// A title screen effect toggled without modifying shaders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    Vignette = 0,
    FilmGrain = 1,
    LensFlares = 2,
}

impl Effect {
    pub const ALL: [Effect; 3] = [Effect::Vignette, Effect::FilmGrain, Effect::LensFlares];

    /// The variables that leave this effect out, and their neutral values.
    const fn neutral(self) -> &'static [Neutral] {
        match self {
            Effect::Vignette => VIGNETTE,
            Effect::FilmGrain => FILM_GRAIN,
            Effect::LensFlares => LENS_FLARES,
        }
    }

    const fn env_var(self) -> &'static str {
        match self {
            Effect::Vignette => "VICTORY_VIGNETTE",
            Effect::FilmGrain => "VICTORY_FILM_GRAIN",
            Effect::LensFlares => "VICTORY_LENS_FLARES",
        }
    }
}

/// Whether each effect is enabled (`true` = ON, stock title look; `false` = neutralized).
static ENABLED: [AtomicBool; 3] = [
    AtomicBool::new(true),
    AtomicBool::new(true),
    AtomicBool::new(true),
];
/// Single fast-path flag: `false` when all effects are ON, so `building` exits
/// after one relaxed load without touching `after_stub`.
static ANY_OFF: AtomicBool = AtomicBool::new(false);
static EXPLICIT: [AtomicBool; 3] = [
    AtomicBool::new(false),
    AtomicBool::new(false),
    AtomicBool::new(false),
];
static ENV_LOADED: Once = Once::new();
static INSTALLED: AtomicBool = AtomicBool::new(false);
#[cfg(windows)]
static BASE: AtomicUsize = AtomicUsize::new(0);
#[cfg(windows)]
static RETURN_STUB: AtomicUsize = AtomicUsize::new(0);

/// What [`drop_vignettes`] saves from one vignette entry: enabled (`+0x18`) and
/// strength (`+0x30`).
type Dropped = (u64, f32);

/// While the builder runs: what to put back when it returns.
#[cfg(windows)]
struct UnderWay {
    back: u64,
    values: Vec<(usize, f32)>,
    vignettes: Option<[[Dropped; 4]; 2]>,
}

#[cfg(windows)]
thread_local! {
    static UNDER_WAY: RefCell<UnderWay> = const {
        RefCell::new(UnderWay {
            back: 0,
            values: Vec::new(),
            vignettes: None,
        })
    };
}

fn parse_on_off(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "on" | "true" | "yes" | "default" => Some(true),
        "0" | "off" | "false" | "no" => Some(false),
        _ => None,
    }
}

fn refresh_any_off() {
    let any_off = ENABLED.iter().any(|e| !e.load(Ordering::Acquire));
    ANY_OFF.store(any_off, Ordering::Release);
}

fn ensure_env_loaded() {
    ENV_LOADED.call_once(|| {
        for effect in Effect::ALL {
            let slot = effect as usize;
            if EXPLICIT[slot].load(Ordering::Acquire) {
                continue;
            }
            if let Ok(raw) = std::env::var(effect.env_var()) {
                match parse_on_off(&raw) {
                    Some(on) => ENABLED[slot].store(on, Ordering::Release),
                    None => tracing::warn!(
                        var = effect.env_var(),
                        value = raw,
                        "screen effects: ignoring invalid boolean value"
                    ),
                }
            }
        }
        refresh_any_off();
    });
}

fn set_enabled(effect: Effect, on: bool) {
    let slot = effect as usize;
    EXPLICIT[slot].store(true, Ordering::Release);
    ENABLED[slot].store(on, Ordering::Release);
    refresh_any_off();
}

/// Enables (`true`, default) or disables (`false`) title vignette & screen gradient.
pub fn set_vignette(on: bool) {
    set_enabled(Effect::Vignette, on);
}

/// Enables (`true`, default) or disables (`false`) title film grain (`postfx_noise`).
pub fn set_film_grain(on: bool) {
    set_enabled(Effect::FilmGrain, on);
}

/// Enables (`true`, default) or disables (`false`) title lens flares.
pub fn set_lens_flares(on: bool) {
    set_enabled(Effect::LensFlares, on);
}

/// Returns whether vignette is currently enabled (`true` = stock title look).
pub fn vignette() -> bool {
    ensure_env_loaded();
    ENABLED[Effect::Vignette as usize].load(Ordering::Acquire)
}

/// Returns whether film grain is currently enabled (`true` = stock title look).
pub fn film_grain() -> bool {
    ensure_env_loaded();
    ENABLED[Effect::FilmGrain as usize].load(Ordering::Acquire)
}

/// Returns whether lens flares are currently enabled (`true` = stock title look).
pub fn lens_flares() -> bool {
    ensure_env_loaded();
    ENABLED[Effect::LensFlares as usize].load(Ordering::Acquire)
}

/// Whether the build 1.0.2.1 screen-effects hook is installed.
pub fn installed() -> bool {
    INSTALLED.load(Ordering::Acquire)
}

/// The effects of `off` (indexed by [`Effect::ALL`]) that are neutralized.
fn left_out(off: [bool; 3]) -> impl Iterator<Item = Effect> {
    Effect::ALL.into_iter().filter(move |&e| off[e as usize])
}

/// Writes the neutral values of `neutral` over `values`, saving what was there.
///
/// # Safety
/// `values` must point to the title's timecycle float array covering every index named.
unsafe fn neutralise(values: *mut f32, neutral: &[Neutral], saved: &mut Vec<(usize, f32)>) {
    let base = values as usize;
    for &(first, count, to) in neutral {
        for index in first..first + count {
            let at = base + index * size_of::<f32>();
            #[cfg(windows)]
            // SAFETY: title's timecycle `.data` array, guarded through `memcheck`.
            unsafe {
                if let Some(was) = crate::memcheck::read::<f32>(at)
                    && crate::memcheck::write::<f32>(at, to)
                {
                    saved.push((index, was));
                }
            }
            #[cfg(not(windows))]
            // SAFETY: caller's array.
            unsafe {
                saved.push((index, (at as *const f32).read()));
                (at as *mut f32).write(to);
            }
        }
    }
}

/// Restores the values saved by [`neutralise`].
///
/// # Safety
/// As [`neutralise`], with what it saved.
unsafe fn put_back(values: *mut f32, saved: &mut Vec<(usize, f32)>) {
    let base = values as usize;
    while let Some((index, was)) = saved.pop() {
        let at = base + index * size_of::<f32>();
        #[cfg(windows)]
        // SAFETY: title's timecycle `.data` array, guarded through `memcheck`.
        unsafe {
            let _ = crate::memcheck::write::<f32>(at, was);
        }
        #[cfg(not(windows))]
        // SAFETY: caller's array.
        unsafe {
            (at as *mut f32).write(was);
        }
    }
}

/// Clears each of a vignette table's four entries (enabled `+0x18`, strength `+0x30`),
/// returning their original values for [`restore_vignettes`].
///
/// # Safety
/// `table` must point to a `0x110`-byte vignette table.
unsafe fn drop_vignettes(table: *mut u8) -> [Dropped; 4] {
    let base = table as usize;
    let mut were = [(0u64, 0.0f32); 4];
    for (n, was) in were.iter_mut().enumerate() {
        let entry = base + 0x10 + n * 0x40;
        #[cfg(windows)]
        // SAFETY: title's vignette table in `.data`, guarded through `memcheck`.
        unsafe {
            let enabled = crate::memcheck::read::<u64>(entry + 0x18).unwrap_or(0);
            let strength = crate::memcheck::read::<f32>(entry + 0x30).unwrap_or(0.0);
            *was = (enabled, strength);
            let _ = crate::memcheck::write::<u64>(entry + 0x18, 0);
            let _ = crate::memcheck::write::<f32>(entry + 0x30, 0.0);
        }
        #[cfg(not(windows))]
        // SAFETY: entries lie inside the caller's `0x110`-byte table.
        unsafe {
            let e = entry as *mut u8;
            *was = (
                e.add(0x18).cast::<u64>().read_unaligned(),
                e.add(0x30).cast::<f32>().read_unaligned(),
            );
            e.add(0x18).cast::<u64>().write_unaligned(0);
            e.add(0x30).cast::<f32>().write_unaligned(0.0);
        }
    }
    were
}

/// Restores a vignette table's four entries saved by [`drop_vignettes`].
///
/// # Safety
/// `table` must point to a `0x110`-byte vignette table.
unsafe fn restore_vignettes(table: *mut u8, were: &[Dropped; 4]) {
    let base = table as usize;
    for (n, &(enabled, strength)) in were.iter().enumerate() {
        let entry = base + 0x10 + n * 0x40;
        #[cfg(windows)]
        // SAFETY: title's vignette table in `.data`, guarded through `memcheck`.
        unsafe {
            let _ = crate::memcheck::write::<u64>(entry + 0x18, enabled);
            let _ = crate::memcheck::write::<f32>(entry + 0x30, strength);
        }
        #[cfg(not(windows))]
        // SAFETY: entries lie inside the caller's `0x110`-byte table.
        unsafe {
            let e = entry as *mut u8;
            e.add(0x18).cast::<u64>().write_unaligned(enabled);
            e.add(0x30).cast::<f32>().write_unaligned(strength);
        }
    }
}

/// Before the builder: neutralize every disabled effect and hijack the return
/// address to [`built`] so the title's originals are restored immediately after.
#[cfg(windows)]
unsafe extern "C" fn building(regs: *mut Regs) {
    // Zero-overhead fast path when all three effects are ON (default).
    if !ANY_OFF.load(Ordering::Relaxed) {
        return;
    }
    let off = Effect::ALL.map(|e| !ENABLED[e as usize].load(Ordering::Acquire));
    let base = BASE.load(Ordering::Acquire);
    let stub = RETURN_STUB.load(Ordering::Acquire);
    if off == [false; 3] || base == 0 || stub == 0 {
        return;
    }
    let values = (base + VALUES) as *mut f32;
    let _ = std::panic::catch_unwind(|| {
        UNDER_WAY.with_borrow_mut(|under_way| {
            // SAFETY: build 1.0.2.1 `.data` tables verified at install; every access
            // goes through `memcheck`. `regs` is `callhook`'s saved registers.
            unsafe {
                for effect in left_out(off) {
                    neutralise(values, effect.neutral(), &mut under_way.values);
                }
                if off[Effect::Vignette as usize] {
                    under_way.vignettes = Some(
                        VIGNETTE_TABLES.map(|table| drop_vignettes((base + table) as *mut u8)),
                    );
                }
                under_way.back = (*regs).ret;
                (*regs).ret = stub as u64;
            }
        });
    });
}

/// The builder returned: restore the title's timecycle values and vignette tables.
#[cfg(windows)]
unsafe extern "C" fn built(_rax: u64, back_to: *mut u64) {
    UNDER_WAY.with_borrow_mut(|under_way| {
        let base = BASE.load(Ordering::Acquire);
        // SAFETY: `back_to` is `callhook::after_stub`'s return-address slot;
        // timecycle/table writes are guarded via `memcheck`.
        unsafe {
            if base != 0 {
                put_back((base + VALUES) as *mut f32, &mut under_way.values);
                if let Some(were) = under_way.vignettes.take() {
                    for (table, were) in VIGNETTE_TABLES.into_iter().zip(&were) {
                        restore_vignettes((base + table) as *mut u8, were);
                    }
                }
            }
            *back_to = under_way.back;
        }
    });
}

/// Redirects the call that builds post-processing settings on build 1.0.2.1
/// (`build_hash`). Installed unconditionally on build 1.0.2.1 so live toggling
/// via `live.toml` works instantaneously with zero shader cache invalidation.
///
/// # Safety
/// `base` is the mapped title image and no title thread runs yet.
#[cfg(windows)]
pub unsafe fn install(base: usize, build_hash: &str) -> bool {
    ensure_env_loaded();
    if !build_hash.trim().to_ascii_lowercase().starts_with(BUILD_1_0_2_1) {
        tracing::warn!(
            "screen effects: not for this build, the vignette, film grain and lens flares options do nothing"
        );
        return false;
    }
    let stub = match callhook::after_stub(built) {
        Ok(stub) => stub,
        Err(e) => {
            tracing::warn!(
                error = %e,
                "screen effects: no return stub, vignette/film grain/lens flares stay stock"
            );
            return false;
        }
    };
    BASE.store(base, Ordering::Release);
    RETURN_STUB.store(stub, Ordering::Release);
    // SAFETY: the caller's promise; `redirect_call` verifies the 5-byte call first.
    match unsafe { callhook::redirect_call(base + BUILD_CALL_SITE, base + BUILDER, building) } {
        Ok(()) => {
            INSTALLED.store(true, Ordering::Release);
            tracing::info!(
                vignette = vignette(),
                film_grain = film_grain(),
                lens_flares = lens_flares(),
                "screen effects: zero-shader hook installed (build 1.0.2.1)"
            );
            true
        }
        Err(e) => {
            RETURN_STUB.store(0, Ordering::Release);
            tracing::warn!(
                error = %e,
                "screen effects: not hooked, vignette/film grain/lens flares stay stock"
            );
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

    fn values() -> Vec<f32> {
        (0..0x580).map(|i| i as f32 * 0.25 + 3.0).collect()
    }

    #[test]
    fn only_the_vignettes_values_change_and_all_come_back() {
        let before = values();
        let mut now = before.clone();
        let mut saved = Vec::new();
        // SAFETY: an array holding every index named.
        unsafe { neutralise(now.as_mut_ptr(), VIGNETTE, &mut saved) };
        assert_eq!(before.iter().zip(&now).filter(|(a, b)| a != b).count(), 31);
        // SAFETY: as above.
        unsafe { put_back(now.as_mut_ptr(), &mut saved) };
        assert_eq!(now, before);
        assert!(saved.is_empty());
    }

    #[test]
    fn each_effect_changes_its_own_variables_and_no_other_effects() {
        let before = values();
        let mut changed_by_any = Vec::new();
        for effect in Effect::ALL {
            let mut now = before.clone();
            let mut saved = Vec::new();
            // SAFETY: an array holding every index named.
            unsafe { neutralise(now.as_mut_ptr(), effect.neutral(), &mut saved) };
            let changed: Vec<usize> = (0..now.len()).filter(|&i| now[i] != before[i]).collect();
            assert!(!changed.is_empty(), "{effect:?} changes nothing");
            for i in &changed {
                assert!(
                    !changed_by_any.contains(i),
                    "{effect:?} shares variable {i:#x}"
                );
            }
            changed_by_any.extend(changed);
            // SAFETY: as above.
            unsafe { put_back(now.as_mut_ptr(), &mut saved) };
            assert_eq!(now, before, "{effect:?}");
        }
    }

    #[test]
    fn the_grain_and_the_flares_are_one_variable_each_made_zero() {
        assert_eq!(Effect::FilmGrain.neutral(), &[(0x28f, 1, 0.0)]);
        assert_eq!(Effect::LensFlares.neutral(), &[(0x33c, 1, 0.0)]);
    }

    #[test]
    fn several_effects_off_together_all_come_back() {
        let before = values();
        let mut now = before.clone();
        let mut saved = Vec::new();
        let off = [true, false, true];
        assert_eq!(
            left_out(off).collect::<Vec<_>>(),
            [Effect::Vignette, Effect::LensFlares]
        );
        for effect in left_out(off) {
            // SAFETY: an array holding every index named.
            unsafe { neutralise(now.as_mut_ptr(), effect.neutral(), &mut saved) };
        }
        assert_eq!(now[0x33c], 0.0);
        assert_eq!(now[0x28f], before[0x28f], "the grain stays");
        // SAFETY: as above.
        unsafe { put_back(now.as_mut_ptr(), &mut saved) };
        assert_eq!(now, before);
        assert_eq!(
            left_out([false; 3]).count(),
            0,
            "nothing is left out by default"
        );
    }

    #[test]
    fn live_setters_update_any_off_fast_path_and_restore_defaults() {
        for (n, effect) in Effect::ALL.into_iter().enumerate() {
            assert_eq!(effect as usize, n);
        }
        assert_eq!(ENABLED.len(), Effect::ALL.len());

        set_vignette(true);
        set_film_grain(true);
        set_lens_flares(true);
        assert!(!ANY_OFF.load(Ordering::Acquire));
        assert!(vignette() && film_grain() && lens_flares());

        set_film_grain(false);
        assert!(ANY_OFF.load(Ordering::Acquire));
        assert!(vignette() && !film_grain() && lens_flares());

        set_vignette(false);
        set_lens_flares(false);
        assert!(!vignette() && !film_grain() && !lens_flares());

        set_vignette(true);
        set_film_grain(true);
        set_lens_flares(true);
        assert!(!ANY_OFF.load(Ordering::Acquire));
    }

    #[test]
    fn each_vignette_of_a_table_is_dropped() {
        let mut table = [0xAAu8; 0x110];
        // SAFETY: a table's size.
        unsafe { drop_vignettes(table.as_mut_ptr()) };
        for n in 0..4 {
            let entry = 0x10 + n * 0x40;
            assert_eq!(table[entry + 0x18..entry + 0x20], [0; 8]);
            assert_eq!(table[entry + 0x30..entry + 0x34], [0; 4]);
        }
        assert_eq!(table.iter().filter(|&&b| b == 0).count(), 4 * 12);
    }

    #[test]
    fn the_vignettes_dropped_come_back_as_the_title_had_them() {
        let mut table: Vec<u8> = (0..0x110u32).map(|i| (i * 7 + 1) as u8).collect();
        let before = table.clone();
        // SAFETY: a table's size.
        let were = unsafe { drop_vignettes(table.as_mut_ptr()) };
        assert_ne!(table, before);
        assert_eq!(
            were[1].0,
            u64::from_le_bytes(before[0x68..0x70].try_into().unwrap())
        );
        // SAFETY: as above.
        unsafe { restore_vignettes(table.as_mut_ptr(), &were) };
        assert_eq!(table, before);
    }
}
