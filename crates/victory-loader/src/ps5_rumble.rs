//! Ported from larp-main (crates/larp-loader/src/ps5_rumble.rs, GPL-3.0-or-later,
//! VIscosity / Darner / lobomfz lineage).
//!
//! Single-strength rumble with the PS5 build's motor curve.
//!
//! The title's pad manager holds two rumble emitters: one with a level per
//! motor and one with a single strength that it splits between the motors.
//! Both builds keep the first as it is. They split the single strength
//! differently: the Xbox build (`0x1441c5e30`, with `0x1443a2ba0`) uses a curve
//! for its own motors, the PS5 build (`sub_8B31570`) one for the DualSense's.
//! With strength `v` in [0, 1]:
//!
//! - PS5: below 0.1 only the small motor runs, at `5.8333 v + 0.41667`; from
//!   0.1 the large motor runs at `0.925 v + 0.075`, and from 0.9 the small
//!   motor also runs at full;
//! - Xbox: the small motor runs at `0.996 v + 0.004` (full from 0.9); from
//!   0.5 the large motor also runs, at `0.8 v + 0.2`.
//!
//! This replaces the Xbox emitter's table entry: it splits the strength as
//! the PS5 does and hands the result to the title's two-motor emitter
//! (`0x140c16170`), as the Xbox emitter does with its own split. Opt-in: it is
//! placed only when explicitly installed and stays in transparent passthrough
//! while `ACTIVE` is false.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// The single-strength emitter's table entry and the emitter in it (Series X 1.0.2.1).
const SLOT: usize = 0x619_4e18;
const SINGLE: usize = 0x41c_5e30;
/// The two-motor emitter and its object's table (as the Xbox emitter uses).
const DUAL: usize = 0xc1_6170;
const DUAL_TABLE: usize = 0x65b_4c68;

type Single = extern "system" fn(*const u8, usize, usize);
type Dual = extern "system" fn(*mut u8, usize, usize);

static BASE: AtomicUsize = AtomicUsize::new(0);
/// Original Xbox emitter address read from the table slot before replacing it.
static ORIGINAL: AtomicUsize = AtomicUsize::new(0);
/// Whether the PS5 split curve is currently active. When false, [`single`]
/// delegates to the original Xbox emitter unchanged.
static ACTIVE: AtomicBool = AtomicBool::new(false);

/// Enables or disables the PS5 rumble curve at runtime (e.g. when a
/// PlayStation pad connects or disconnects after startup).
pub fn set_active(on: bool) {
    ACTIVE.store(on, Ordering::Relaxed);
}

/// The PS5's split of strength `x`: (large motor, target 0; small motor,
/// target 1). Levels above 1 are full.
pub(crate) fn split(x: f32) -> (f32, f32) {
    let v = if x.is_nan() || x < 0.0 {
        0.0
    } else {
        x.min(1.0)
    };
    if v == 0.0 {
        (0.0, 0.0)
    } else if v < 0.1 {
        (0.0, v * 5.833_333_5 + 0.416_666_7)
    } else if v < 0.9 {
        (v * 0.925 + 0.075, 0.0)
    } else {
        (v * 0.925 + 0.075, 1.0)
    }
}

extern "system" fn single(this: *const u8, arg: usize, sink: usize) {
    let base = BASE.load(Ordering::Relaxed);
    if !ACTIVE.load(Ordering::Relaxed) {
        let orig = ORIGINAL.load(Ordering::Acquire);
        if orig != 0 {
            // SAFETY: the original Xbox single-strength emitter read from `SLOT`.
            let original: Single = unsafe { std::mem::transmute(orig) };
            original(this, arg, sink);
        }
        return;
    }
    if sink == 0 || this.is_null() {
        return;
    }
    // SAFETY: `this` is the title's single-strength emitter object (strength
    // at +0x10, its id at +8, as the Xbox emitter reads them); the object
    // built here is what the Xbox emitter builds for the two-motor emitter.
    unsafe {
        let strength = std::ptr::read_unaligned(this.add(0x10) as *const f32);
        let (large, small) = split(strength);
        let mut dual = [0u8; 0x18];
        dual[..8].copy_from_slice(&(base + DUAL_TABLE).to_le_bytes());
        dual[8..12].copy_from_slice(&std::ptr::read_unaligned(this.add(8) as *const [u8; 4]));
        dual[0x10..0x14].copy_from_slice(&small.to_le_bytes());
        dual[0x14..0x18].copy_from_slice(&large.to_le_bytes());
        let emit: Dual = std::mem::transmute(base + DUAL);
        emit(dual.as_mut_ptr(), arg, sink);
    }
}

/// Points the single-strength emitter's table entry at [`single`], checking
/// that the table slot holds the expected build 1.0.2.1 emitter before writing.
/// Returns `true` if installed, `false` if the build or slot did not match
/// (leaving the image untouched).
///
/// # Safety
/// The image of `size` bytes at `base` stays mapped and nothing of it runs yet.
#[cfg(windows)]
pub unsafe fn install(base: usize, size: usize, active: bool) -> bool {
    // SAFETY: forwarded from caller.
    unsafe { install_at(base, size, SLOT, base.wrapping_add(SINGLE), active) }
}

