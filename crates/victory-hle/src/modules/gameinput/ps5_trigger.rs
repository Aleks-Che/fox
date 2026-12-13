//! DualSense adaptive-trigger effect translation and the title's pad-apply
//! `.data` vtable slot hook (`0x65F1CF0` -> `0xC16250`, build 1.0.2.1 only).
//!
//! The Xbox build still constructs the same per-frame effect objects as the PS5
//! build (targets 0/1 rumble motors, 2 L2, 3 R2, 4 light bar); its apply method
//! simply ignores targets 2..=4. Replacing the vtable slot with [`apply_hook`]
//! forwards the call to the original apply method and decodes the L2/R2 trigger
//! effects and light bar colour into DualSense 11-byte HID payloads.
//!
//! Opt-in only: nothing is hooked unless `VICTORY_DS_TRIGGERS` is set
//! (`auto|1|2|3`) or `VICTORY_DS_LIGHTBAR=dynamic`. Guarded by both the build
//! 1.0.2.1 BLAKE3 hash prefix (`b99f876b74d4a77f`) and an exact volatile read
//! of the expected slot value (`base + 0xC16250`), so foreign builds fail-safe
//! without touching memory.
//!
//! Ported from `lobomfz/VIctory-xmem#273` (`pad_effects.rs`, `dualsense.rs`)
//! via `larp-main` (`crates/larp-hle/src/modules/gameinput/ps5_trigger.rs` and
//! `playstation.rs`), GPL-3.0-or-later.

#[cfg(windows)]
use std::ffi::c_void;
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::playstation::LIGHTBAR_DEFAULT;

/// First 16 hex digits of build 1.0.2.1's BLAKE3 hash (`game_scarlett_master.exe`).
pub(super) const BUILD_1_0_2_1: &str = "b99f876b74d4a77f";

/// Where the title's `pad` class apply lives in the 1.0.2.1 image, and the
/// `.data` vtable slot that holds it (base vtable slot 22).
pub(super) const APPLY_RVA: usize = 0x00C1_6250;
pub(super) const APPLY_SLOT_RVA: usize = 0x065F_1CF0;

/// Fallback upper bound on the mapped image when `size` is unavailable.
#[cfg(windows)]
const IMAGE_MAX: usize = 0x0B06_C200;

/// Returns `true` when `build_hash` matches build 1.0.2.1.
pub(super) fn build_matches(build_hash: &str) -> bool {
    build_hash.starts_with(BUILD_1_0_2_1)
}

/// Returns `true` when a vtable slot holds the expected original apply pointer.
pub(super) fn slot_matches_at(slot_value: usize, base: usize) -> bool {
    base.checked_add(APPLY_RVA)
        .is_some_and(|expected| slot_value == expected)
}

/// Checks whether the mapped image of `size` bytes at `base` contains
/// `APPLY_SLOT_RVA` and currently holds `base + APPLY_RVA`.
///
/// # Safety
/// `base` must point to a readable mapped image of at least `size` bytes.
pub(super) unsafe fn slot_matches_in(base: usize, size: usize) -> bool {
    let Some(end) = APPLY_SLOT_RVA.checked_add(std::mem::size_of::<usize>()) else {
        return false;
    };
    if end > size || base == 0 {
        return false;
    }
    let slot = (base + APPLY_SLOT_RVA) as *const usize;
    // SAFETY: `end <= size` verified above; caller guarantees `[base, base + size)` is readable.
    let value = unsafe { std::ptr::read_volatile(slot) };
    slot_matches_at(value, base)
}

/// PS5-style adaptive trigger effect intensity (`VICTORY_DS_TRIGGER_STRENGTH`
/// and live setter): scales resistance and vibration amplitude while keeping
/// active zones non-zero on `Weak`/`Medium` and cleanly releasing on `Off`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Intensity {
    Strong = 0,
    Medium = 1,
    Weak = 2,
    Off = 3,
}

