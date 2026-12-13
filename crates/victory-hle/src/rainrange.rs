//! The rain collision volume's height range, taken with the view it belongs to.
//!
//! Ported from VODKA (`larp-hle/src/rainrange.rs`, `apps/larp/src/hooks.rs`,
//! `larp-game/src/hooks.rs`, GPL-3.0-or-later).
//!
//! In rain the title draws a top-down depth map of the scene around the
//! camera (the rain collision phase), and `pass_weathering_heightmap_build`
//! turns it into the map of world heights that the fog march and the
//! weathering read: `height = top + depth * (bottom - top)`. The phase's
//! update, in the game tick, writes the view and the top and bottom
//! together. At the update/render sync the phase's prepare copies the view
//! for the depth draws, but not the top and bottom: the build reads those
//! from the phase when the render thread records it, and by then the next
//! frame's tick may have written the next frame's. A frame's depth is then
//! read with the next frame's range and every height of the map is wrong
//! for that frame: the ground fog jumps for a frame whenever the range
//! changes. Nothing in the title orders the two.
//!
//! So the pair is copied where the view is, right after the prepare
//! ([`prepared`]), and the build's two reads are pointed at the copy
//! ([`read`]). Both 5-byte `E8` call sites are verified before detouring
//! anything, and if patching site #2 ever fails, site #1 is rolled back
//! cleanly rather than panicking.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering::Relaxed};

/// Full 64-hex BLAKE3 of Xbox Series X build 1.0.2.1 (`game_scarlett_master.exe`).
const BUILD_1_0_2_1_FULL: &str =
    "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";
const BUILD_1_0_2_1_PREFIX: &str = "b99f876b74d4a77f";

/// Byte offset of `[top: f32, bottom: f32]` inside the rain collision phase object.
pub const RANGE_AT: usize = 0xF50;

/// Active offset configured for the hooked build (defaults to `0` until hooked).
static ACTIVE_RANGE_AT: AtomicUsize = AtomicUsize::new(0);
static INSTALLED: AtomicBool = AtomicBool::new(false);

/// The top and the bottom as the phase had them at its last prepare (the
/// floats' bits), laid out as the phase has them: the title's two loads
/// read them here.
static RANGE: [AtomicU32; 2] = [const { AtomicU32::new(0) }; 2];

fn matches_build_1_0_2_1(blake3_hex: &str) -> bool {
    let hex = blake3_hex.trim();
    if hex.len() >= BUILD_1_0_2_1_FULL.len() {
        hex.eq_ignore_ascii_case(BUILD_1_0_2_1_FULL)
    } else if hex.len() >= BUILD_1_0_2_1_PREFIX.len() {
        hex[..BUILD_1_0_2_1_PREFIX.len()].eq_ignore_ascii_case(BUILD_1_0_2_1_PREFIX)
    } else {
        false
    }
}

/// Whether the rain height-range hooks are installed for this run.
pub fn installed() -> bool {
    INSTALLED.load(Relaxed)
}

/// Configures the active height-range field offset before placing hooks.
pub fn configure(range_at: usize) {
    ACTIVE_RANGE_AT.store(range_at, Relaxed);
}

/// The phase's prepare has copied its view for the draws: the range that
/// goes with that view is copied too.
///
/// # Safety
/// `phase` is the rain collision phase object, whose prepare just ran.
pub unsafe fn prepared(phase: usize) {
    let range_at = ACTIVE_RANGE_AT.load(Relaxed);
    if range_at == 0 || phase == 0 {
        return;
    }
    // SAFETY: two floats of the phase object (the caller); read as bits.
    let pair = unsafe { ((phase + range_at) as *const [u32; 2]).read_unaligned() };
    RANGE[0].store(pair[0], Relaxed);
    RANGE[1].store(pair[1], Relaxed);
    #[cfg(feature = "diagnostics")]
    count::PHASE.store(phase, Relaxed);
}