/// Like [`install`], additionally gated by the Series X 1.0.2.1 BLAKE3 prefix
/// so another build is refused before any image address is read.
///
/// # Safety
/// The image of `size` bytes at `base` stays mapped and nothing of it runs yet.
#[cfg(windows)]
pub unsafe fn install_for_build(hash: &str, base: usize, size: usize, active: bool) -> bool {
    if !hash.starts_with(crate::BUILD_1_0_2_1) {
        return false;
    }
    // SAFETY: forwarded from caller.
    unsafe { install(base, size, active) }
}

#[cfg(windows)]
unsafe fn install_at(
    base: usize,
    size: usize,
    slot_rva: usize,
    expected_emitter: usize,
    active: bool,
) -> bool {
    use windows_sys::Win32::System::Memory::{PAGE_READWRITE, VirtualProtect};
    if slot_rva.checked_add(8).is_none_or(|end| end > size) {
        return false;
    }
    let at = (base + slot_rva) as *mut usize;
    // SAFETY: inside the mapped image (checked above); nothing runs yet.
    unsafe {
        if *at != expected_emitter {
            tracing::warn!(
                "PS5 rumble curve: not installed, the table entry is not the expected emitter (another build?)"
            );
            return false;
        }
        let mut old = 0;
        if VirtualProtect(at as *const _, 8, PAGE_READWRITE, &mut old) == 0 {
            tracing::warn!("PS5 rumble curve: not installed, the table would not become writable");
            return false;
        }
        BASE.store(base, Ordering::Relaxed);
        ORIGINAL.store(expected_emitter, Ordering::Release);
        ACTIVE.store(active, Ordering::Relaxed);
        *at = single as *const () as usize;
        VirtualProtect(at as *const _, 8, old, &mut old);
    }
    if active {
        tracing::info!(
            "PS5 rumble curve: single-strength rumble is split between the motors as on the PS5"
        );
    } else {
        tracing::debug!("PS5 rumble curve: hook placed in standby until a PlayStation pad connects");
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ps5_split() {
        assert_eq!(split(0.0), (0.0, 0.0));
        assert_eq!(split(-1.0), (0.0, 0.0));
        assert_eq!(split(f32::NAN), (0.0, 0.0));
        let (l, s) = split(0.05);
        assert_eq!(l, 0.0);
        assert!((s - 0.708_333).abs() < 1e-4);
        let (l, s) = split(0.5);
        assert!((l - 0.5375).abs() < 1e-6);
        assert_eq!(s, 0.0);
        let (l, s) = split(2.0);
        assert!((l - 1.0).abs() < 1e-6);
        assert_eq!(s, 1.0);
    }

    #[cfg(windows)]
    #[test]
    fn install_fails_safe_on_wrong_build_small_image_or_slot_mismatch() {
        // Non-matching build hash: refused without dereferencing `base`.
        // SAFETY: hash check rejects before touching memory.
        assert!(!unsafe { install_for_build("0123456789abcdef", 0, usize::MAX, true) });

        // Image smaller than SLOT + 8: refused without reading out of bounds.
        let mut small = [0usize; 4];
        // SAFETY: `small` is valid for its length.
        assert!(!unsafe { install(small.as_mut_ptr() as usize, size_of_val(&small), true) });

        // Slot mismatch at a checked offset: refused and slot left unchanged.
        let sentinel = 0xDEAD_BEEF_usize;
        small[1] = sentinel;
        let base = small.as_mut_ptr() as usize;
        // SAFETY: `small` is writable and `slot_rva = 8` lies within it.
        assert!(!unsafe { install_at(base, size_of_val(&small), 8, sentinel + 1, true) });
        assert_eq!(small[1], sentinel);
    }

    #[cfg(windows)]
    #[test]
    fn install_replaces_matching_slot_and_delegates_in_standby() {
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        extern "system" fn fake_xbox_emitter(_this: *const u8, arg: usize, sink: usize) {
            CALLS.fetch_add(arg + sink, Ordering::Relaxed);
        }

        let mut table = [0usize; 2];
        let orig = fake_xbox_emitter as *const () as usize;
        table[1] = orig;
        let base = table.as_mut_ptr() as usize;

        // SAFETY: `table` is valid and writable; no other thread accesses it.
        assert!(unsafe { install_at(base, size_of_val(&table), 8, orig, false) });
        assert_eq!(table[1], single as *const () as usize);

        // In standby (`active == false`), calling the installed entry delegates
        // to the original Xbox emitter unchanged.
        CALLS.store(0, Ordering::Relaxed);
        // SAFETY: `table[1]` holds `single`, which matches `Single`.
        let hooked: Single = unsafe { std::mem::transmute(table[1]) };
        hooked(std::ptr::null(), 10, 32);
        assert_eq!(CALLS.load(Ordering::Relaxed), 42);
    }
}