impl Intensity {
    pub(super) fn parse(raw: Option<&str>) -> Self {
        let Some(val) = raw.map(str::trim) else {
            return Self::Strong;
        };
        if val.eq_ignore_ascii_case("off")
            || val == "0"
            || val.eq_ignore_ascii_case("false")
            || val.eq_ignore_ascii_case("none")
        {
            return Self::Off;
        }
        if val.eq_ignore_ascii_case("weak") || val.eq_ignore_ascii_case("low") {
            return Self::Weak;
        }
        if val.eq_ignore_ascii_case("medium") || val.eq_ignore_ascii_case("mid") {
            return Self::Medium;
        }
        Self::Strong
    }

    pub(super) fn from_raw(raw: u8) -> Self {
        match raw {
            1 => Self::Medium,
            2 => Self::Weak,
            3 => Self::Off,
            _ => Self::Strong,
        }
    }

    fn scale_strength(self, strength: u8) -> u8 {
        let s = strength.clamp(1, 8);
        match self {
            Self::Strong => s,
            Self::Medium => ((u16::from(s) * 2 + 1) / 3).clamp(1, 8) as u8,
            Self::Weak => ((u16::from(s) + 1) / 3).clamp(1, 8) as u8,
            Self::Off => 0,
        }
    }
}

/// Scales an encoded 11-byte DualSense trigger payload (`0x21` Feedback,
/// `0x25` Weapon, `0x26` Vibration) by `intensity`.
///
/// - `Strong` returns `effect` unchanged.
/// - `Off` returns `[0; 11]` so the pad loop releases any active trigger (`0x05`).
/// - `Medium` and `Weak` scale each active zone's `1..=8` strength while keeping
///   every active zone `>= 1` so active effects never accidentally latch at 0.
pub(super) fn scale_encoded(mut effect: [u8; 11], intensity: Intensity) -> [u8; 11] {
    if intensity == Intensity::Strong || effect[0] == 0 {
        return effect;
    }
    if intensity == Intensity::Off {
        return [0u8; 11];
    }
    match effect[0] {
        0x21 | 0x26 => {
            let active = u16::from_le_bytes([effect[1], effect[2]]);
            let packed = u32::from_le_bytes([effect[3], effect[4], effect[5], effect[6]]);
            let mut scaled = 0u32;
            for zone in 0..10 {
                if active & (1u16 << zone) != 0 {
                    let s = (((packed >> (3 * zone)) & 7) as u8) + 1;
                    let next = intensity.scale_strength(s);
                    scaled |= u32::from(next.saturating_sub(1) & 7) << (3 * zone);
                }
            }
            effect[3..7].copy_from_slice(&scaled.to_le_bytes());
        }
        0x25 => {
            let s = (effect[3] & 7) + 1;
            effect[3] = intensity.scale_strength(s).saturating_sub(1) & 7;
        }
        _ => {}
    }
    effect
}

/// A trigger effect, as the title describes it (the PS5 build's modes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Trigger {
    Off,
    /// Resistance from `position` (0-9) on, `strength` 1-8.
    Feedback {
        position: u8,
        strength: u8,
    },
    /// Resistance between `start` (2-7) and `end` (`start+1..=8`) that gives way.
    Weapon {
        start: u8,
        end: u8,
        strength: u8,
    },
    /// Vibration from `position` (0-9) on.
    Vibration {
        position: u8,
        amplitude: u8,
        frequency: u8,
    },
    /// Resistance per zone, 0-8 each.
    MultiFeedback([u8; 10]),
    /// Vibration per zone, amplitude 0-8 each, at `frequency` Hz.
    MultiVibration {
        frequency: u8,
        amplitudes: [u8; 10],
    },
    /// Resistance rising (or falling) from `start` to `end`.
    Slope {
        start: u8,
        end: u8,
        start_strength: u8,
        end_strength: u8,
    },
}