/// What the build's two calls of the phase's getter get: an address whose
/// `+range_at` is the copy, so the load after each call reads the top or
/// the bottom of the last prepare.
pub fn read() -> usize {
    let range_at = ACTIVE_RANGE_AT.load(Relaxed);
    #[cfg(feature = "diagnostics")]
    count::read(range_at);
    (RANGE.as_ptr() as usize).wrapping_sub(range_at)
}

/// Patches two call sites atomically with rollback: if site #2 fails after
/// site #1 succeeded, site #1 is rolled back with the rollback token returned
/// by `patch_first` so the title never reads top and bottom from mismatched
/// sources.
fn patch_pair_with_rollback<S, T, E>(
    state: &mut S,
    patch_first: impl FnOnce(&mut S) -> Result<T, E>,
    patch_second: impl FnOnce(&mut S) -> Result<(), E>,
    rollback_first: impl FnOnce(&mut S, T) -> Result<(), E>,
) -> Result<(), (usize, E, Option<E>)> {
    let token = match patch_first(state) {
        Ok(token) => token,
        Err(e) => return Err((0, e, None)),
    };
    if let Err(e) = patch_second(state) {
        let rb = rollback_first(state, token).err();
        return Err((1, e, rb));
    }
    Ok(())
}

#[cfg(windows)]
mod hooks {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{
        ACTIVE_RANGE_AT, INSTALLED, RANGE_AT, matches_build_1_0_2_1, patch_pair_with_rollback,
        prepared, read,
    };

    /// `pass_rain_collision_render_prepare_q` (build 1.0.2.1):
    /// `push rsi; push rdi; sub rsp, 38h`.
    const PREPARE_RVA: usize = 0x0200_E050;
    const PREPARE_ENTRY: [u8; 6] = [0x56, 0x57, 0x48, 0x83, 0xEC, 0x38];

    /// The two 5-byte `E8` call sites to `pass_rain_collision_phase_get()` in
    /// `pass_weathering_heightmap_build` (build 1.0.2.1).
    const READ_SITES: [(usize, [u8; 5]); 2] = [
        (0x0359_DEFD, [0xE8, 0x2E, 0xB5, 0xC0, 0xFD]),
        (0x0359_DF10, [0xE8, 0x1B, 0xB5, 0xC0, 0xFD]),
    ];

    static RAIN_PREPARE: AtomicUsize = AtomicUsize::new(0);

    extern "system" fn rain_collision_prepared(phase: usize) -> u64 {
        // SAFETY: the function as it was, with its own argument.
        let original: extern "system" fn(usize) -> u64 =
            unsafe { std::mem::transmute(RAIN_PREPARE.load(Ordering::Acquire)) };
        let result = original(phase);
        // SAFETY: the rain collision phase object, whose prepare this is.
        unsafe { prepared(phase) };
        result
    }

    extern "system" fn rain_height_range_read() -> usize {
        read()
    }

