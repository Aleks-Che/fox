//! The allocator of our own Rust code: mimalloc, or the system's heap with
//! `VICTORY_ALLOCATOR=system`.
//!
//! Why: in the release profile of run y-prof60 (2026-11-26) the submitting
//! thread spent about a tenth of its samples in the process heap
//! (`RtlAllocateHeap`, `RtlFreeHeap` and heap code without symbols): the
//! thread every frame waits for allocates and frees thousands of small
//! blocks a submission (plans, ranges, maps), while eight threads of ours
//! translating lists and the driver's threads use the same heap and its
//! locks. mimalloc keeps a heap per thread and frees blocks of another
//! thread without a lock.
//!
//! Only blocks of our Rust code go there: the title's code, its C runtime,
//! the graphics runtime and the driver keep the process heap (mimalloc's
//! `override` is not on). The choice is made at the first allocation, before
//! any thread of ours starts, and never changes, so every block is released
//! to the allocator that made it.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicU8, Ordering};

/// 0: not chosen yet; [`MIMALLOC`]; [`SYSTEM`].
static CHOICE: AtomicU8 = AtomicU8::new(0);
const MIMALLOC: u8 = 1;
const SYSTEM: u8 = 2;

/// Whether `VICTORY_ALLOCATOR` is `system`, read without allocating.
fn system_asked() -> bool {
    use windows_sys::Win32::System::Environment::GetEnvironmentVariableA;
    let mut value = [0u8; 16];
    // SAFETY: a NUL-terminated name and a buffer of the length given.
    let len = unsafe { GetEnvironmentVariableA(c"VICTORY_ALLOCATOR".as_ptr().cast(), value.as_mut_ptr(), value.len() as u32) };
    let len = len as usize;
    len > 0 && len < value.len() && value[..len].eq_ignore_ascii_case(b"system")
}

#[inline]
fn choice() -> u8 {
    let c = CHOICE.load(Ordering::Relaxed);
    if c != 0 {
        return c;
    }
    // The first call is made before any other thread runs Rust code; were
    // two to race here, both read the same environment and choose alike.
    let c = if system_asked() { SYSTEM } else { MIMALLOC };
    CHOICE.store(c, Ordering::Relaxed);
    c
}

/// The allocator of our Rust code (see the module).
pub(crate) struct Heap;

// SAFETY: each call goes unchanged to one of two allocators, the same one
// for every call of the process (`choice` never changes once made).
unsafe impl GlobalAlloc for Heap {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's contract, passed on.
        unsafe { if choice() == MIMALLOC { mimalloc::MiMalloc.alloc(layout) } else { System.alloc(layout) } }
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's contract, passed on.
        unsafe { if choice() == MIMALLOC { mimalloc::MiMalloc.alloc_zeroed(layout) } else { System.alloc_zeroed(layout) } }
    }

    #[inline]
    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        // SAFETY: the caller's contract, passed on; `at` came from the same
        // allocator, as the choice does not change.
        unsafe { if choice() == MIMALLOC { mimalloc::MiMalloc.dealloc(at, layout) } else { System.dealloc(at, layout) } }
    }

    #[inline]
    unsafe fn realloc(&self, at: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        // SAFETY: the caller's contract, passed on.
        unsafe { if choice() == MIMALLOC { mimalloc::MiMalloc.realloc(at, layout, size) } else { System.realloc(at, layout, size) } }
    }
}

/// The allocator in use, for the log.
pub(crate) fn name() -> &'static str {
    if choice() == MIMALLOC { "mimalloc" } else { "the system's heap (VICTORY_ALLOCATOR=system)" }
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
        // SAFETY: a non-zero layout; released with the same layout.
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
}