/// Encodes `effect` into the DualSense's 11-byte adaptive-trigger payload.
pub(super) fn encode(effect: Trigger) -> [u8; 11] {
    let mut out = [0u8; 11];
    let zones = |out: &mut [u8; 11], mode: u8, strengths: &[u8; 10]| {
        let (mut active, mut force) = (0u16, 0u32);
        for (i, &s) in strengths.iter().enumerate() {
            if s > 0 {
                active |= 1 << i;
                force |= u32::from((s.min(8) - 1) & 7) << (3 * i);
            }
        }
        if active == 0 {
            out[0] = 0x05;
            return;
        }
        out[0] = mode;
        out[1..3].copy_from_slice(&active.to_le_bytes());
        out[3..7].copy_from_slice(&force.to_le_bytes());
    };
    match effect {
        Trigger::Off => out[0] = 0x05,
        Trigger::Feedback { position, strength } => {
            let mut s = [0u8; 10];
            for z in s.iter_mut().skip(usize::from(position.min(9))) {
                *z = strength;
            }
            zones(&mut out, 0x21, &s);
        }
        Trigger::Weapon {
            start,
            end,
            strength,
        } => {
            let clamped_start = start.clamp(2, 7);
            let clamped_end = end.clamp(clamped_start + 1, 8);
            if strength == 0 {
                out[0] = 0x05;
            } else {
                let mask: u16 = (1 << clamped_start) | (1 << clamped_end);
                out[0] = 0x25;
                out[1..3].copy_from_slice(&mask.to_le_bytes());
                out[3] = (strength.min(8) - 1) & 7;
            }
        }
        Trigger::Vibration {
            position,
            amplitude,
            frequency,
        } => {
            let mut s = [0u8; 10];
            for z in s.iter_mut().skip(usize::from(position.min(9))) {
                *z = amplitude;
            }
            if frequency == 0 {
                out[0] = 0x05;
            } else {
                zones(&mut out, 0x26, &s);
                if out[0] == 0x26 {
                    out[9] = frequency;
                }
            }
        }
        Trigger::MultiFeedback(s) => zones(&mut out, 0x21, &s),
        Trigger::MultiVibration {
            frequency,
            amplitudes,
        } => {
            if frequency == 0 {
                out[0] = 0x05;
            } else {
                zones(&mut out, 0x26, &amplitudes);
                if out[0] == 0x26 {
                    out[9] = frequency;
                }
            }
        }
        Trigger::Slope {
            start,
            end,
            start_strength,
            end_strength,
        } => {
            let clamped_start = start.min(8);
            let clamped_end = end.clamp(clamped_start + 1, 9);
            let slope = (f32::from(end_strength) - f32::from(start_strength))
                / f32::from(clamped_end - clamped_start);
            let mut s = [0u8; 10];
            for (i, z) in s.iter_mut().enumerate() {
                let i = i as u8;
                if i >= clamped_start {
                    *z = if i <= clamped_end {
                        (f32::from(start_strength) + slope * f32::from(i - clamped_start)).round()
                            as u8
                    } else {
                        end_strength
                    };
                }
            }
            zones(&mut out, 0x21, &s);
        }
    }
    out
}

/// Decodes a title trigger effect object of `kind` with its 16 value bytes
/// (from object `+0x10`); returns `None` for non-trigger effect kinds.
pub(super) fn decode(kind: i32, v: &[u8; 16]) -> Option<Trigger> {
    Some(match kind {
        2 => Trigger::Off,
        3 => Trigger::Feedback {
            position: v[0],
            strength: v[1],
        },
        4 => Trigger::Weapon {
            start: v[0],
            end: v[1],
            strength: v[2],
        },
        5 => Trigger::Vibration {
            position: v[0],
            amplitude: v[1],
            frequency: v[2],
        },
        7 => Trigger::MultiFeedback(v[..10].try_into().ok()?),
        8 => Trigger::Slope {
            start: v[0],
            end: v[1],
            start_strength: v[2],
            end_strength: v[3],
        },
        9 => Trigger::MultiVibration {
            frequency: v[0],
            amplitudes: v[1..11].try_into().ok()?,
        },
        _ => return None,
    })
}