    /// Detours `pass_rain_collision_render_prepare_q` and retargets the
    /// height-map build's two reads of the phase's height range in the image
    /// at `base` (build 1.0.2.1 only).
    ///
    /// Verifies BOTH 5-byte `E8` call sites and the prepare prologue before
    /// modifying any code. If patching site #2 fails after site #1 succeeds,
    /// site #1 is rolled back cleanly instead of panicking.
    ///
    /// # Safety
    /// `base` is the mapped title image and no title thread runs yet.
    pub unsafe fn install(blake3_hex: &str, base: usize) -> bool {
        const WITHOUT: &str = "the height map build reads the range as the tick leaves it (heights off for a frame when it changes)";
        if !matches_build_1_0_2_1(blake3_hex) {
            tracing::warn!("hook: none for this build (rain height range): {WITHOUT}");
            return false;
        }
        // Verify prepare prologue and BOTH 5-byte `E8` call sites BEFORE detouring.
        // SAFETY: caller guarantees `base` is the validated build 1.0.2.1 image.
        let prep_found =
            unsafe { std::slice::from_raw_parts((base + PREPARE_RVA) as *const u8, PREPARE_ENTRY.len()) };
        if prep_found != PREPARE_ENTRY {
            tracing::warn!(
                "hook: pass_rain_collision_render_prepare_q at title+{PREPARE_RVA:#x} prologue mismatch: {WITHOUT}"
            );
            return false;
        }
        for &(rva, expected) in &READ_SITES {
            // SAFETY: validated build 1.0.2.1 image mapped at `base`.
            let found = unsafe { std::slice::from_raw_parts((base + rva) as *const u8, 5) };
            if found != expected {
                tracing::warn!(
                    "hook: rain height-map call at title+{rva:#x} does not match expected E8 site: {WITHOUT}"
                );
                return false;
            }
        }

        ACTIVE_RANGE_AT.store(RANGE_AT, Ordering::Release);
        // SAFETY: prologue verified above; no title code runs yet.
        match unsafe {
            victory_loader::detour(
                base + PREPARE_RVA,
                &PREPARE_ENTRY,
                &[],
                rain_collision_prepared as *const () as usize,
                &RAIN_PREPARE,
            )
        } {
            Ok(()) => tracing::debug!(
                "hook: pass_rain_collision_render_prepare_q at title+{PREPARE_RVA:#x} (height range snapshotted)"
            ),
            Err(e) => {
                ACTIVE_RANGE_AT.store(0, Ordering::Release);
                tracing::warn!(
                    "hook: pass_rain_collision_render_prepare_q at title+{PREPARE_RVA:#x} not placed: {e}; {WITHOUT}"
                );
                return false;
            }
        }

        let (rva0, old0) = READ_SITES[0];
        let (rva1, old1) = READ_SITES[1];

        let mut unit = ();
        let outcome = patch_pair_with_rollback(
            &mut unit,
            |()| {
                let mut patched0 = [0u8; 5];
                // SAFETY: verified 5-byte E8 call site; no title code runs yet.
                unsafe {
                    victory_loader::call_site(
                        base + rva0,
                        &old0,
                        rain_height_range_read as *const () as usize,
                    )?;
                    patched0.copy_from_slice(std::slice::from_raw_parts(
                        (base + rva0) as *const u8,
                        5,
                    ));
                }
                Ok(patched0)
            },
            |()| {
                // SAFETY: verified 5-byte E8 call site; no title code runs yet.
                unsafe {
                    victory_loader::call_site(
                        base + rva1,
                        &old1,
                        rain_height_range_read as *const () as usize,
                    )
                }
            },
            |(), patched0| {
                // SAFETY: roll back site #1 to its exact original 5 bytes.
                unsafe { victory_loader::patch(base + rva0, &patched0, &old0) }
            },
        );

        match outcome {
            Ok(()) => {
                INSTALLED.store(true, Ordering::Release);
                tracing::info!(
                    "rainrange: installed prepare detour (title+{PREPARE_RVA:#x}) and 2 height-map read sites (title+{rva0:#x}, title+{rva1:#x})"
                );
                true
            }
            Err((idx, err, rb_err)) => {
                let rva = READ_SITES[idx].0;
                if let Some(rb) = rb_err {
                    tracing::error!(
                        "rainrange: call site #{idx} at title+{rva:#x} failed ({err}) and rollback of site #0 also failed ({rb})"
                    );
                } else if idx == 1 {
                    tracing::warn!(
                        "rainrange: call site #1 at title+{rva:#x} failed ({err}); rolled back site #0 cleanly; {WITHOUT}"
                    );
                } else {
                    tracing::warn!(
                        "rainrange: call site #0 at title+{rva:#x} failed ({err}); {WITHOUT}"
                    );
                }
                false
            }
        }
    }
}

#[cfg(windows)]
pub use hooks::install;

