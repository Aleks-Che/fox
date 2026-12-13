//! The title's first-person view, which no control of its reaches: the
//! settings' own row is a phone-camera toggle only.
//!
//! The title's own test for that view is true when its view mode is 2; its
//! camera selector then picks the first-person camera. While the option is on
//! (`VICTORY_FIRST_PERSON=1`, or F7), the mode is kept at 2 from the
//! selector's entry, which runs on the title's camera thread; switched off,
//! the value found there is put back. A short black cut, as when the title
//! changes view. Seen working on foot and in a car on build 1.0.2.1. The field
//! of view stays the title's (its issue #490): the hook holds a view mode and
//! reaches nothing of the camera picked.
//!
//! Ported from larp-main (`firstperson.rs` + `apps/larp` `hooks.rs`, GPL-3.0-or-later).
//! The selector's arguments are not known; our [`victory_loader::callhook`]
//! entry hook saves every volatile register, the flags and xmm0-5 around the
//! routine and runs the replaced prologue afterwards.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

use victory_loader::callhook::{self, Regs};

const FIRST_PERSON: u32 = 2;

/// The camera selector (title+0x8317A0) and its prologue: push r15, r14, rsi,
/// rdi, rbx. Whole instructions, position independent.
const SELECT: usize = 0x0083_17a0;
const SELECT_PROLOGUE: [u8; 7] = [0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x53];
/// The accessor (no arguments) of the object that holds the view mode.
const VIEW_STATE: usize = 0x0507_3c20;
/// The view mode in that object (a u32).
const VIEW_MODE_AT: usize = 0x98;

static ON: AtomicBool = AtomicBool::new(false);
/// The mode is ours, and what the title's was.
static HELD: AtomicBool = AtomicBool::new(false);
static SAVED: AtomicU32 = AtomicU32::new(0);
/// The hook is in (the accessor address is set).
static INSTALLED: AtomicBool = AtomicBool::new(false);
static STATE_ACCESSOR: AtomicUsize = AtomicUsize::new(0);

/// Whether the option asks for the first-person view (`VICTORY_FIRST_PERSON=1`).
fn wanted() -> bool {
    std::env::var("VICTORY_FIRST_PERSON").is_ok_and(|v| v.trim() == "1")
}

/// The option's value.
pub fn set(on: bool) {
    ON.store(on, Ordering::Release);
}

pub fn on() -> bool {
    ON.load(Ordering::Acquire)
}

/// F7: flip the option, when the hook is in (otherwise nothing happens).
pub fn toggle() {
    if INSTALLED.load(Ordering::Relaxed) {
        set(!on());
    }
}

/// At the entry of the title's camera selector: the view mode at `mode` is
/// made first person while the option is on, and the title's own again once
/// it is off.
///
/// # Safety
/// `mode` is the title's view mode, readable and writable, on the thread that
/// selects the camera.
pub unsafe fn selecting(mode: *mut u32) {
    let at = mode as usize;
    // SAFETY: the caller's view mode, guarded through `memcheck`.
    let Some(now) = (unsafe { crate::memcheck::read::<u32>(at) }) else {
        return;
    };
    if on() {
        if now != FIRST_PERSON {
            if !HELD.swap(true, Ordering::Relaxed) {
                SAVED.store(now, Ordering::Relaxed);
            }
            // SAFETY: as above.
            unsafe {
                let _ = crate::memcheck::write::<u32>(at, FIRST_PERSON);
            }
        }
    } else if HELD.swap(false, Ordering::Relaxed) {
        // SAFETY: as above.
        unsafe {
            let _ = crate::memcheck::write::<u32>(at, SAVED.load(Ordering::Relaxed));
        }
    }
}

fn ptr_ok(at: usize) -> bool {
    at >= 0x1_0000 && (at >> 47) == 0 && (at & 3) == 0
}

/// The callhook routine at the selector's entry: asks the title's own accessor
/// for the object that holds the view mode, and holds the mode at first person.
unsafe extern "C" fn at_select(_regs: *mut Regs) {
    let accessor = STATE_ACCESSOR.load(Ordering::Acquire);
    if accessor == 0 {
        return;
    }
    let _ = std::panic::catch_unwind(|| {
        // SAFETY: the title's own accessor (no arguments), called on the camera
        // thread as the title calls it; the thunk gives us an aligned stack.
        let state = unsafe { std::mem::transmute::<usize, extern "C" fn() -> usize>(accessor) }();
        if ptr_ok(state) {
            // SAFETY: the live object whose view mode the title's own test reads.
            unsafe { selecting((state + VIEW_MODE_AT) as *mut u32) };
        }
    });
}

/// Places the hook on the camera selector when `VICTORY_FIRST_PERSON=1` and the
/// image is build 1.0.2.1 (its prologue matches). Call before the title runs.
///
/// # Safety
/// `base` is the mapped title image and no title thread runs yet.
pub unsafe fn install(base: usize) {
    if !wanted() {
        return;
    }
    // SAFETY: the caller's mapped image; its headers give its size.
    let entry = base + SELECT;
    // SAFETY: as above, inside the image.
    let found = unsafe { std::slice::from_raw_parts(entry as *const u8, SELECT_PROLOGUE.len()) };
    if found != SELECT_PROLOGUE {
        tracing::warn!(
            ?found,
            "first person: the title's camera selector differs (another build?): the option does nothing"
        );
        return;
    }
    STATE_ACCESSOR.store(base + VIEW_STATE, Ordering::Release);
    // SAFETY: the caller's promise; `hook_entry` checks the prologue again.
    match unsafe { callhook::hook_entry(entry, &SELECT_PROLOGUE, at_select) } {
        Ok(()) => {
            INSTALLED.store(true, Ordering::Release);
            set(true);
            tracing::info!(
                at = format_args!("{:#x}", 0x1_4000_0000usize + SELECT),
                "first person: camera selector hook installed (VICTORY_FIRST_PERSON=1, F7 toggles)"
            );
        }
        Err(e) => {
            STATE_ACCESSOR.store(0, Ordering::Release);
            tracing::warn!(error = %e, "first person: hook not placed; the option does nothing");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holds_first_person_and_gives_the_titles_mode_back() {
        let mut mode = 1u32;
        // SAFETY: a u32 of the test's own.
        let mut select = || unsafe {
            selecting(&mut mode);
            mode
        };
        assert_eq!(select(), 1);
        set(true);
        assert_eq!(select(), FIRST_PERSON);
        // Held: a second look does not take 2 for the title's mode.
        assert_eq!(select(), FIRST_PERSON);
        set(false);
        assert_eq!(select(), 1);
        assert_eq!(select(), 1);
    }
}