/// Decodes a target-4 (light bar) effect object: type 1 sets RGB from
/// `values[0..3]`, type 2 restores [`LIGHTBAR_DEFAULT`].
pub(super) fn decode_lightbar_effect(ty: i32, values: &[u8; 16]) -> Option<[u8; 3]> {
    match ty {
        1 => Some([values[0], values[1], values[2]]),
        2 => Some(LIGHTBAR_DEFAULT),
        _ => None,
    }
}

#[cfg(windows)]
static ORIGINAL: AtomicUsize = AtomicUsize::new(0);
#[cfg(windows)]
static IMAGE_BASE: AtomicUsize = AtomicUsize::new(0);
#[cfg(windows)]
static IMAGE_BOUND: AtomicUsize = AtomicUsize::new(0);
#[cfg(windows)]
static HOOK_INSTALLED: AtomicBool = AtomicBool::new(false);

/// Returns `true` if the pad-apply `.data` vtable slot hook is installed.
#[cfg(windows)]
pub(super) fn is_hooked() -> bool {
    HOOK_INSTALLED.load(Ordering::Acquire)
}

/// Replaces the title's pad-apply `.data` vtable slot (`0x65F1CF0`) with
/// [`apply_hook`], forwarding the title's PS5 adaptive-trigger and dynamic
/// light bar effects while running the original apply method untouched.
///
/// Opt-in: returns `false` without touching memory unless `VICTORY_DS_TRIGGERS`
/// (`auto|1|2|3`) or `VICTORY_DS_LIGHTBAR=dynamic` is configured.
/// Build-guarded: returns `false` if `build_hash` is not build 1.0.2.1 or the
/// slot does not hold `base + 0xC16250`.
///
/// # Safety
/// `base` must be the mapped title image of `size` bytes, and no title thread
/// may be executing yet.
#[cfg(windows)]
pub(super) unsafe fn install_hook(build_hash: &str, base: usize, size: usize) -> bool {
    use windows_sys::Win32::System::Memory::{PAGE_READWRITE, VirtualProtect};

    if !super::playstation::any_hook_wanted() {
        tracing::debug!(
            "adaptive triggers: disabled by default (set VICTORY_DS_TRIGGERS=auto|1 or VICTORY_DS_LIGHTBAR=dynamic to enable)"
        );
        return false;
    }
    if !build_matches(build_hash) {
        tracing::warn!(
            build = &build_hash[..build_hash.len().min(16)],
            "adaptive triggers: skipping hook (expected build 1.0.2.1)"
        );
        return false;
    }
    // Check slot before latching `HOOK_INSTALLED` so a bad call cannot poison later attempts.
    // SAFETY: caller promises `[base, base + size)` is mapped and readable.
    if !unsafe { slot_matches_in(base, size) } {
        tracing::warn!(
            "adaptive triggers: pad apply slot 0x{APPLY_SLOT_RVA:x} does not hold expected target; skipping hook"
        );
        return false;
    }
    if HOOK_INSTALLED.swap(true, Ordering::AcqRel) {
        return true;
    }

    super::playstation::refresh_connected_present();
    let slot = (base + APPLY_SLOT_RVA) as *mut usize;
    let original = base + APPLY_RVA;
    let mut old = 0u32;
    // SAFETY: `slot` is inside the mapped image and no title thread runs yet.
    if unsafe {
        VirtualProtect(
            slot.cast(),
            std::mem::size_of::<usize>(),
            PAGE_READWRITE,
            &mut old,
        )
    } == 0
    {
        HOOK_INSTALLED.store(false, Ordering::Release);
        tracing::warn!("adaptive triggers: could not make pad apply slot writable");
        return false;
    }
    // Store `ORIGINAL`, `IMAGE_BASE`, and `IMAGE_BOUND` before exposing `apply_hook`.
    ORIGINAL.store(original, Ordering::Release);
    IMAGE_BASE.store(base, Ordering::Release);
    IMAGE_BOUND.store(if size > 0 { size } else { IMAGE_MAX }, Ordering::Release);
    // SAFETY: writable now; original address recorded above.
    unsafe { std::ptr::write_volatile(slot, apply_hook as *const () as usize) };
    // SAFETY: restore the page's original protection.
    unsafe {
        VirtualProtect(
            slot.cast(),
            std::mem::size_of::<usize>(),
            old,
            &mut old,
        )
    };

    let active = super::playstation::triggers_enabled();
    if active {
        tracing::info!("adaptive triggers: forwarding title DualSense effects (build 1.0.2.1)");
    } else if super::playstation::triggers_hooks_enabled() {
        tracing::info!(
            "adaptive triggers: hook ready in standby (will activate when a PlayStation pad connects)"
        );
    } else {
        tracing::info!("light bar: forwarding dynamic title light bar effects (build 1.0.2.1)");
    }
    true
}

