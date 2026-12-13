//! The allocator of our own Rust code: mimalloc, or the system's heap with
//! `VICTORY_ALLOCATOR=system`.
//!
//! Eliminates Windows process-heap (`RtlAllocateHeap`/`RtlFreeHeap`) lock
//! contention across our 50+ worker threads (`victory-submit`, `victory-list`,
//! `victory-wide`, `victory-land`, `victory-heap-sync`, `dstorage`) and the
//! title/driver threads sharing the default process heap.
//!
//! Only blocks of our Rust code go through mimalloc (`override` feature is off),
//! so the title, its CRT, D3D12, and the GPU driver keep the process heap. The
//! choice is made once at the first allocation and never changes.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

/// 0: not chosen yet; [`MIMALLOC`]; [`SYSTEM`].
static CHOICE: AtomicU8 = AtomicU8::new(0);
static TUNED: AtomicBool = AtomicBool::new(false);
const MIMALLOC: u8 = 1;
const SYSTEM: u8 = 2;

/// Enum ids of `mi_option_e` in mimalloc v3 (`libmimalloc-sys` 0.1.49,
/// `c_src/mimalloc/v3/include/mimalloc.h`):
/// - `mi_option_purge_delay` = 15 (return freed pages after 200 ms vs 1000 ms).
/// - `mi_option_page_commit_on_demand` = 40 (commit page memory on demand, v3+).
const MI_OPTION_PURGE_DELAY: i32 = 15;
const MI_OPTION_PAGE_COMMIT_ON_DEMAND: i32 = 40;

unsafe extern "C" {
    fn mi_version() -> std::ffi::c_int;
    fn mi_option_set_default(option: i32, value: std::ffi::c_long);
    #[cfg(test)]
    fn mi_option_get(option: i32) -> std::ffi::c_long;
}

/// Applies mimalloc purge-delay and on-demand page-commit defaults without
/// allocating, respecting any explicit `MIMALLOC_*` environment overrides.
///
/// Ported from VODKA (`apps/larp/src/main.rs`, GPL-3.0-or-later; originally
/// DarlingLucia / MiniXS v2.1).
fn tune_mimalloc() {
    if TUNED.swap(true, Ordering::AcqRel) {
        return;
    }
    // SAFETY: updates mimalloc's static option table without allocating;
    // `mi_option_page_commit_on_demand` is guarded by `mi_version() >= 300`.
    unsafe {
        mi_option_set_default(MI_OPTION_PURGE_DELAY, 200);
        if mi_version() >= 300 {
            mi_option_set_default(MI_OPTION_PAGE_COMMIT_ON_DEMAND, 1);
        }
    }
}

/// Whether `VICTORY_ALLOCATOR` is `system`, read without allocating.
fn system_asked() -> bool {
    use windows_sys::Win32::System::Environment::GetEnvironmentVariableA;
    let mut value = [0u8; 16];
    // SAFETY: a NUL-terminated name and a writable buffer of the length given.
    let len = unsafe {
        GetEnvironmentVariableA(
            c"VICTORY_ALLOCATOR".as_ptr().cast(),
            value.as_mut_ptr(),
            value.len() as u32,
        )
    };
    let len = len as usize;
    len > 0 && len < value.len() && value[..len].eq_ignore_ascii_case(b"system")
}

#[inline]
fn choice() -> u8 {
    let c = CHOICE.load(Ordering::Relaxed);
    if c != 0 {
        return c;
    }
    // First allocation runs before worker threads start; concurrent first callers
    // read the same environment and converge to the same choice.
    let c = if system_asked() {
        SYSTEM
    } else {
        tune_mimalloc();
        MIMALLOC
    };
    CHOICE.store(c, Ordering::Relaxed);
    c
}

/// The allocator of our Rust code.
pub(crate) struct Heap;

// SAFETY: each call goes unchanged to one of two allocators, and `choice()`
// never changes once selected, so every block is freed by the allocator that
// created it.
unsafe impl GlobalAlloc for Heap {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: caller's contract passed straight through.
        unsafe {
            if choice() == MIMALLOC {
                mimalloc::MiMalloc.alloc(layout)
            } else {
                System.alloc(layout)
            }
        }
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: caller's contract passed straight through.
        unsafe {
            if choice() == MIMALLOC {
                mimalloc::MiMalloc.alloc_zeroed(layout)
            } else {
                System.alloc_zeroed(layout)
            }
        }
    }

    #[inline]
    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        // SAFETY: caller's contract passed straight through; allocator choice is fixed.
        unsafe {
            if choice() == MIMALLOC {
                mimalloc::MiMalloc.dealloc(at, layout)
            } else {
                System.dealloc(at, layout)
            }
        }
    }

    #[inline]
    unsafe fn realloc(&self, at: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        // SAFETY: caller's contract passed straight through.
        unsafe {
            if choice() == MIMALLOC {
                mimalloc::MiMalloc.realloc(at, layout, size)
            } else {
                System.realloc(at, layout, size)
            }
        }
    }
}

/// The allocator in use, for startup logging.
pub(crate) fn name() -> &'static str {
    if choice() == MIMALLOC {
        "mimalloc"
    } else {
        "the system's heap (VICTORY_ALLOCATOR=system)"
    }
}

/// Release builds: our allocator stands alone. (Diagnostics builds put
/// `copystat`'s counting allocator in front of it.)
#[cfg(not(feature = "diagnostics"))]
#[global_allocator]
static HEAP: Heap = Heap;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_go_and_come_back() {
        let layout = Layout::from_size_align(4096, 64).unwrap();
        // SAFETY: non-zero layout, released with the matching grown layout.
        unsafe {
            let at = Heap.alloc_zeroed(layout);
            assert!(!at.is_null());
            assert_eq!(at as usize % 64, 0);
            assert!(std::slice::from_raw_parts(at, 4096).iter().all(|&b| b == 0));
            let grown = Heap.realloc(at, layout, 1 << 20);
            assert!(!grown.is_null());
            Heap.dealloc(grown, Layout::from_size_align(1 << 20, 64).unwrap());
        }
        assert!(matches!(CHOICE.load(Ordering::Relaxed), MIMALLOC | SYSTEM));
    }

    #[test]
    fn mimalloc_options_apply_for_v3() {
        tune_mimalloc();
        // SAFETY: pure read of mimalloc static version and option table.
        let (ver, purge, commit) = unsafe {
            (
                mi_version(),
                mi_option_get(MI_OPTION_PURGE_DELAY),
                mi_option_get(MI_OPTION_PAGE_COMMIT_ON_DEMAND),
            )
        };
        assert!(ver >= 300, "expected mimalloc v3+, got {ver}");
        if std::env::var_os("MIMALLOC_PURGE_DELAY").is_none() {
            assert_eq!(purge, 200);
        }
        if std::env::var_os("MIMALLOC_PAGE_COMMIT_ON_DEMAND").is_none() {
            assert_eq!(commit, 1);
        }
    }
}
