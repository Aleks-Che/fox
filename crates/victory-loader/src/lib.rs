//! Runs a title's original x86-64 code natively, inside our process.
//!
//! Xbox Series X|S executables are x86-64 PE32+ images built for a Zen 2
//! CPU, so the machine code needs no translation. What differs is the
//! platform underneath, so the loader's job is to:
//!
//! 1. [`prepare()`] a lightly patched copy of the image (pure, portable): mark
//!    it as a DLL, remove its entry point and import directory, and detach
//!    its TLS callbacks, so the Windows loader maps it, relocates it,
//!    allocates its static TLS and registers its unwind tables, but runs
//!    none of its code and resolves none of its imports;
//! 2. load that copy as a real module (debuggers, profilers, crash dumps
//!    and stack walks all see it); this step is Windows-only;
//! 3. map the DLLs the title ships beside it the same way
//!    (`load_title_dlls`);
//! 4. bind every import ourselves through an [`ImportResolver`], our
//!    runtime (`victory-hle`), the host or the title's DLLs, and route
//!    anything unresolved to a generated stub that reports exactly what
//!    was called;
//! 5. initialise the title's DLLs, then run TLS callbacks and the entry
//!    point on a thread with the stack size the image asks for; from then
//!    on, pass every thread start and end on to the attached images.

#[cfg(windows)]
pub mod callhook;
#[cfg(windows)]
mod console_insn;
#[cfg(windows)]
mod crash;
#[cfg(windows)]
mod crash_dump;
#[cfg(windows)]
pub mod detour;
#[cfg(windows)]
pub mod frame_rate;
#[cfg(windows)]
pub mod parachute_guard;
pub mod prepare;
pub mod ps5_rumble;
pub(crate) mod publish;
pub mod resolution;
pub mod resolve;
#[cfg(all(windows, feature = "diagnostics"))]
mod profile;
#[cfg(windows)]
mod stacks;
#[cfg(windows)]
mod threads;
#[cfg(windows)]
mod thunks;
#[cfg(windows)]
mod tls;
pub mod vehicle_notch;
#[cfg(windows)]
pub mod write_sites;
#[cfg(windows)]
mod windows;

#[cfg(windows)]
pub use crash::{
    locate, log_crash, log_crashes_to, note_title_output, report_crashes, report_unhandled,
};
#[cfg(all(windows, feature = "diagnostics"))]
pub use crash::save_on_crash;
#[cfg(windows)]
pub use parachute_guard::enable_parachute_guard;
#[cfg(windows)]
pub use detour::{
    DetourError, call_site, call_stub, decode_displaced, detour, detour_found, near_data, patch,
    replace,
};
pub use prepare::{PrepareError, PreparedImage, prepare};
pub use resolve::{ImportResolver, Provenance, Resolution};
#[cfg(windows)]
pub use stacks::{dump_stacks, dump_stacks_on_schedule};
#[cfg(all(windows, feature = "diagnostics"))]
pub use profile::profile_on_schedule;
#[cfg(windows)]
pub use threads::disable_thread_calls;
#[cfg(windows)]
pub use thunks::{UnimplementedPolicy, unimplemented_call_count};
#[cfg(windows)]
pub use tls::title_tls_index;
#[cfg(windows)]
pub use windows::{
    BindReport, LoadedImage, MissingImport, SlotError, WithTitleDlls, load, load_title_dll,
    load_title_dlls,
};

/// `DLL_PROCESS_ATTACH`, for TLS callbacks.
pub const DLL_PROCESS_ATTACH: u32 = 1;
/// `DLL_PROCESS_DETACH`.
pub const DLL_PROCESS_DETACH: u32 = 0;

/// First 16 hex digits of the BLAKE3 of the Series X 1.0.2.1 executable.
#[cfg(windows)]
const BUILD_1_0_2_1: &str = "b99f876b74d4a77f";

/// The watchdog's quit flag (bit 0 of the byte at title+0x71b6340): set,
/// its thread leaves before it counts. Distinct from title+0x71b6330,
/// which only starts its count again (`VICTORY_POKE`).
#[cfg(windows)]
const WATCHDOG_QUIT: usize = 0x71b6340;

/// Where the watchdog kills the process (title+0x23cf683):
/// `mov dword ptr [0], 0x4d8bd421`.
#[cfg(windows)]
const WATCHDOG_TRAP: usize = 0x23cf683;
#[cfg(windows)]
const WATCHDOG_TRAP_BYTES: [u8; 11] =
    [0xc7, 0x04, 0x25, 0x00, 0x00, 0x00, 0x00, 0x21, 0xd4, 0x8b, 0x4d];

/// The address of the title's watchdog quit flag ([`WATCHDOG_QUIT`]) in the
/// image at `base` whose original BLAKE3 hex is `hash`, when the watchdog's
/// trap is where it was found; `None` for another build. The flag is only
/// found, never written here: keeping it set is the caller's worker, which
/// must stop before the image is unmapped.
#[cfg(windows)]
pub fn watchdog_quit_flag(base: usize, hash: &str) -> Option<usize> {
    if !hash.starts_with(BUILD_1_0_2_1) {
        return None;
    }
    // SAFETY: inside the mapped image of the build the offsets were read
    // from; code is readable.
    let found = unsafe {
        std::slice::from_raw_parts((base + WATCHDOG_TRAP) as *const u8, WATCHDOG_TRAP_BYTES.len())
    };
    (found == WATCHDOG_TRAP_BYTES).then_some(base + WATCHDOG_QUIT)
}

#[cfg(all(test, windows))]
mod watchdog_tests {
    use super::*;

    const GTA: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";

    /// A fake image with the watchdog's trap bytes where the build has them.
    fn image_with_trap() -> Vec<u8> {
        let mut image = vec![0u8; WATCHDOG_TRAP + WATCHDOG_TRAP_BYTES.len()];
        image[WATCHDOG_TRAP..].copy_from_slice(&WATCHDOG_TRAP_BYTES);
        image
    }

    #[test]
    fn the_quit_flag_is_found_only_in_the_known_build_with_the_trap() {
        let mut image = image_with_trap();
        let base = image.as_ptr() as usize;
        assert_eq!(watchdog_quit_flag(base, GTA), Some(base + WATCHDOG_QUIT));
        // Another build: the offsets are not read at all.
        assert_eq!(watchdog_quit_flag(base, "0123456789abcdef"), None);
        assert_eq!(watchdog_quit_flag(0, "0123456789abcdef"), None);
        // The known build with another instruction where the trap was: the
        // quit flag is not where this build keeps it.
        image[WATCHDOG_TRAP] ^= 0xff;
        assert_eq!(watchdog_quit_flag(base, GTA), None);
    }
}