#[cfg(windows)]
unsafe extern "system" fn apply_hook(pad: *mut c_void, list: *const c_void) -> u8 {
    super::playstation::notify_pad_object(pad as usize);
    let original = ORIGINAL.load(Ordering::Acquire);
    if original == 0 {
        return 0;
    }
    // SAFETY: `ORIGINAL` holds the build's real apply method pointer verified at install.
    let original: unsafe extern "system" fn(*mut c_void, *const c_void) -> u8 =
        unsafe { std::mem::transmute(original) };
    // SAFETY: forwarded verbatim from the title's virtual call.
    let result = unsafe { original(pad, list) };
    if (super::playstation::triggers_enabled() || super::playstation::dynamic_lightbar_enabled())
        && !super::playstation::is_releasing()
    {
        let base = IMAGE_BASE.load(Ordering::Acquire);
        let bound = IMAGE_BOUND.load(Ordering::Acquire);
        if base != 0 && bound != 0 {
            // SAFETY: `list` is the title's effect list; `capture` validates every pointer.
            unsafe { capture(base, bound, list) };
        }
    }
    result
}

/// Logs each `(kind, target)` effect pair the first time the title emits it.
#[cfg(windows)]
fn note_target(ty: i32, target: u32) {
    static SEEN: std::sync::Mutex<Vec<(i32, u32)>> = std::sync::Mutex::new(Vec::new());
    let mut seen = SEEN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if seen.len() < 64 && !seen.contains(&(ty, target)) {
        seen.push((ty, target));
        tracing::info!(
            kind = ty,
            target,
            "adaptive triggers: first effect of this kind for target (0/1 motors, 2 L2, 3 R2, 4 light bar)"
        );
    }
}