/// Diagnostics: how often the copy differed from the phase's own range at
/// the build's reads, which is how often the title would have read a range
/// that was not its depth's.
#[cfg(feature = "diagnostics")]
mod count {
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};

    /// The phase object, from its prepare.
    pub(super) static PHASE: AtomicUsize = AtomicUsize::new(0);
    /// The build's reads (two a frame), and those at which the phase's own
    /// range was not the copy's.
    static READS: AtomicU64 = AtomicU64::new(0);
    static MOVED: AtomicU64 = AtomicU64::new(0);

    pub(super) fn read(range_at: usize) {
        READS.fetch_add(1, Relaxed);
        let phase = PHASE.load(Relaxed);
        if phase == 0 {
            return;
        }
        // SAFETY: two floats of the phase object, which lives as long as
        // the title's render phases; the tick may be writing them, and
        // either value is a range it had.
        let live = unsafe { ((phase + range_at) as *const [u32; 2]).read_volatile() };
        let copy = [super::RANGE[0].load(Relaxed), super::RANGE[1].load(Relaxed)];
        MOVED.fetch_add(u64::from(live != copy), Relaxed);
    }

    /// Logs and resets the accumulated rain height-range mismatch counters.
    pub fn report_stats() {
        let reads = READS.swap(0, Relaxed);
        let moved = MOVED.swap(0, Relaxed);
        if reads == 0 {
            return;
        }
        tracing::debug!(
            "rain height range since the last report: read {reads} times by the height map build from the copy \
             taken at the phase's prepare, {moved} of them after the phase's own range had moved on"
        );
    }
}

#[cfg(feature = "diagnostics")]
pub use count::report_stats;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepared_snapshots_pair_and_read_returns_base_minus_offset() {
        let mut fake_phase = vec![0u8; RANGE_AT + 8];
        let top = 123.5_f32;
        let bottom = -45.25_f32;
        fake_phase[RANGE_AT..RANGE_AT + 4].copy_from_slice(&top.to_bits().to_ne_bytes());
        fake_phase[RANGE_AT + 4..RANGE_AT + 8].copy_from_slice(&bottom.to_bits().to_ne_bytes());

        configure(RANGE_AT);
        // SAFETY: `fake_phase` covers `[0, RANGE_AT + 8)`.
        unsafe { prepared(fake_phase.as_ptr() as usize) };

        // Mutate the fake phase as the next game tick would.
        fake_phase[RANGE_AT..RANGE_AT + 8].fill(0);

        let fake_obj = read();
        // SAFETY: `fake_obj.wrapping_add(RANGE_AT)` points directly at `RANGE`.
        let [got_top, got_bottom] =
            unsafe { (fake_obj.wrapping_add(RANGE_AT) as *const [u32; 2]).read_unaligned() };
        assert_eq!(f32::from_bits(got_top), top);
        assert_eq!(f32::from_bits(got_bottom), bottom);
    }

    #[test]
    fn second_call_site_failure_rolls_back_first_site() {
        let orig0 = [0xE8, 0x2E, 0xB5, 0xC0, 0xFD];
        let orig1 = [0xE8, 0x1B, 0xB5, 0xC0, 0xFD];
        let mut sites = (orig0, orig1);

        let err = patch_pair_with_rollback(
            &mut sites,
            |(s0, _)| {
                let prev = *s0;
                *s0 = [0xE8, 0x11, 0x22, 0x33, 0x44];
                Ok::<[u8; 5], &'static str>(prev)
            },
            |_| Err("virtual protect failed"),
            |(s0, _), prev| {
                *s0 = prev;
                Ok(())
            },
        )
        .unwrap_err();

        assert_eq!(err.0, 1);
        assert_eq!(err.1, "virtual protect failed");
        assert!(err.2.is_none());
        assert_eq!(
            sites.0, orig0,
            "site #0 must be rolled back on site #1 failure"
        );
        assert_eq!(sites.1, orig1);
    }
}