/// Reads the effect objects the title built (`{ *const *const c_void, u32 }` at
/// `list`) and updates the latest hooked triggers and dynamic light bar colour.
///
/// # Safety
/// `base` is the mapped title image (`bound` bytes); `list` is the pointer
/// passed by the title to its pad apply method.
#[cfg(windows)]
unsafe fn capture(base: usize, bound: usize, list: *const c_void) {
    if list.is_null() {
        return;
    }
    // SAFETY: the title passes `{ objects: *const *const c_void, count: u32 }`.
    let objects =
        unsafe { std::ptr::read_unaligned(list.cast::<*const *const c_void>()) };
    let count = unsafe { std::ptr::read_unaligned((list as *const u8).add(8).cast::<u32>()) };
    if objects.is_null() || count == 0 || count > 64 {
        return;
    }
    let in_image = |address: usize, len: usize| {
        address >= base
            && address
                .checked_add(len)
                .is_some_and(|end| end <= base.saturating_add(bound))
    };
    let feedback = super::Feedback::current();
    let want_triggers = feedback.enabled() && super::playstation::triggers_enabled();
    let mut found = super::playstation::current_hooked_triggers();
    let mut changed_triggers = false;
    for index in 0..count as usize {
        // SAFETY: checked `objects` non-null and `count <= 64`.
        let object = unsafe { std::ptr::read_unaligned(objects.add(index)) };
        if object.is_null() {
            continue;
        }
        // SAFETY: the effect object begins with its vtable pointer.
        let vtable = unsafe { std::ptr::read_unaligned(object.cast::<usize>()) };
        if !in_image(vtable, 16) {
            continue;
        }
        // SAFETY: vtable slot 1 is the virtual type getter.
        let getter = unsafe { std::ptr::read_unaligned((vtable as *const usize).add(1)) };
        if !in_image(getter, 1) {
            continue;
        }
        // SAFETY: validated pointer inside the title image's code.
        let getter: unsafe extern "system" fn(*const c_void) -> i32 =
            unsafe { std::mem::transmute(getter) };
        // SAFETY: virtual call on the live effect object.
        let ty = unsafe { getter(object) };
        // SAFETY: effect object holds target at +0x08 and parameter bytes at +0x10..+0x20.
        let target =
            unsafe { std::ptr::read_unaligned((object as *const u8).add(8).cast::<u32>()) };
        let values =
            unsafe { std::ptr::read_unaligned((object as *const u8).add(0x10).cast::<[u8; 16]>()) };
        note_target(ty, target);

        if target == 4 {
            if let Some(colour) = decode_lightbar_effect(ty, &values) {
                super::playstation::set_title_lightbar(colour);
            }
            continue;
        }
        if !want_triggers {
            continue;
        }
        let slot = match target {
            2 => &mut found.left,
            3 => &mut found.right,
            _ => continue,
        };
        let Some(effect) = decode(ty, &values) else {
            continue;
        };
        let bytes = encode(effect);
        // Mode 0x05 clears the hooked slot so the HID loop emits one transition release.
        *slot = if bytes[0] == 0x05 { [0; 11] } else { bytes };
        changed_triggers = true;
    }
    if changed_triggers && feedback.allows() {
        super::playstation::set_hooked_triggers(found);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trigger_encodings_produce_exact_11_byte_payloads() {
        assert_eq!(encode(Trigger::Off), [5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);

        // Weapon from 2 to 6 at full strength (8 -> encoded 7).
        assert_eq!(
            encode(Trigger::Weapon {
                start: 2,
                end: 6,
                strength: 8,
            }),
            [0x25, 0x44, 0x00, 0x07, 0, 0, 0, 0, 0, 0, 0]
        );
        // Zero-strength weapon cleanly releases (0x05).
        assert_eq!(
            encode(Trigger::Weapon {
                start: 2,
                end: 6,
                strength: 0,
            }),
            [0x05, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
        );

        // Vibration from zone 4, amplitude 8, 30 Hz: zones 4..10, force 7 in each.
        let v = encode(Trigger::Vibration {
            position: 4,
            amplitude: 8,
            frequency: 30,
        });
        let force: u32 = (4..10).map(|z| 7u32 << (3 * z)).sum();
        assert_eq!(v[..3], [0x26, 0xF0, 0x03]);
        assert_eq!(u32::from_le_bytes(v[3..7].try_into().unwrap()), force);
        assert_eq!(v[9], 30);
        // Zero frequency or zero amplitude releases cleanly (never latches stiff).
        assert_eq!(
            encode(Trigger::Vibration {
                position: 0,
                amplitude: 8,
                frequency: 0,
            })[0],
            0x05
        );
        assert_eq!(
            encode(Trigger::Vibration {
                position: 0,
                amplitude: 0,
                frequency: 40,
            })[0],
            0x05
        );

        // Feedback from zone 5 at strength 3.
        let f = encode(Trigger::Feedback {
            position: 5,
            strength: 3,
        });
        assert_eq!(f[0], 0x21);
        assert_eq!(u16::from_le_bytes([f[1], f[2]]), 0b11_1110_0000);
        assert_eq!(
            u32::from_le_bytes(f[3..7].try_into().unwrap()),
            (5..10).map(|z| 2u32 << (3 * z)).sum()
        );

        // MultiFeedback per zone.
        let m = encode(Trigger::MultiFeedback([0, 0, 0, 0, 0, 0, 2, 3, 2, 2]));
        assert_eq!(m[0], 0x21);
        assert_eq!(u16::from_le_bytes([m[1], m[2]]), 0b11_1100_0000);
        assert_eq!(encode(Trigger::MultiFeedback([0; 10]))[0], 0x05);

        // MultiVibration: zones 7 and 8 at amplitudes 2 and 8, 40 Hz.
        let mv = encode(Trigger::MultiVibration {
            frequency: 40,
            amplitudes: [0, 0, 0, 0, 0, 0, 0, 2, 8, 0],
        });
        assert_eq!(mv[..3], [0x26, 0x80, 0x01]);
        assert_eq!(
            u32::from_le_bytes(mv[3..7].try_into().unwrap()),
            (1 << 21) | (7 << 24)
        );
        assert_eq!(mv[9], 40);
        assert_eq!(
            encode(Trigger::MultiVibration {
                frequency: 0,
                amplitudes: [8; 10],
            })[0],
            0x05
        );

        // Slope from 1 to 8 over zones 0..=7 (holds 8 on zones 8..=9).
        let s = encode(Trigger::Slope {
            start: 0,
            end: 7,
            start_strength: 1,
            end_strength: 8,
        });
        assert_eq!(s[0], 0x21);
        assert_eq!(u16::from_le_bytes([s[1], s[2]]), 0x3FF);
        let packed = u32::from_le_bytes(s[3..7].try_into().unwrap());
        assert_eq!(packed & 7, 0); // zone 0 -> strength 1 -> encoded 0
        assert_eq!((packed >> (3 * 7)) & 7, 7); // zone 7 -> strength 8 -> encoded 7
        assert_eq!((packed >> (3 * 9)) & 7, 7); // zone 9 -> holds end_strength 8
    }

    #[test]
    fn title_effect_objects_decode_all_supported_kinds() {
        let mut v = [0u8; 16];
        assert_eq!(decode(2, &v), Some(Trigger::Off));

        v[..2].copy_from_slice(&[3, 6]);
        assert_eq!(
            decode(3, &v),
            Some(Trigger::Feedback {
                position: 3,
                strength: 6,
            })
        );

        v[..3].copy_from_slice(&[2, 6, 8]);
        assert_eq!(
            decode(4, &v),
            Some(Trigger::Weapon {
                start: 2,
                end: 6,
                strength: 8,
            })
        );

        v[..3].copy_from_slice(&[4, 7, 35]);
        assert_eq!(
            decode(5, &v),
            Some(Trigger::Vibration {
                position: 4,
                amplitude: 7,
                frequency: 35,
            })
        );

        let mut mf = [0u8; 16];
        mf[..10].copy_from_slice(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 1]);
        assert_eq!(
            decode(7, &mf),
            Some(Trigger::MultiFeedback([0, 1, 2, 3, 4, 5, 6, 7, 8, 1]))
        );

        v[..4].copy_from_slice(&[1, 6, 2, 7]);
        assert_eq!(
            decode(8, &v),
            Some(Trigger::Slope {
                start: 1,
                end: 6,
                start_strength: 2,
                end_strength: 7,
            })
        );

        let mut mv = [0u8; 16];
        mv[0] = 30;
        mv[8] = 4;
        mv[9] = 8;
        assert_eq!(
            decode(9, &mv),
            Some(Trigger::MultiVibration {
                frequency: 30,
                amplitudes: [0, 0, 0, 0, 0, 0, 0, 4, 8, 0],
            })
        );

        assert_eq!(decode(0, &v), None);
        assert_eq!(decode(1, &v), None);
        assert_eq!(decode(6, &v), None);
        assert_eq!(decode(99, &v), None);
    }

    #[test]
    fn lightbar_effect_objects_decode_rgb_and_default_reset() {
        let mut v = [0u8; 16];
        v[..3].copy_from_slice(&[0xF3, 0x30, 0xD9]);
        assert_eq!(decode_lightbar_effect(1, &v), Some([0xF3, 0x30, 0xD9]));
        assert_eq!(decode_lightbar_effect(2, &v), Some(LIGHTBAR_DEFAULT));
        assert_eq!(decode_lightbar_effect(3, &v), None);
    }

    #[test]
    fn intensity_parser_trims_and_scales_encoded_effects() {
        assert_eq!(Intensity::parse(None), Intensity::Strong);
        assert_eq!(Intensity::parse(Some("strong ")), Intensity::Strong);
        assert_eq!(Intensity::parse(Some(" Medium ")), Intensity::Medium);
        assert_eq!(Intensity::parse(Some("mid")), Intensity::Medium);
        assert_eq!(Intensity::parse(Some("weak")), Intensity::Weak);
        assert_eq!(Intensity::parse(Some(" LOW ")), Intensity::Weak);
        assert_eq!(Intensity::parse(Some("off ")), Intensity::Off);
        assert_eq!(Intensity::parse(Some("0 ")), Intensity::Off);
        assert_eq!(Intensity::from_raw(0), Intensity::Strong);
        assert_eq!(Intensity::from_raw(1), Intensity::Medium);
        assert_eq!(Intensity::from_raw(2), Intensity::Weak);
        assert_eq!(Intensity::from_raw(3), Intensity::Off);
        assert_eq!(Intensity::from_raw(99), Intensity::Strong);

        // Weapon strength 8 (encoded 7): Strong=7, Medium=4 (strength 5), Weak=2 (strength 3), Off=released.
        let weapon = encode(Trigger::Weapon {
            start: 2,
            end: 6,
            strength: 8,
        });
        assert_eq!(scale_encoded(weapon, Intensity::Strong), weapon);
        assert_eq!(scale_encoded(weapon, Intensity::Medium)[3], 4);
        assert_eq!(scale_encoded(weapon, Intensity::Weak)[3], 2);
        assert_eq!(scale_encoded(weapon, Intensity::Off), [0u8; 11]);

        // Multi-zone vibration preserves active mask and frequency while keeping active zones >= 1.
        let vib = encode(Trigger::MultiVibration {
            frequency: 42,
            amplitudes: [0, 0, 0, 0, 0, 0, 0, 2, 8, 0],
        });
        let med = scale_encoded(vib, Intensity::Medium);
        assert_eq!(med[0], 0x26);
        assert_eq!(&med[1..3], &vib[1..3]);
        assert_eq!(med[9], 42);
        let med_packed = u32::from_le_bytes(med[3..7].try_into().unwrap());
        assert_eq!((med_packed >> 21) & 7, 0); // strength 2 -> 1 (encoded 0)
        assert_eq!((med_packed >> 24) & 7, 4); // strength 8 -> 5 (encoded 4)

        let weak = scale_encoded(vib, Intensity::Weak);
        let weak_packed = u32::from_le_bytes(weak[3..7].try_into().unwrap());
        assert_eq!((weak_packed >> 21) & 7, 0); // active zone stays >= 1
        assert_eq!((weak_packed >> 24) & 7, 2); // strength 8 -> 3 (encoded 2)
    }

    #[test]
    fn build_hash_and_slot_guards_reject_foreign_builds() {
        assert!(build_matches(
            "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93"
        ));
        assert!(build_matches(BUILD_1_0_2_1));
        assert!(!build_matches("0000000000000000"));
        assert!(!build_matches(""));

        let base = 0x1_4000_0000usize;
        assert!(slot_matches_at(base + APPLY_RVA, base));
        assert!(!slot_matches_at(base + APPLY_RVA + 1, base));
        assert!(!slot_matches_at(0, base));

        // Too-small image buffer is refused without dereferencing out-of-bounds memory.
        let tiny = [0u8; 64];
        // SAFETY: `tiny` is readable for 64 bytes; `slot_matches_in` checks `APPLY_SLOT_RVA + 8 <= size`.
        assert!(!unsafe { slot_matches_in(tiny.as_ptr() as usize, tiny.len()) });
        // SAFETY: zero base is refused before any read.
        assert!(!unsafe { slot_matches_in(0, usize::MAX) });
    }
}
