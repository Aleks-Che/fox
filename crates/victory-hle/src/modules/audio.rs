//! The console's audio hardware (`AcpHal.dll`):
//!
//! * the APU heap: host memory with 32-bit device addresses;
//! * SHAPE context arrays allocated from it;
//! * the audio coprocessor's command and message queues, where every
//!   command completes at once and is acknowledged as the hardware would;
//! * the XMA decoder: enabled XMA contexts are decoded on dedicated worker
//!   threads into their output rings, like the hardware does.
//!
//! XMA worker pool, split `(voice, ring)` locking, 60 ms lead decode buffer,
//! pooled `VoiceBuffers`, 50 ms `dry_since` underrun hold, MMCSS Pro Audio,
//! and checked APU bounds ported from VODKA / GIMZZY / LarpCity
//! (`larp-hle/src/modules/audio.rs`, GPL-3.0-or-later), preserving VIctory's
//! `VICTORY_AUDIO_LOCK` APU heap working-set locking.
//!
//! SHAPE's other units (rate conversion, EQ, filters, mixing through
//! flowgraphs) are not emulated, so voices that need them stay silent.
//! Mixed audio leaves through the host's WASAPI, which titles and
//! middleware reach through COM like on PC. fmod's console build sets up
//! the coprocessor inside `System_Create` and waits there for its first
//! command to be acknowledged; the title uses only XMA contexts.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::alloc::Layout;
use std::collections::{BTreeMap, VecDeque};
use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, RwLock, RwLockReadGuard};
use std::time::{Duration, Instant};

use super::xasync::E_INVALIDARG;
use super::xgameruntime::{HRESULT, S_OK};
use crate::{HleModule, hle_export};

#[cfg(all(windows, feature = "diagnostics"))]
pub mod capture;

const E_FAIL: HRESULT = 0x8000_4005_u32 as i32;
const E_OUTOFMEMORY: HRESULT = 0x8007_000E_u32 as i32;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// The APU heap.

struct Block {
    size: usize,
    apu: u32,
    layout: Layout,
    /// Held in the process's working set (`VICTORY_AUDIO_LOCK`).
    locked: bool,
}

struct Heap {
    /// By host address.
    blocks: BTreeMap<usize, Block>,
    /// Host address by device address.
    by_apu: BTreeMap<u32, usize>,
    /// Free device address ranges, start to end, merged with neighbours.
    free: BTreeMap<u32, u32>,
    /// Set by `ApuCreateHeap` or the first allocation: the heap exists.
    created: bool,
}

static HEAP: Mutex<Heap> = Mutex::new(Heap {
    blocks: BTreeMap::new(),
    by_apu: BTreeMap::new(),
    free: BTreeMap::new(),
    created: false,
});

/// Device addresses start above 0, which means "none" to titles.
const APU_BASE: u32 = 0x0001_0000;

impl Heap {
    /// First fit in the free ranges.
    fn take(&mut self, size: u32, align: u32) -> Option<u32> {
        if self.free.is_empty() && !self.created {
            self.free.insert(APU_BASE, u32::MAX);
        }
        self.created = true;
        let (start, end, apu) = self.free.iter().find_map(|(&start, &end)| {
            let apu = start.checked_next_multiple_of(align)?;
            (apu.checked_add(size)? <= end).then_some((start, end, apu))
        })?;
        self.free.remove(&start);
        if start < apu {
            self.free.insert(start, apu);
        }
        if apu + size < end {
            self.free.insert(apu + size, end);
        }
        Some(apu)
    }

    fn give_back(&mut self, mut start: u32, mut end: u32) {
        if let Some((&before, &before_end)) = self.free.range(..start).next_back()
            && before_end == start
        {
            self.free.remove(&before);
            start = before;
        }
        if let Some(after_end) = self.free.remove(&end) {
            end = after_end;
        }
        self.free.insert(start, end);
    }
}

/// Zeroed host memory and its device address.
fn heap_alloc(size: usize, align: usize) -> Option<(*mut u8, u32)> {
    let layout = Layout::from_size_align(size.max(1), align.max(16)).ok()?;
    let mut heap = lock(&HEAP);
    let apu = heap.take(u32::try_from(layout.size()).ok()?, align as u32)?;
    // SAFETY: non-zero size.
    let ptr = unsafe { std::alloc::alloc_zeroed(layout) };
    if ptr.is_null() {
        heap.give_back(apu, apu + layout.size() as u32);
        return None;
    }
    let locked = lock_audio_pages(ptr, layout.size());
    heap.blocks
        .insert(ptr as usize, Block { size, apu, layout, locked });
    heap.by_apu.insert(apu, ptr as usize);
    // The big ones are named in the log: they are the title's audio memory
    // given out of our allocator, which the memory line counts as ours.
    if size >= 32 << 20 {
        tracing::info!(mb = size >> 20, at = ?ptr, "audio memory for the title from our allocator");
    }
    Some((ptr, apu))
}

fn heap_free(ptr: *mut u8) {
    let mut heap = lock(&HEAP);
    let Some(block) = heap.blocks.remove(&(ptr as usize)) else {
        return;
    };
    heap.by_apu.remove(&block.apu);
    heap.give_back(block.apu, block.apu + block.layout.size() as u32);
    drop(heap);
    if block.locked {
        unlock_audio_pages(ptr, block.layout.size());
    }
    // SAFETY: allocated by `heap_alloc` with this layout.
    unsafe { std::alloc::dealloc(ptr, block.layout) };
}

/// Whether APU heap blocks stay in the process's working set
/// (`VICTORY_AUDIO_LOCK=1`: yes; unset or anything else: no, as before). The
/// title's XMA input and rings live on this heap; when a long session has
/// paged most of the layer's committed memory out, a burst of new voices (a
/// camera move) waits on those pages and the mixer misses its deadline, which
/// is heard as crackle. Locking the heap keeps those pages resident. Off until
/// asked; at most 1 GiB is locked ([`AUDIO_LOCK_CAP`]).
fn audio_lock() -> bool {
    #[cfg(test)]
    match TEST_LOCK_OVERRIDE.load(std::sync::atomic::Ordering::Relaxed) {
        1 => return false,
        2 => return true,
        _ => {}
    }
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| audio_lock_asked(std::env::var("VICTORY_AUDIO_LOCK").ok().as_deref()))
}

/// Whether `VICTORY_AUDIO_LOCK`, given as the environment would return it, is
/// on: only `1` (trimmed) asks for it, as our other opt-in switches do.
fn audio_lock_asked(var: Option<&str>) -> bool {
    var.is_some_and(|v| v.trim() == "1")
}

/// Test override of [`audio_lock`]: 0 reads the environment, 1 forces off, 2
/// forces on (the heap and the lock accounting are process-wide, so the tests
/// that use it run one at a time under `CONTEXT_TESTS`).
#[cfg(test)]
static TEST_LOCK_OVERRIDE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Locked APU heap bytes so far (`VICTORY_AUDIO_LOCK`).
static AUDIO_LOCKED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
const AUDIO_LOCK_CAP: usize = 1 << 30;

/// Whether a block of `size` bytes fits the lock cap with `held` already
/// locked (the sum saturates, so a huge request never wraps past the cap).
fn lock_fits(held: usize, size: usize) -> bool {
    held.saturating_add(size) <= AUDIO_LOCK_CAP
}

/// Reports the cap refusal once: true the first time (the caller logs it), so
/// a title that keeps asking past the cap is not warned on every allocation.
fn cap_refusal_first(warned: &std::sync::atomic::AtomicBool) -> bool {
    !warned.swap(true, std::sync::atomic::Ordering::Relaxed)
}

/// The working-set quota to ask for so `VirtualLock` can keep a block of
/// `size` bytes: twice the block (at least 64 MiB) added to both the minimum
/// and the maximum, the maximum never under the minimum. One `VirtualLock`
/// alone is refused once the quota is spent, so the quota grows first.
fn working_set_grow(min: usize, max: usize, size: usize) -> (usize, usize) {
    let need = size.saturating_mul(2).max(64 << 20);
    let min = min.saturating_add(need);
    let max = max.max(min).saturating_add(need);
    (min, max)
}

/// Holds a newly allocated APU heap block in the working set; false if the
/// switch is off, the cap is full, or Windows refused.
fn lock_audio_pages(ptr: *mut u8, size: usize) -> bool {
    if !audio_lock() || size == 0 {
        return false;
    }
    let held = AUDIO_LOCKED.load(std::sync::atomic::Ordering::Relaxed);
    if !lock_fits(held, size) {
        static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if cap_refusal_first(&WARNED) {
            tracing::warn!(size, held, "audio heap block not locked: 1 GiB cap (VICTORY_AUDIO_LOCK)");
        }
        return false;
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Memory::VirtualLock;
        use windows_sys::Win32::System::Threading::{
            GetCurrentProcess, GetProcessWorkingSetSize, SetProcessWorkingSetSize,
        };
        // Grow the working-set quota so VirtualLock can keep these pages.
        let process = unsafe { GetCurrentProcess() };
        let (mut min, mut max) = (0usize, 0usize);
        // SAFETY: this process, and two outputs for its working-set quota.
        let got = unsafe { GetProcessWorkingSetSize(process, &mut min, &mut max) } != 0;
        if got {
            let (min, max) = working_set_grow(min, max, size);
            // SAFETY: this process; the sizes are the current quota plus the block.
            unsafe { SetProcessWorkingSetSize(process, min, max) };
        }
        // SAFETY: a heap block we just allocated, of `size` bytes.
        let ok = unsafe { VirtualLock(ptr.cast(), size) } != 0;
        if ok {
            AUDIO_LOCKED.fetch_add(size, std::sync::atomic::Ordering::Relaxed);
            if size >= 1 << 20 {
                tracing::info!(
                    mb = size >> 20,
                    "audio heap kept in the working set (VICTORY_AUDIO_LOCK)"
                );
            }
        } else {
            tracing::warn!(size, "VirtualLock of an audio heap block was refused");
        }
        ok
    }
    #[cfg(not(windows))]
    {
        let _ = ptr;
        false
    }
}

fn unlock_audio_pages(ptr: *mut u8, size: usize) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Memory::VirtualUnlock;
        // SAFETY: a block `lock_audio_pages` held with VirtualLock.
        unsafe { VirtualUnlock(ptr.cast(), size) };
        AUDIO_LOCKED.fetch_sub(size, std::sync::atomic::Ordering::Relaxed);
    }
    #[cfg(not(windows))]
    {
        let _ = (ptr, size);
    }
}

/// Sizes the heap once, before anything is allocated from it. The console
/// reserves both parts up front; we allocate per block, so the sizes only
/// decide whether the call is valid.
// shortcut: the cached and non-cached sizes are not enforced as limits;
// enforce them if a title relies on running out.
pub extern "system" fn ApuCreateHeap(cached: u32, _non_cached: u32) -> HRESULT {
    const ALREADY_ALLOCATED: HRESULT = 0x8ACA_0001_u32 as i32;
    if cached == 0 {
        return E_INVALIDARG;
    }
    let mut heap = lock(&HEAP);
    if heap.created {
        return ALREADY_ALLOCATED;
    }
    heap.created = true;
    heap.free.insert(APU_BASE, u32::MAX);
    S_OK
}

/// The host address of a device address, null outside the heap.
pub extern "system" fn ApuMapApuAddress(apu: u32) -> *mut c_void {
    heap_unmap(apu).map_or(std::ptr::null_mut(), |p| p.cast())
}

/// The device address of any byte of a heap block, 0 elsewhere.
fn heap_map(ptr: usize) -> u32 {
    let heap = lock(&HEAP);
    match heap.blocks.range(..=ptr).next_back() {
        Some((&start, block)) if ptr < start + block.size.max(1) => {
            block.apu + (ptr - start) as u32
        }
        _ => 0,
    }
}

/// The host address of a device address, if a heap block holds it.
fn heap_unmap(apu: u32) -> Option<*mut u8> {
    let heap = lock(&HEAP);
    let (&start, &host) = heap.by_apu.range(..=apu).next_back()?;
    let block = &heap.blocks[&host];
    (apu < start.saturating_add(block.size.max(1) as u32))
        .then(|| (host + (apu - start) as usize) as *mut u8)
}

fn heap_range_fits(size: usize, offset: usize, len: usize) -> bool {
    offset.checked_add(len).is_some_and(|end| end <= size)
}

/// `len` bytes of title memory at a device address, if one heap block holds
/// them all.
fn heap_bytes<'a>(apu: u32, len: usize) -> Option<&'a mut [u8]> {
    let heap = lock(&HEAP);
    let (&start, &host) = heap.by_apu.range(..=apu).next_back()?;
    let offset = (apu - start) as usize;
    heap_range_fits(heap.blocks[&host].size, offset, len)
        // SAFETY: inside a live heap block, which the title and the audio
        // hardware share like on the console.
        .then(|| unsafe { std::slice::from_raw_parts_mut((host + offset) as *mut u8, len) })
}

pub extern "system" fn ApuAlloc(
    out: *mut *mut c_void,
    apu: *mut u32,
    size: u32,
    align: u32,
    _flags: u32,
) -> HRESULT {
    if out.is_null() || size == 0 || align < 4 || !align.is_power_of_two() {
        return E_INVALIDARG;
    }
    let Some((ptr, address)) = heap_alloc(size as usize, align as usize) else {
        return E_OUTOFMEMORY;
    };
    // SAFETY: checked non-null; optional out parameter checked below.
    unsafe {
        out.write(ptr.cast());
        if !apu.is_null() {
            apu.write(address);
        }
    }
    S_OK
}

pub extern "system" fn ApuFree(ptr: *mut c_void) {
    heap_free(ptr.cast());
}

pub extern "system" fn ApuMapVirtualAddress(ptr: *const c_void) -> u32 {
    heap_map(ptr as usize)
}

pub extern "system" fn ApuIsVirtualAddressValid(ptr: *const c_void, align: u32) -> bool {
    let apu = heap_map(ptr as usize);
    apu != 0 && (align == 0 || apu.is_multiple_of(align))
}

// SHAPE context arrays.

/// Six counts (rate conversion, EQ/compression, filter/volume, DMA, XMA,
/// PCM), then the six arrays and their device addresses.
#[repr(C, packed)]
pub struct ShapeContexts {
    counts: [u32; 6],
    arrays: [*mut c_void; 6],
    apu: [u32; 6],
}

/// Bytes per context: rate conversion, DMA and XMA as fmod clears them;
/// the others (not seen yet) get a generous upper bound.
const CONTEXT_BYTES: [usize; 6] = [32, 256, 256, 16, 64, 256];

static CONTEXTS: Mutex<Option<[usize; 6]>> = Mutex::new(None);

pub extern "system" fn AcpHalAllocateShapeContexts(contexts: *mut ShapeContexts) -> HRESULT {
    if contexts.is_null() {
        return E_INVALIDARG;
    }
    let mut allocated = lock(&CONTEXTS);
    if allocated.is_some() {
        return E_FAIL;
    }
    // SAFETY: the title passes its request; packed fields are copied out.
    let counts = unsafe { std::ptr::addr_of!((*contexts).counts).read_unaligned() };
    let mut arrays: [*mut c_void; 6] = [std::ptr::null_mut(); 6];
    let mut addresses = [0u32; 6];
    for i in 0..6 {
        if counts[i] == 0 {
            continue;
        }
        let Some((ptr, apu)) = heap_alloc(counts[i] as usize * CONTEXT_BYTES[i], 256) else {
            arrays.iter().for_each(|&p| heap_free(p.cast()));
            return E_OUTOFMEMORY;
        };
        (arrays[i], addresses[i]) = (ptr.cast(), apu);
    }
    // SAFETY: as above.
    unsafe {
        std::ptr::addr_of_mut!((*contexts).arrays).write_unaligned(arrays);
        std::ptr::addr_of_mut!((*contexts).apu).write_unaligned(addresses);
    }
    *allocated = Some(arrays.map(|p| p as usize));
    let mut xma = XMA.write().unwrap_or_else(|e| e.into_inner());
    xma.array = arrays[4] as usize;
    xma.slots = (0..counts[4])
        .map(|_| Slot {
            voice: Mutex::new(None),
            ring: Mutex::new(RingState::default()),
        })
        .collect();
    let pool_cap = (counts[4] as usize).min(64);
    let mut pool = Vec::with_capacity(pool_cap);
    for _ in 0..pool_cap {
        pool.push(new_buffers(tuning().lead_ms));
    }
    *lock(&BUFFERS) = pool;
    S_OK
}

pub extern "system" fn AcpHalReleaseShapeContexts() -> HRESULT {
    match lock(&CONTEXTS).take() {
        Some(arrays) => {
            *XMA.write().unwrap_or_else(|e| e.into_inner()) = Xma::EMPTY;
            *lock(&BUFFERS) = Vec::new();
            arrays.iter().for_each(|&p| heap_free(p as *mut u8));
            S_OK
        }
        None => E_FAIL,
    }
}

// The XMA decoder.
//
// An XMA context (16 words in the shared context array) names up to two
// input buffers of 2 KiB packets, a ring of 256-byte output blocks the
// hardware fills with 16-bit PCM, and the read offset the title advances
// by command. Words and bit fields, as titles write them:
// 0: input 0 size in packets (0-11), loop count (12-19, 255 forever),
//    valid inputs (20-21), output size in blocks (22-26), write block
//    (27-31, hardware);
// 1: input 1 size (0-11), loop end subframe (12-13), loop start subframes
//    to skip (17-19), subframes to skip at the start (24-26), sample rate
//    (27-28: 24, 32, 44.1, 48 kHz), stereo (29), output writable (31);
// 2: read position in bits (0-25), error status (26-30), error (31);
// 3: loop start in bits (0-25); 4: loop end in bits (0-25), current input
//    (31); 5, 6: input addresses; 7: output address; 8: overlap buffer;
//    9: read block (0-4).
// Titles read back only the write block, "writable" and the read block,
// and take whatever lies between read and write.
// shortcut: each enabled context decodes from a cold state and the overlap
// buffer is ignored (titles copy it between consecutive contexts of one
// voice); keep decoder state there if a title's seams turn out audible.
//
// Locks. The title sends its commands from its time-critical mixer thread,
// and on the console none of them waits for the decoder, which is
// hardware. A lock held by a preempted decoder stalls the mixer (a waiter's
// priority is not passed on to the holder). So a context has two locks,
// each held over no more than it guards:
// - `ring`, over the ring's words that both sides write: the read block
//   and "writable" (set) by the read command, the write block and
//   "writable" (cleared) by the decoder. The decoder takes it once a
//   block, when the block's samples are in place, for those words alone.
//   A read command can refill freed blocks from decoded PCM if it can take
//   the voice with try_lock, so it never waits for decoding.
// - `voice`, over the decoding state. The decoder holds it for one output
//   block and then goes on to the next context (`Xma::pump_partition`), so
//   enabling or disabling a context waits for one block's decoding at most,
//   and when many rings are empty at once (after a load) every voice has
//   its first block before any has its second.
// When waiting for both locks, take `voice` first. A read command holding
// `ring` may only try to take `voice`.

use victory_formats::xma;

const ENABLE_XMA: u32 = 5;
const ENABLE_XMAS: u32 = 6;
const DISABLE_XMA: u32 = 7;
const DISABLE_XMAS: u32 = 8;
const ADVANCE_XMA_READ: u32 = 18;

const BLOCK_BYTES: usize = 256;
const SAMPLES_PER_BLOCK: usize = BLOCK_BYTES / 2;
/// Error status: the input ran out.
const INPUT_INVALID: u32 = 4;
const SAMPLE_RATES: [u32; 4] = [24_000, 32_000, 44_100, 48_000];

struct Tuning {
    priority: bool,
    lead_ms: u32,
    hold: Duration,
    refill: bool,
}

fn tuning() -> &'static Tuning {
    static TUNING: OnceLock<Tuning> = OnceLock::new();
    TUNING.get_or_init(|| {
        let enabled = |name| {
            !std::env::var(name)
                .is_ok_and(|value| matches!(value.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false"))
        };
        let millis = |name, default, max| {
            let Ok(value) = std::env::var(name) else {
                return default;
            };
            match value.trim() {
                "off" => 0,
                "1" | "on" => default,
                value => match value.parse::<u32>() {
                    Ok(ms) => ms.min(max),
                    Err(_) => {
                        tracing::warn!(
                            name,
                            value,
                            default,
                            "XMA: invalid duration, using the default"
                        );
                        default
                    }
                },
            }
        };
        Tuning {
            priority: enabled("VICTORY_AUDIO_PRIORITY"),
            lead_ms: millis("VICTORY_AUDIO_BUFFER_MS", 60, 250),
            hold: Duration::from_millis(u64::from(millis("VICTORY_XMA_HOLD_MS", 50, 1000))),
            refill: enabled("VICTORY_XMA_REFILL"),
        }
    })
}

/// Parses `VICTORY_XMA_PRIORITY`: a thread priority from `-2` to `2` (or
/// `15` for `TIME_CRITICAL`; `none` leaves the thread at default priority).
fn parse_decoder_priority(asked: Option<&str>) -> Option<i32> {
    match asked.map(str::trim) {
        Some("none") => None,
        Some(v) => Some(v.parse::<i32>().map_or(2, |p| p.clamp(-2, 2))),
        None => Some(2),
    }
}

/// Requests time-critical priority and MMCSS Pro Audio for the calling thread
/// (falls back cleanly if `avrt.dll` is unavailable; respects `VICTORY_XMA_PRIORITY`
/// override if explicitly configured).
fn raise_for_audio() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL,
        };

        let explicit = std::env::var("VICTORY_XMA_PRIORITY").ok();
        let priority = if explicit.is_some() {
            match parse_decoder_priority(explicit.as_deref()) {
                Some(p) => p,
                None => return,
            }
        } else {
            THREAD_PRIORITY_TIME_CRITICAL
        };

        // SAFETY: the pseudo-handle refers to the calling thread.
        let critical = unsafe { SetThreadPriority(GetCurrentThread(), priority) != 0 };
        let mmcss = crate::host::function("avrt.dll", "AvSetMmThreadCharacteristicsW").is_some_and(
            |address| {
                type SetCharacteristics =
                    unsafe extern "system" fn(*const u16, *mut u32) -> *mut c_void;
                // SAFETY: the resolved System32 export has this signature. The class
                // name is NUL-terminated and the registration lasts for this thread.
                unsafe {
                    let set: SetCharacteristics = std::mem::transmute(address);
                    let mut index = 0;
                    !set(windows_sys::w!("Pro Audio"), &mut index).is_null()
                }
            },
        );
        tracing::info!(priority, critical, mmcss, "XMA decoder thread priority");
    }
}

type VoiceBuffers = (VecDeque<i16>, Vec<i16>, Vec<u8>);

/// Pooled per-voice buffers, pre-sized on `AcpHalAllocateShapeContexts` and
/// reused across enable/disable cycles so decoding never allocates on the
/// hot path.
static BUFFERS: Mutex<Vec<VoiceBuffers>> = Mutex::new(Vec::new());

fn new_buffers(lead_ms: u32) -> VoiceBuffers {
    let lead = SAMPLE_RATES[3] as usize * lead_ms as usize / 1000;
    let samples = (2 * (lead + 2 * (xma::FRAME_SAMPLES + SAMPLES_PER_BLOCK))).max(8192);
    (
        VecDeque::with_capacity(samples),
        Vec::with_capacity((2 * xma::FRAME_SAMPLES).max(1024)),
        // The encoded frame length is a 15-bit bit count.
        Vec::with_capacity(1 << (15 - 3)),
    )
}

fn take_buffers(pool: &Mutex<Vec<VoiceBuffers>>, lead_ms: u32) -> VoiceBuffers {
    let buffers = lock(pool).pop();
    buffers.unwrap_or_else(|| new_buffers(lead_ms))
}

fn give_buffers(pool: &Mutex<Vec<VoiceBuffers>>, buffers: VoiceBuffers) {
    let mut spare = lock(pool);
    if spare.len() < spare.capacity().max(64) {
        spare.push(buffers);
    }
}

struct Voice {
    decoder: Option<xma::Decoder>,
    pcm: VecDeque<i16>,
    /// Decoded samples and encoded bytes of one frame (reused across frames).
    frame: Vec<i16>,
    encoded: Vec<u8>,
    /// Within-packet frame index for O(1) sequential XMA reads (#3828).
    frame_cursor: xma::PacketCursor,
    /// Samples per channel still to drop (start or loop subframe skips).
    skip: usize,
    ended: bool,
    /// First observation of both inputs empty, while keeping the decoder warm.
    dry_since: Option<Instant>,
    trace: Trace,
}

impl Voice {
    fn new((mut pcm, mut frame, mut encoded): VoiceBuffers, skip: usize) -> Self {
        pcm.clear();
        frame.clear();
        encoded.clear();
        Self {
            decoder: None,
            pcm,
            frame,
            encoded,
            frame_cursor: xma::PacketCursor::default(),
            skip,
            ended: false,
            dry_since: None,
            trace: Trace {
                since: Instant::now(),
                produced: 0,
                frames: 0,
                bad_frames: 0,
                peak: 0,
                ended_ms: None,
                stall_said: false,
            },
        }
    }

    fn into_buffers(self) -> VoiceBuffers {
        (self.pcm, self.frame, self.encoded)
    }
}

/// What a voice did, for the debug log when it is disabled.
struct Trace {
    since: Instant,
    /// Samples per channel written to the ring.
    produced: usize,
    frames: u32,
    bad_frames: u32,
    /// The loudest sample written.
    peak: i16,
    /// Milliseconds after enabling when the input ran out.
    ended_ms: Option<u128>,
    stall_said: bool,
}

/// What the title took from a context's ring since it was enabled, guarded by
/// `Slot::ring` alongside every shared ring-word write.
#[derive(Clone, Copy, Default)]
struct RingState {
    blocks: usize,
    takes: u32,
    partial_takes: u32,
}

/// A context's state on our side, under its two locks (see the comment above).
struct Slot {
    /// `Some` while the context is enabled.
    voice: Mutex<Option<Voice>>,
    /// Held over every write of the ring's shared words.
    ring: Mutex<RingState>,
}

struct Xma {
    /// Host address of the context array.
    array: usize,
    /// One entry per context.
    slots: Vec<Slot>,
}

impl Xma {
    const EMPTY: Xma = Xma {
        array: 0,
        slots: Vec::new(),
    };
}

/// Written only when the context arrays are allocated or released.
static XMA: RwLock<Xma> = RwLock::new(Xma::EMPTY);

fn xma() -> RwLockReadGuard<'static, Xma> {
    XMA.read().unwrap_or_else(|e| e.into_inner())
}

/// A context's words in title memory.
#[derive(Clone, Copy)]
struct Context(*mut u32);

impl Context {
    fn get(self, word: usize) -> u32 {
        // SAFETY: inside the context array; the title reads and writes it
        // concurrently, like the hardware's.
        unsafe { self.0.add(word).read_volatile() }
    }

    fn set(self, word: usize, value: u32) {
        // SAFETY: as above.
        unsafe { self.0.add(word).write_volatile(value) }
    }

    fn field(self, word: usize, shift: u32, bits: u32) -> u32 {
        (self.get(word) >> shift) & ((1 << bits) - 1)
    }

    fn set_field(self, word: usize, shift: u32, bits: u32, value: u32) {
        let mask = ((1u32 << bits) - 1) << shift;
        self.set(word, (self.get(word) & !mask) | ((value << shift) & mask));
    }

    fn channels(self) -> usize {
        1 + self.field(1, 29, 1) as usize
    }

    fn sample_rate(self) -> u32 {
        SAMPLE_RATES[self.field(1, 27, 2) as usize]
    }
}

impl Xma {
    fn context(&self, index: u32) -> Option<Context> {
        ((index as usize) < self.slots.len() && self.array != 0)
            .then(|| Context((self.array + index as usize * 64) as *mut u32))
    }

    fn enable(&self, index: u32) {
        let Some(context) = self.context(index) else {
            return;
        };
        let slot = &self.slots[index as usize];
        let mut voice = lock(&slot.voice);
        context.set_field(2, 26, 6, 0);
        #[cfg(feature = "diagnostics")]
        tracing::debug!(
            index,
            words = ?(0..10).map(|w| format!("{:08x}", context.get(w))).collect::<Vec<_>>(),
            "XMA voice enabled"
        );
        #[cfg(feature = "diagnostics")]
        dump_input(index, context);
        let buffers = voice.take().map_or_else(
            || take_buffers(&BUFFERS, tuning().lead_ms),
            Voice::into_buffers,
        );
        let skip = context.field(1, 24, 3) as usize * xma::SUBFRAME_SAMPLES;
        *voice = Some(Voice::new(buffers, skip));
        *lock(&slot.ring) = RingState::default();
        drop(voice);
        wake_decoder_slot(index);
    }

    fn disable(&self, index: u32) {
        let Some(context) = self.context(index) else {
            return;
        };
        let slot = &self.slots[index as usize];
        let (voice, taken) = {
            let mut voice = lock(&slot.voice);
            (voice.take(), *lock(&slot.ring))
        };
        let Some(voice) = voice else {
            return;
        };
        let t = &voice.trace;
        {
            static SAID: AtomicU32 = AtomicU32::new(0);
            if (t.bad_frames > 0 || t.peak == 0) && SAID.fetch_add(1, Ordering::Relaxed) < 200 {
                tracing::debug!(
                    index,
                    ms = t.since.elapsed().as_millis(),
                    produced = t.produced,
                    frames = t.frames,
                    bad_frames = t.bad_frames,
                    peak = t.peak,
                    input_ended_ms = ?t.ended_ms,
                    "XMA voice disabled with bad frames or no sound"
                );
            }
        }
        #[cfg(feature = "diagnostics")]
        tracing::debug!(
            index,
            ms = t.since.elapsed().as_millis(),
            produced = t.produced,
            taken = taken.blocks * SAMPLES_PER_BLOCK / context.channels(),
            takes = taken.takes,
            partial_takes = taken.partial_takes,
            frames = t.frames,
            bad_frames = t.bad_frames,
            peak = t.peak,
            input_ended_ms = ?t.ended_ms,
            read_bit = context.field(2, 0, 26),
            input_bits = context.field(0, 0, 12) * xma::PACKET_BYTES as u32 * 8,
            "XMA voice disabled"
        );
        #[cfg(not(feature = "diagnostics"))]
        let _ = (context, taken);
        give_buffers(&BUFFERS, voice.into_buffers());
    }

    /// Moves the title's read block on, which frees output space. If the
    /// decoder is not currently holding `slot.voice`, immediately refills freed
    /// blocks from the lead PCM queue without ever blocking the mixer thread.
    fn advance_read(&self, index: u32, blocks: u32) {
        let Some(context) = self.context(index) else {
            return;
        };
        let slot = &self.slots[index as usize];
        let mut taken = lock(&slot.ring);
        let size = context.field(0, 22, 5).max(1);
        let read = advance_block(context.field(9, 0, 5), blocks, size);
        context.set_field(9, 0, 5, read);
        if blocks > 0 {
            context.set_field(1, 31, 1, 1);
            let t = tuning();
            if t.refill
                && t.lead_ms != 0
                && let Ok(mut voice) = slot.voice.try_lock()
                && let Some(voice) = &mut *voice
            {
                while let Some(write) = fill_block(context, voice) {
                    publish(context, write);
                }
            }
        }
        taken.blocks += blocks as usize;
        taken.takes += 1;
        taken.partial_takes += u32::from(blocks < size);
        drop(taken);
        wake_decoder_slot(index);
    }

    /// Fills this worker's contexts one block per voice per round so no single
    /// voice can starve higher-indexed voices under heavy load.
    fn pump_partition(&self, busy: &mut Vec<u32>, worker: usize, workers: usize) -> u32 {
        let start = Instant::now();
        busy.clear();
        busy.extend((worker..self.slots.len()).step_by(workers).map(|index| index as u32));
        let mut active = 0;
        let mut first = true;
        let tuning = tuning();
        let mut rounds = 0;
        while !busy.is_empty() && (tuning.lead_ms == 0 || rounds < 64) {
            rounds += 1;
            busy.retain(|&index| {
                let Some(context) = self.context(index) else {
                    return false;
                };
                let slot = &self.slots[index as usize];
                let mut voice = lock(&slot.voice);
                let Some(voice) = &mut *voice else {
                    return false;
                };
                active += u32::from(first);
                step_tuned(index, context, voice, &slot.ring, tuning)
            });
            first = false;
        }
        let took = start.elapsed();
        if took.as_millis() >= 4 {
            tracing::debug!(active, ms = took.as_millis(), "slow XMA decoding pass");
        }
        active
    }

    #[cfg(test)]
    fn pump(&self) {
        let mut busy = Vec::new();
        let _ = self.pump_partition(&mut busy, 0, 1);
    }
}

/// Decodes ahead into `voice.pcm` up to the configured lead buffer and writes
/// at most one output block into the context's ring.
fn step_tuned(
    index: u32,
    context: Context,
    voice: &mut Voice,
    ring: &Mutex<RingState>,
    tuning: &Tuning,
) -> bool {
    if context.field(0, 22, 5) == 0 {
        return false;
    }
    let t = &mut voice.trace;
    if voice.ended
        && voice.pcm.is_empty()
        && !t.stall_said
        && t.ended_ms
            .is_some_and(|ended| t.since.elapsed().as_millis() > ended + 1000)
    {
        t.stall_said = true;
        tracing::debug!(
            index,
            produced = t.produced,
            taken = lock(ring).blocks * SAMPLES_PER_BLOCK / context.channels(),
            frames = t.frames,
            bad_frames = t.bad_frames,
            input_ended_ms = ?t.ended_ms,
            read_bit = context.field(2, 0, 26),
            input_bits = context.field(0, 0, 12) * xma::PACKET_BYTES as u32 * 8,
            "XMA voice input used up and still enabled 1 s later"
        );
    }
    let mut busy = false;
    if tuning.lead_ms != 0 {
        let want =
            context.sample_rate() as usize * tuning.lead_ms as usize / 1000 * context.channels();
        for _ in 0..2 {
            if voice.pcm.len() >= want || !decode(context, voice, tuning) {
                break;
            }
            busy = true;
        }
    }
    // Writers only clear "writable" while holding the voice lock.
    if context.field(1, 31, 1) == 0 {
        return busy;
    }
    // One decode step can leave less than a block (input buffer switch or start
    // subframe skip), so repeat until a full block is ready or input ends.
    let mut empty_steps = 0u32;
    while voice.pcm.len() < SAMPLES_PER_BLOCK {
        let before = voice.pcm.len();
        if !decode(context, voice, tuning) {
            break;
        }
        if voice.pcm.len() == before {
            empty_steps += 1;
            if empty_steps > 16 {
                return busy;
            }
        } else {
            empty_steps = 0;
        }
    }
    let Some(write) = fill_block(context, voice) else {
        return busy;
    };
    let _ring = lock(ring);
    publish(context, write);
    true
}

/// Wraps the block index without overflowing on a large read count.
fn advance_block(block: u32, count: u32, size: u32) -> u32 {
    (block + count % size) % size
}

/// Copies a block from decoded PCM, or pads the tail only after input ends.
/// The caller holds the voice lock.
fn fill_block(context: Context, voice: &mut Voice) -> Option<u32> {
    let size = context.field(0, 22, 5);
    if size == 0
        || context.field(1, 31, 1) == 0
        || voice.pcm.is_empty()
        || (voice.pcm.len() < SAMPLES_PER_BLOCK && !voice.ended)
    {
        return None;
    }
    // The write block is the title's too: taken modulo the ring before
    // the first write, which would otherwise land past the ring's end.
    let write = context.field(0, 27, 5) % size;
    let byte_offset = write.checked_mul(BLOCK_BYTES as u32)?;
    let address = context.get(7).checked_add(byte_offset)?;
    let out = heap_bytes(address, BLOCK_BYTES)?;
    for pair in out.as_chunks_mut::<2>().0 {
        let sample = voice.pcm.pop_front().unwrap_or(0);
        voice.trace.peak = voice.trace.peak.max(sample.saturating_abs());
        pair.copy_from_slice(&sample.to_le_bytes());
    }
    voice.trace.produced += SAMPLES_PER_BLOCK / context.channels();
    Some(advance_block(write, 1, size))
}

/// Publishes the next write block while holding both locks.
fn publish(context: Context, write: u32) {
    context.set_field(0, 27, 5, write);
    let size = context.field(0, 22, 5).max(1);
    if write == context.field(9, 0, 5) % size {
        // Full: nothing more until the title advances its read block.
        context.set_field(1, 31, 1, 0);
    }
}

fn mark_input_invalid(context: Context) {
    context.set_field(2, 26, 6, INPUT_INVALID | (1 << 5));
}

/// Signals starvation immediately, preserving the MDCT overlap and any partial
/// block during the hold window (`VICTORY_XMA_HOLD_MS`). Once the hold expires,
/// flushes the overlap tail and allows refilled input to restart the voice.
fn input_ready(context: Context, voice: &mut Voice, tuning: &Tuning, valid: u32) -> bool {
    if valid != 0 {
        if voice.ended && !tuning.refill {
            return false;
        }
        if voice.dry_since.take().is_some() || voice.ended {
            voice.ended = false;
            voice.trace.ended_ms = None;
            voice.trace.stall_said = false;
            if context.field(2, 26, 5) == INPUT_INVALID {
                context.set_field(2, 26, 6, 0);
            }
        }
        return true;
    }
    if voice.ended {
        return false;
    }
    if !tuning.hold.is_zero() {
        let since = *voice.dry_since.get_or_insert_with(|| {
            mark_input_invalid(context);
            Instant::now()
        });
        if since.elapsed() < tuning.hold {
            return false;
        }
        voice.dry_since = None;
    }
    if let Some(decoder) = &mut voice.decoder {
        voice.frame.clear();
        decoder.flush(&mut voice.frame);
        voice.pcm.extend(&voice.frame);
    }
    voice.ended = true;
    voice.frame_cursor = xma::PacketCursor::default();
    voice.trace.ended_ms = Some(voice.trace.since.elapsed().as_millis());
    mark_input_invalid(context);
    false
}

/// Decodes the next frame of the current input into `voice.pcm`; false
/// when there is nothing left to decode.
fn decode(context: Context, voice: &mut Voice, tuning: &Tuning) -> bool {
    let valid = context.field(0, 20, 2);
    if !input_ready(context, voice, tuning, valid) {
        return false;
    }
    let channels = context.channels();
    let mut current = context.field(4, 31, 1);
    if valid & (1 << current) == 0 {
        current = 1 - current;
        voice.frame_cursor = xma::PacketCursor::default();
        context.set_field(4, 31, 1, current);
        context.set_field(2, 0, 26, 0);
    }
    let (address, packets) = match current {
        0 => (context.get(5), context.field(0, 0, 12)),
        _ => (context.get(6), context.field(1, 0, 12)),
    };
    let Some(data) = heap_bytes(address & !0x7ff, packets as usize * xma::PACKET_BYTES) else {
        voice.frame_cursor = xma::PacketCursor::default();
        context.set_field(0, 20 + current, 1, 0);
        context.set_field(2, 0, 26, 0);
        return true;
    };
    let mut at = context.field(2, 0, 26) as usize;
    if at < 32 {
        at = 32 + xma::packet(data, 0).map_or(0, |p| p.first_frame_bit as usize);
        voice.frame_cursor = xma::PacketCursor::default();
    }
    let Some(frame) =
        xma::read_frame_into_with_cursor(data, at, &mut voice.encoded, &mut voice.frame_cursor)
    else {
        // This input is used up. A refill of the same slot starts from its first packet.
        voice.frame_cursor = xma::PacketCursor::default();
        context.set_field(0, 20 + current, 1, 0);
        context.set_field(2, 0, 26, 0);
        return true;
    };
    let decoder = voice
        .decoder
        .get_or_insert_with(|| xma::Decoder::new(channels, context.sample_rate()));
    let pcm = &mut voice.frame;
    pcm.clear();
    voice.trace.frames += 1;
    if let Err(e) = decoder.decode(&voice.encoded, frame.bits, pcm) {
        voice.trace.bad_frames += 1;
        if voice.trace.bad_frames <= 2 {
            tracing::debug!(
                at,
                bits = frame.bits,
                head = ?&voice.encoded[..voice.encoded.len().min(8)],
                %e,
                "XMA frame did not decode"
            );
        }
    }
    let mut next = frame.next.unwrap_or(0);
    let loops = context.field(0, 12, 8);
    let loop_end = context.field(4, 0, 26) as usize;
    let ends_loop = loop_end != 0
        && (frame.start == loop_end
            || (frame.start < loop_end && frame.next.is_none_or(|n| loop_end < n)));
    // The loop start's skip belongs to the next frame: this frame's own skip is used first.
    let mut next_skip = None;
    if loops > 0 && ends_loop {
        let keep = (context.field(1, 12, 2) as usize + 1) * xma::SUBFRAME_SAMPLES * channels;
        pcm.truncate(keep);
        next = context.field(3, 0, 26) as usize;
        next_skip = Some(context.field(1, 17, 3) as usize * xma::SUBFRAME_SAMPLES);
        if loops != 255 {
            context.set_field(0, 12, 8, loops - 1);
        }
    }
    let skip = (voice.skip * channels).min(pcm.len());
    voice.skip -= skip / channels;
    voice.pcm.extend(&pcm[skip..]);
    if let Some(skip) = next_skip {
        voice.skip = skip;
        voice.frame_cursor = xma::PacketCursor::default();
    }
    if next == 0 {
        context.set_field(0, 20 + current, 1, 0);
    }
    context.set_field(2, 0, 26, next as u32);
    true
}

/// `VICTORY_XMA_DUMP=<dir>`: saves the context words (`<n>-<index>.ctx`)
/// and input buffer 0 (`.xma`) of the first 32 voices enabled, to test
/// the decoder on a title's streams outside the title.
#[cfg(feature = "diagnostics")]
fn dump_input(index: u32, context: Context) {
    static COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let Some(dir) = std::env::var_os("VICTORY_XMA_DUMP") else {
        return;
    };
    let n = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if n >= 32 {
        return;
    }
    let dir = std::path::PathBuf::from(dir);
    let words: Vec<u8> = (0..16).flat_map(|w| context.get(w).to_le_bytes()).collect();
    let input = heap_bytes(
        context.get(5) & !0x7ff,
        context.field(0, 0, 12) as usize * xma::PACKET_BYTES,
    );
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::write(dir.join(format!("{n:02}-{index}.ctx")), words);
    let _ = std::fs::write(
        dir.join(format!("{n:02}-{index}.xma")),
        input.unwrap_or_default(),
    );
}

const XMA_WORKERS: usize = 2;
static DECODERS: OnceLock<Vec<std::thread::Thread>> = OnceLock::new();

/// Starts the `XMA_WORKERS` decoding threads on the first enabled voice and
/// wakes the worker owning `index`.
fn wake_decoder_slot(index: u32) {
    let threads = DECODERS.get_or_init(|| {
        let mut threads = Vec::with_capacity(XMA_WORKERS);
        for attempt in 0..XMA_WORKERS {
            let worker = threads.len();
            let spawned = std::thread::Builder::new()
                .name(format!("victory-xma-{worker}"))
                .spawn(move || {
                    let workers = DECODERS.wait().len();
                    crate::console_float_mode();
                    if tuning().priority {
                        raise_for_audio();
                    }
                    let mut busy = Vec::new();
                    loop {
                        let _active = xma().pump_partition(&mut busy, worker, workers);
                        // A 256-byte output block lasts 2.7 ms at 48 kHz mono.
                        std::thread::park_timeout(Duration::from_millis(2));
                    }
                });
            match spawned {
                Ok(handle) => threads.push(handle.thread().clone()),
                Err(error) => {
                    tracing::warn!(attempt, %error, "XMA decoder worker failed to spawn");
                }
            }
        }
        threads
    });
    if !threads.is_empty() {
        threads[index as usize % threads.len()].unpark();
    }
}

/// Runs an XMA command; false for one this does not know.
fn xma_command(command: u32, word: impl Fn(usize) -> Option<u32>) -> bool {
    let xma = xma();
    match command {
        ENABLE_XMA => xma.enable(word(0).unwrap_or(u32::MAX)),
        DISABLE_XMA => xma.disable(word(0).unwrap_or(u32::MAX)),
        ENABLE_XMAS | DISABLE_XMAS => {
            for i in 0..xma.slots.len() as u32 {
                if word(i as usize / 32).unwrap_or(0) & (1 << (i % 32)) != 0 {
                    match command {
                        ENABLE_XMAS => xma.enable(i),
                        _ => xma.disable(i),
                    }
                }
            }
        }
        ADVANCE_XMA_READ => xma.advance_read(word(0).unwrap_or(u32::MAX), word(1).unwrap_or(0)),
        _ => return false,
    }
    true
}

// The audio coprocessor.

const LOAD_FLOWGRAPH: u32 = 1;
const REGISTER_MESSAGES: u32 = 2;
const UNREGISTER_MESSAGES: u32 = 3;

const FLOWGRAPH_COMPLETED: u32 = 0x02;
const COMMAND_COMPLETED: u32 = 0x10;
const DISCONNECTED: u32 = 0x80;

/// Audio frames of 128 samples at 48 kHz.
const FRAMES_PER_SECOND: u64 = 375;

#[repr(C, packed)]
#[derive(Clone, Copy)]
struct Message {
    kind: u32,
    dropped: u32,
    usec: u32,
    data: [u8; 16],
}

struct State {
    connected: bool,
    /// Message kinds the title registered for.
    mask: u32,
    messages: VecDeque<Message>,
    /// Queue size given to `connect`.
    capacity: usize,
    /// Messages lost to a full queue since the last one queued.
    dropped: u32,
    since: Instant,
}

impl State {
    fn usec(&self) -> u64 {
        self.since.elapsed().as_micros() as u64
    }

    fn frame(&self) -> u32 {
        (self.usec() * FRAMES_PER_SECOND / 1_000_000) as u32
    }

    /// Queues a registered message; a full queue drops it and counts it in
    /// the next one that fits.
    fn post(&mut self, kind: u32, data: &[u8]) {
        if self.mask & kind == 0 {
            return;
        }
        if self.messages.len() >= self.capacity {
            self.dropped = self.dropped.saturating_add(1);
            tracing::debug!(kind, dropped = self.dropped, "coprocessor message dropped");
            return;
        }
        let mut message = Message {
            kind,
            dropped: std::mem::take(&mut self.dropped),
            usec: self.usec() as u32,
            data: [0; 16],
        };
        message.data[..data.len()].copy_from_slice(data);
        self.messages.push_back(message);
    }
}

/// The interface object: its method table, then our state.
#[repr(C)]
pub struct Acp {
    vtable: &'static AcpMethods,
    state: Mutex<State>,
}

#[repr(C)]
struct AcpMethods {
    connect: extern "system" fn(*mut Acp, u32, u32) -> HRESULT,
    disconnect: extern "system" fn(*mut Acp) -> HRESULT,
    submit: extern "system" fn(*mut Acp, u32, u64, u32, *const c_void, u32) -> HRESULT,
    pop_message: extern "system" fn(*mut Acp, *mut Message) -> bool,
    message_count: extern "system" fn(*mut Acp) -> u32,
    release: extern "system" fn(*mut Acp),
}

static ACP_METHODS: AcpMethods = AcpMethods {
    connect,
    disconnect,
    submit,
    pop_message,
    message_count,
    release,
};

fn state(this: *mut Acp) -> MutexGuard<'static, State> {
    // SAFETY: title code calls methods on the object `AcpHalCreate` made,
    // which lives until `release`.
    lock(unsafe { &(*this).state })
}

extern "system" fn connect(this: *mut Acp, commands: u32, messages: u32) -> HRESULT {
    if commands == 0 {
        return E_INVALIDARG;
    }
    let mut state = state(this);
    state.connected = true;
    state.capacity = messages as usize;
    S_OK
}

extern "system" fn disconnect(this: *mut Acp) -> HRESULT {
    let mut state = state(this);
    if !state.connected {
        return E_FAIL;
    }
    state.post(DISCONNECTED, &[]);
    state.connected = false;
    S_OK
}

/// Done at once: message registrations take effect, a flowgraph completes
/// unprocessed, a command with an id is acknowledged, and its notification
/// word is set.
extern "system" fn submit(
    this: *mut Acp,
    command: u32,
    id: u64,
    _frame: u32,
    data: *const c_void,
    notification: u32,
) -> HRESULT {
    static SEEN: Mutex<u64> = Mutex::new(0);
    if command < 64 && *lock(&SEEN) & 1 << command == 0 {
        *lock(&SEEN) |= 1 << command;
        tracing::info!(command, "first coprocessor command of this kind");
    }
    let word = |at: usize| -> Option<u32> {
        // SAFETY: the command's data starts with these u32 fields.
        (!data.is_null()).then(|| unsafe { data.cast::<u32>().add(at).read_unaligned() })
    };
    // The state's lock guards the registrations and the message queue,
    // which an XMA command does not touch, so it is not held across one:
    // the title's other calls on the object (`pop_message`, `message_count`)
    // never wait behind a context's lock.
    match command {
        REGISTER_MESSAGES => {
            state(this).mask |= word(0).unwrap_or(0);
        }
        UNREGISTER_MESSAGES => {
            state(this).mask &= !word(0).unwrap_or(0);
        }
        LOAD_FLOWGRAPH => {
            let flowgraph = word(1).unwrap_or(0);
            state(this).post(FLOWGRAPH_COMPLETED, &flowgraph.to_le_bytes());
        }
        _ if xma_command(command, word) => {}
        // shortcut: context updates and the other SHAPE units' commands are
        // acknowledged but not carried out; add them when a title sends
        // them (each kind is logged once above).
        _ => {}
    }
    if id != 0 {
        let mut state = state(this);
        let mut done = [0u8; 16];
        done[..4].copy_from_slice(&command.to_le_bytes());
        done[4..12].copy_from_slice(&id.to_le_bytes());
        done[12..].copy_from_slice(&state.frame().to_le_bytes());
        state.post(COMMAND_COMPLETED, &done);
    }
    if notification != 0
        && let Some(word) = heap_unmap(notification)
    {
        // SAFETY: a u32 in a heap block, which the title reads as volatile.
        unsafe { word.cast::<u32>().write_volatile(1) };
    }
    S_OK
}

extern "system" fn pop_message(this: *mut Acp, out: *mut Message) -> bool {
    let Some(message) = state(this).messages.pop_front() else {
        return false;
    };
    if !out.is_null() {
        // SAFETY: the title passes room for one message.
        unsafe { out.write_unaligned(message) };
    }
    true
}

extern "system" fn message_count(this: *mut Acp) -> u32 {
    state(this).messages.len() as u32
}

extern "system" fn release(this: *mut Acp) {
    // SAFETY: made by `AcpHalCreate` with `Box::into_raw`; released once.
    drop(unsafe { Box::from_raw(this) });
}

pub extern "system" fn AcpHalCreate(out: *mut *mut Acp) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    let acp = Box::new(Acp {
        vtable: &ACP_METHODS,
        state: Mutex::new(State {
            connected: false,
            mask: 0,
            messages: VecDeque::new(),
            capacity: 0,
            dropped: 0,
            since: Instant::now(),
        }),
    });
    // SAFETY: checked non-null.
    unsafe { out.write(Box::into_raw(acp)) };
    S_OK
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "audio",
        dlls: &["acphal.dll"],
        exports: vec![
            hle_export!(AcpHalAllocateShapeContexts),
            hle_export!(AcpHalReleaseShapeContexts),
            hle_export!(AcpHalCreate),
            hle_export!(ApuAlloc),
            hle_export!(ApuCreateHeap),
            hle_export!(ApuFree),
            hle_export!(ApuIsVirtualAddressValid),
            hle_export!(ApuMapApuAddress),
            hle_export!(ApuMapVirtualAddress),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heap_maps_every_byte_of_a_block() {
        let _serial = lock(&CONTEXT_TESTS);
        let (mut ptr, mut apu) = (std::ptr::null_mut(), 0);
        assert_eq!(ApuAlloc(&mut ptr, &mut apu, 0x100, 128, 1), S_OK);
        assert!(apu != 0 && apu.is_multiple_of(128));
        let inner = ptr.cast::<u8>().wrapping_add(0x40).cast_const().cast();
        assert_eq!(ApuMapVirtualAddress(inner), apu + 0x40);
        assert!(ApuIsVirtualAddressValid(ptr, 128));
        assert_eq!(heap_unmap(apu + 4), Some(ptr.cast::<u8>().wrapping_add(4)));
        ApuFree(ptr);
        assert_eq!(ApuMapVirtualAddress(ptr), 0);
        assert_eq!(ApuAlloc(&mut ptr, &mut apu, 0x100, 6, 1), E_INVALIDARG);
    }

    /// The context arrays and the heap exist once per process: tests that
    /// allocate from them run one at a time (a concurrent allocation could
    /// take a freed range a test expects back).
    static CONTEXT_TESTS: Mutex<()> = Mutex::new(());

    #[test]
    fn heap_reuses_freed_addresses() {
        let _serial = lock(&CONTEXT_TESTS);
        let (mut a, mut b, mut c) = (
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
        let (mut apu_a, mut apu_b, mut apu_c) = (0, 0, 0);
        assert_eq!(ApuAlloc(&mut a, &mut apu_a, 0x1000, 0x1000, 1), S_OK);
        assert_eq!(ApuAlloc(&mut b, &mut apu_b, 0x1000, 0x1000, 1), S_OK);
        ApuFree(a);
        assert_eq!(ApuAlloc(&mut c, &mut apu_c, 0x800, 0x800, 1), S_OK);
        // The freed range is free again, whichever part `c` took.
        assert!(
            lock(&HEAP)
                .free
                .iter()
                .any(|(&s, &e)| s <= apu_a + 0x800 && apu_a + 0x1000 <= e)
                || apu_c == apu_a
        );
        assert_eq!(
            ApuMapApuAddress(apu_b + 8),
            b.cast::<u8>().wrapping_add(8).cast()
        );
        assert!(ApuMapApuAddress(0).is_null());
        assert_eq!(
            ApuCreateHeap(64 << 20, 0),
            0x8ACA_0001_u32 as i32,
            "too late"
        );
        ApuFree(b);
        ApuFree(c);
    }

    /// Two packets of three silent mono frames each: a fixed one-subframe
    /// layout, no transmitted coefficients.
    fn silent_stream() -> Vec<u8> {
        let mut data = vec![0xffu8; 2 * xma::PACKET_BYTES];
        let mut put = |at: usize, value: u32, width: usize| {
            for i in 0..width {
                let (p, bit) = (at + i, (value >> (width - 1 - i)) & 1);
                data[p / 8] = (data[p / 8] & !(0x80 >> (p % 8))) | ((bit as u8) << (7 - p % 8));
            }
        };
        for packet in 0..2 {
            let base = packet * xma::PACKET_BYTES * 8;
            put(base, 3 << 26, 32);
            for frame in 0..3 {
                let at = base + 32 + frame * 31;
                put(at, 31, 15); // length
                put(at + 15, 0b10, 2); // fixed layout, one 512-sample subframe
                put(at + 17, 0, 8 + 1 + 3 + 2); // gain, no trim, empty subframe
            }
        }
        data
    }

    /// A read block past the end of the ring (6 on a ring of four) is block
    /// 2 of it: a stream that loops forever fills blocks 0 and 1 and the
    /// pass ends. It used to fill the ring for good, holding the voice.
    #[test]
    fn xma_read_blocks_past_the_ring_end_wrap() {
        let _serial = lock(&CONTEXT_TESTS);
        let mut request = ShapeContexts {
            counts: [0, 0, 0, 0, 4, 0],
            arrays: [std::ptr::null_mut(); 6],
            apu: [0; 6],
        };
        assert_eq!(AcpHalAllocateShapeContexts(&mut request), S_OK);
        let context = Context(request.arrays[4].cast::<u32>().wrapping_add(16));
        let (mut input, mut input_apu) = (std::ptr::null_mut(), 0);
        assert_eq!(ApuAlloc(&mut input, &mut input_apu, 0x1000, 0x800, 1), S_OK);
        let stream = silent_stream();
        // SAFETY: two packets were allocated.
        unsafe { std::ptr::copy_nonoverlapping(stream.as_ptr(), input.cast(), stream.len()) };
        let (mut output, mut output_apu) = (std::ptr::null_mut(), 0);
        assert_eq!(
            ApuAlloc(&mut output, &mut output_apu, 0x400, 0x100, 2),
            S_OK
        );
        // SAFETY: the ring was just allocated.
        unsafe { output.cast::<u8>().write_bytes(0x55, 0x400) };

        // As in `xma_contexts_decode_into_their_output_rings`, but looping
        // forever from the first frame to the last, and read block 6.
        context.set(0, 2 | 255 << 12 | 1 << 20 | 4 << 22);
        context.set(1, 1 << 31 | 3 << 27);
        context.set(2, 32);
        context.set(3, 32);
        context.set(4, (xma::PACKET_BYTES * 8 + 32 + 2 * 31) as u32);
        context.set(5, input_apu);
        context.set(7, output_apu);
        context.set(9, 6);

        let mut acp = std::ptr::null_mut();
        assert_eq!(AcpHalCreate(&mut acp), S_OK);
        // SAFETY: just created.
        let m = unsafe { (*acp).vtable };
        assert_eq!((m.connect)(acp, 0x1000, 0x1000), S_OK);
        let submit = |command: u32, words: &[u32]| {
            assert_eq!(
                (m.submit)(acp, command, 0xf1, u32::MAX, words.as_ptr().cast(), 0),
                S_OK
            );
        };
        submit(ENABLE_XMA, &[1]);
        // A pass on a thread of its own (the decoding thread runs them too),
        // so that one that never ends fails this test instead of hanging it.
        let (done, passed) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            xma().pump();
            let _ = done.send(());
        });
        let five = std::time::Duration::from_secs(5);
        let wait = || passed.recv_timeout(five).is_ok();
        let ended = wait();
        if !ended {
            // End it as a full ring would, to release the contexts below.
            context.set_field(1, 31, 1, 0);
            assert!(wait(), "the XMA pass did not end on a full ring either");
        }
        let (write, writable) = (context.field(0, 27, 5), context.field(1, 31, 1));
        // SAFETY: the ring.
        let ring = unsafe { std::slice::from_raw_parts(output.cast::<u8>(), 0x400) }.to_vec();

        submit(DISABLE_XMA, &[1]);
        (m.release)(acp);
        ApuFree(input);
        ApuFree(output);
        assert_eq!(AcpHalReleaseShapeContexts(), S_OK);
        assert!(ended, "the XMA pass never ended");
        // Blocks 0 and 1 written (silence), 2 and 3 left for the title.
        assert_eq!((write, writable), (2, 0));
        assert!(ring[..0x200].iter().all(|&b| b == 0));
        assert!(ring[0x200..].iter().all(|&b| b == 0x55));
    }

    /// A write block past the end of the ring (6 on a ring of four) is block
    /// 2 of it: blocks 2, 3 and 0 are filled, up to the read block (1). It
    /// used to write block 6 first, past the ring's end.
    #[test]
    fn xma_write_blocks_past_the_ring_end_wrap() {
        let _serial = lock(&CONTEXT_TESTS);
        let mut request = ShapeContexts {
            counts: [0, 0, 0, 0, 4, 0],
            arrays: [std::ptr::null_mut(); 6],
            apu: [0; 6],
        };
        assert_eq!(AcpHalAllocateShapeContexts(&mut request), S_OK);
        let context = Context(request.arrays[4].cast::<u32>().wrapping_add(16));
        let (mut input, mut input_apu) = (std::ptr::null_mut(), 0);
        assert_eq!(ApuAlloc(&mut input, &mut input_apu, 0x1000, 0x800, 1), S_OK);
        let stream = silent_stream();
        // SAFETY: two packets were allocated.
        unsafe { std::ptr::copy_nonoverlapping(stream.as_ptr(), input.cast(), stream.len()) };
        let (mut output, mut output_apu) = (std::ptr::null_mut(), 0);
        assert_eq!(
            ApuAlloc(&mut output, &mut output_apu, 0x800, 0x100, 2),
            S_OK
        );
        // SAFETY: the allocation was just made: the ring (four blocks) and a guard
        // area after it, which the pass must not touch.
        unsafe { output.cast::<u8>().write_bytes(0x55, 0x800) };

        // As in `xma_contexts_decode_into_their_output_rings`, but looping
        // forever from the first frame to the last; write block 6, read block 1.
        context.set(0, 2 | 255 << 12 | 1 << 20 | 4 << 22 | 6 << 27);
        context.set(1, 1 << 31 | 3 << 27);
        context.set(2, 32);
        context.set(3, 32);
        context.set(4, (xma::PACKET_BYTES * 8 + 32 + 2 * 31) as u32);
        context.set(5, input_apu);
        context.set(7, output_apu);
        context.set(9, 1);

        let mut acp = std::ptr::null_mut();
        assert_eq!(AcpHalCreate(&mut acp), S_OK);
        // SAFETY: just created.
        let m = unsafe { (*acp).vtable };
        assert_eq!((m.connect)(acp, 0x1000, 0x1000), S_OK);
        let submit = |command: u32, words: &[u32]| {
            assert_eq!(
                (m.submit)(acp, command, 0xf1, u32::MAX, words.as_ptr().cast(), 0),
                S_OK
            );
        };
        submit(ENABLE_XMA, &[1]);
        // A pass on a thread of its own (the decoding thread runs them too),
        // so that one that never ends fails this test instead of hanging it.
        let (done, passed) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            xma().pump();
            let _ = done.send(());
        });
        let five = std::time::Duration::from_secs(5);
        let wait = || passed.recv_timeout(five).is_ok();
        let ended = wait();
        if !ended {
            // End it as a full ring would, to release the contexts below.
            context.set_field(1, 31, 1, 0);
            assert!(wait(), "the XMA pass did not end on a full ring either");
        }
        let (write, writable) = (context.field(0, 27, 5), context.field(1, 31, 1));
        // SAFETY: the ring.
        let ring = unsafe { std::slice::from_raw_parts(output.cast::<u8>(), 0x800) }.to_vec();

        submit(DISABLE_XMA, &[1]);
        (m.release)(acp);
        ApuFree(input);
        ApuFree(output);
        assert_eq!(AcpHalReleaseShapeContexts(), S_OK);
        assert!(ended, "the XMA pass never ended");
        // Blocks 2, 3 and 0 written (silence), 1 left for the title, and
        // nothing past the ring.
        assert_eq!((write, writable), (1, 0));
        assert!(ring[0x400..].iter().all(|&b| b == 0x55), "written past the ring");
        let block = |n: usize| &ring[n * 0x100..(n + 1) * 0x100];
        assert!([0, 2, 3].iter().all(|&n| block(n).iter().all(|&b| b == 0)));
        assert!(block(1).iter().all(|&b| b == 0x55));
    }

    #[test]
    fn xma_contexts_decode_into_their_output_rings() {
        let _serial = lock(&CONTEXT_TESTS);
        let mut request = ShapeContexts {
            counts: [0, 0, 0, 0, 4, 0],
            arrays: [std::ptr::null_mut(); 6],
            apu: [0; 6],
        };
        assert_eq!(AcpHalAllocateShapeContexts(&mut request), S_OK);
        let context = Context(request.arrays[4].cast::<u32>().wrapping_add(16));

        let (mut input, mut input_apu) = (std::ptr::null_mut(), 0);
        assert_eq!(ApuAlloc(&mut input, &mut input_apu, 0x1000, 0x800, 1), S_OK);
        let stream = silent_stream();
        // SAFETY: two packets were allocated.
        unsafe { std::ptr::copy_nonoverlapping(stream.as_ptr(), input.cast(), stream.len()) };
        let (mut output, mut output_apu) = (std::ptr::null_mut(), 0);
        assert_eq!(
            ApuAlloc(&mut output, &mut output_apu, 0x400, 0x100, 2),
            S_OK
        );
        // SAFETY: the ring was just allocated.
        unsafe { output.cast::<u8>().write_bytes(0x55, 0x400) };

        // As the title sets one up: two packets, input 0 valid, a ring of
        // four blocks, writable, 48 kHz mono, reading from the first frame.
        context.set(0, 2 | 1 << 20 | 4 << 22);
        context.set(1, 1 << 31 | 3 << 27);
        context.set(2, 32);
        context.set(5, input_apu);
        context.set(7, output_apu);

        let mut acp = std::ptr::null_mut();
        assert_eq!(AcpHalCreate(&mut acp), S_OK);
        // SAFETY: just created.
        let m = unsafe { (*acp).vtable };
        assert_eq!((m.connect)(acp, 0x1000, 0x1000), S_OK);
        let submit = |command: u32, words: &[u32]| {
            assert_eq!(
                (m.submit)(acp, command, 0xf1, u32::MAX, words.as_ptr().cast(), 0),
                S_OK
            );
        };
        submit(ENABLE_XMA, &[1]);
        xma().pump();
        // Full: all four blocks written (silence), the write block wrapped
        // onto the read block, and the ring no longer writable.
        assert_eq!(context.field(0, 27, 5), 0);
        assert_eq!(context.field(1, 31, 1), 0);
        // SAFETY: the ring.
        let ring = unsafe { std::slice::from_raw_parts(output.cast::<u8>(), 0x400) };
        assert!(ring.iter().all(|&b| b == 0));

        // Read four blocks at a time until the input has run out, the underrun
        // hold has flushed the overlap tail, and the ring keeps room.
        let deadline = Instant::now() + Duration::from_secs(2);
        let ended_and_drained = |x: &Xma| {
            lock(&x.slots[1].voice)
                .as_ref()
                .is_some_and(|v| v.ended && v.pcm.is_empty())
        };
        while Instant::now() < deadline {
            submit(ADVANCE_XMA_READ, &[1, 4]);
            xma().pump();
            if context.field(2, 31, 1) == 1
                && context.field(1, 31, 1) == 1
                && ended_and_drained(&xma())
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        // Six frames and the flushed tail: 3,328 samples, 26 blocks.
        let produced = |x: &Xma| lock(&x.slots[1].voice).as_ref().map(|v| v.trace.produced);
        assert_eq!(produced(&xma()), Some(26 * SAMPLES_PER_BLOCK));
        assert_eq!(context.field(0, 20, 2), 0, "input used up");
        assert_eq!(context.field(2, 26, 5), INPUT_INVALID);

        // A count near `u32::MAX` wraps the read block like any other
        // (3 + 0xffff_ffff blocks on a ring of four is block 2); the sum
        // used to overflow.
        context.set_field(9, 0, 5, 3);
        submit(ADVANCE_XMA_READ, &[1, u32::MAX]);
        assert_eq!(context.field(9, 0, 5), 2);

        submit(DISABLE_XMA, &[1]);
        assert_eq!(produced(&xma()), None);
        (m.release)(acp);
        ApuFree(input);
        ApuFree(output);
        assert_eq!(AcpHalReleaseShapeContexts(), S_OK);
    }

    /// A loop over the first two frames, which ends after the second
    /// frame's second subframe and starts two subframes into the first.
    /// Each end of the loop is cut in its own frame.
    #[test]
    fn a_loop_skips_subframes_of_its_first_frame() {
        let _serial = lock(&CONTEXT_TESTS);
        let (mut input, mut input_apu) = (std::ptr::null_mut(), 0);
        assert_eq!(ApuAlloc(&mut input, &mut input_apu, 0x1000, 0x800, 1), S_OK);
        let stream = silent_stream();
        // SAFETY: two packets were allocated.
        unsafe { std::ptr::copy_nonoverlapping(stream.as_ptr(), input.cast(), stream.len()) };

        // Frames start at bits 32, 63 and 94 of each packet.
        let (first, second, third) = (32, 63, 94);
        let (end_subframe, skip_subframes) = (1, 2);
        let mut words = [0u32; 16];
        let context = Context(words.as_mut_ptr());
        // Two packets, one loop, input 0 valid; 48 kHz mono.
        context.set(0, 2 | 1 << 12 | 1 << 20 | 4 << 22);
        context.set(
            1,
            1 << 31 | 3 << 27 | end_subframe << 12 | skip_subframes << 17,
        );
        context.set(2, first);
        context.set(3, first);
        context.set(4, second);
        context.set(5, input_apu);
        let test_tuning = Tuning {
            priority: false,
            lead_ms: 0,
            hold: Duration::ZERO,
            refill: true,
        };
        let mut voice = Voice::new(new_buffers(0), 0);
        let mut step = |expect_next: u32| {
            let before = voice.pcm.len();
            assert!(decode(context, &mut voice, &test_tuning));
            assert_eq!(context.field(2, 0, 26), expect_next);
            voice.pcm.len() - before
        };
        let subframe = xma::SUBFRAME_SAMPLES;
        // Before the loop: the first frame whole.
        assert_eq!(step(second), 4 * subframe);
        // The loop's last frame: its first two subframes, then back.
        assert_eq!(step(first), 2 * subframe, "the loop's last frame");
        assert_eq!(context.field(0, 12, 8), 0, "one loop, taken");
        // The loop's first frame again: without its first two subframes.
        assert_eq!(step(second), 2 * subframe, "the loop's first frame");
        // No loops left: both frames whole, and on to the third.
        assert_eq!(step(third), 4 * subframe);
        ApuFree(input);
    }

    #[test]
    fn voice_buffers_reused_after_disable() {
        let pool = Mutex::new(vec![new_buffers(60)]);
        let mut voice = Voice::new(take_buffers(&pool, 60), 0);
        voice.pcm.push_back(7);
        voice.frame.push(8);
        voice.encoded.push(9);
        let pcm = voice.pcm.as_slices().0.as_ptr();
        let frame = voice.frame.as_ptr();
        let encoded = voice.encoded.as_ptr();

        give_buffers(&pool, voice.into_buffers());
        let mut voice = Voice::new(take_buffers(&pool, 60), 0);
        assert!(voice.pcm.is_empty() && voice.frame.is_empty() && voice.encoded.is_empty());
        voice.pcm.push_back(0);
        assert_eq!(voice.pcm.as_slices().0.as_ptr(), pcm);
        assert_eq!(voice.frame.as_ptr(), frame);
        assert_eq!(voice.encoded.as_ptr(), encoded);
    }

    #[test]
    fn ring_blocks_wrap_at_the_ring_size() {
        assert_eq!(advance_block(4, 1, 5), 0);
        assert_eq!(advance_block(31, u32::MAX, 7), 6);

        let mut words = [0; 16];
        let context = Context(words.as_mut_ptr());
        context.set_field(0, 22, 5, 5);
        context.set_field(1, 31, 1, 1);
        context.set_field(9, 0, 5, 31);
        publish(context, 1);
        assert_eq!(context.field(0, 27, 5), 1);
        assert_eq!(context.field(1, 31, 1), 0);
    }

    #[test]
    fn dry_hold_keeps_the_tail_until_refill_or_timeout() {
        let mut words = [0; 16];
        let context = Context(words.as_mut_ptr());
        let mut tuning = Tuning {
            priority: false,
            lead_ms: 60,
            hold: Duration::from_secs(60),
            refill: true,
        };
        let mut voice = Voice::new(new_buffers(60), 0);
        voice.pcm.push_back(23);
        voice.decoder = Some(xma::Decoder::new(1, 48_000));

        assert!(!input_ready(context, &mut voice, &tuning, 0));
        assert!(voice.dry_since.is_some() && !voice.ended);
        assert_eq!(context.field(2, 26, 6), INPUT_INVALID | (1 << 5));
        assert!(input_ready(context, &mut voice, &tuning, 1));
        assert!(voice.dry_since.is_none() && !voice.ended);
        assert_eq!(context.field(2, 26, 6), 0);
        assert_eq!(voice.pcm.len(), 1);
        assert_eq!(voice.pcm.front(), Some(&23));

        tuning.hold = Duration::from_millis(1);
        voice.dry_since = Some(Instant::now() - tuning.hold);
        assert!(!input_ready(context, &mut voice, &tuning, 0));
        assert!(voice.dry_since.is_none() && voice.ended);
        assert_eq!(voice.pcm.len(), 1 + xma::FRAME_SAMPLES / 2);
        tuning.refill = false;
        assert!(!input_ready(context, &mut voice, &tuning, 2));
        tuning.refill = true;
        assert!(input_ready(context, &mut voice, &tuning, 2));
        assert!(!voice.ended);
        assert_eq!(context.field(2, 26, 6), 0);
    }

    #[test]
    fn heap_range_check_rejects_overflow_and_out_of_bounds() {
        assert!(heap_range_fits(16, 8, 8));
        assert!(heap_range_fits(16, 16, 0));
        assert!(!heap_range_fits(16, 8, 9));
        assert!(!heap_range_fits(16, usize::MAX - 7, 16));
    }

    #[test]
    fn full_message_queues_count_drops() {
        let mut acp = std::ptr::null_mut();
        assert_eq!(AcpHalCreate(&mut acp), S_OK);
        // SAFETY: just created.
        let m = unsafe { (*acp).vtable };
        assert_eq!((m.connect)(acp, 16, 2), S_OK);
        let mask = COMMAND_COMPLETED;
        assert_eq!(
            (m.submit)(
                acp,
                REGISTER_MESSAGES,
                0,
                u32::MAX,
                (&raw const mask).cast(),
                0
            ),
            S_OK
        );
        for id in 1..=4 {
            assert_eq!((m.submit)(acp, 12, id, u32::MAX, std::ptr::null(), 0), S_OK);
        }
        assert_eq!((m.message_count)(acp), 2);
        let mut message = Message {
            kind: 0,
            dropped: 0,
            usec: 0,
            data: [0; 16],
        };
        assert!((m.pop_message)(acp, &mut message) && (m.pop_message)(acp, &mut message));
        assert_eq!((m.submit)(acp, 12, 5, u32::MAX, std::ptr::null(), 0), S_OK);
        assert!((m.pop_message)(acp, &mut message));
        let dropped = message.dropped;
        assert_eq!(dropped, 2);
        (m.release)(acp);
    }

    #[test]
    fn startup_as_fmod_does_it() {
        let _serial = lock(&CONTEXT_TESTS);
        // Context arrays: rate conversion, DMA and XMA.
        let mut request = ShapeContexts {
            counts: [0x200, 0, 0, 0x400, 0x200, 0],
            arrays: [std::ptr::null_mut(); 6],
            apu: [0; 6],
        };
        assert_eq!(size_of::<ShapeContexts>(), 0x60);
        assert_eq!(AcpHalAllocateShapeContexts(&mut request), S_OK);
        let arrays = request.arrays;
        assert!(!arrays[0].is_null() && !arrays[3].is_null() && !arrays[4].is_null());
        assert!(arrays[1].is_null());
        // SAFETY: 0x200 rate-conversion contexts of 32 bytes were allocated.
        unsafe { arrays[0].cast::<u8>().write_bytes(0, 0x200 << 5) };

        // Connect, register every message but frame starts, then wait for
        // the registration to be acknowledged.
        let mut acp = std::ptr::null_mut();
        assert_eq!(AcpHalCreate(&mut acp), S_OK);
        // SAFETY: just created.
        let m = unsafe { (*acp).vtable };
        assert_eq!((m.connect)(acp, 0x804, 0x804), S_OK);
        let mask = 0xfe_u32;
        let data = (&raw const mask).cast();
        assert_eq!(
            (m.submit)(acp, REGISTER_MESSAGES, 1, u32::MAX, data, 0),
            S_OK
        );
        let mut message = Message {
            kind: 0,
            dropped: 0,
            usec: 0,
            data: [0; 16],
        };
        assert!((m.pop_message)(acp, &mut message));
        let (kind, dropped) = (message.kind, message.dropped);
        assert_eq!((kind, dropped), (COMMAND_COMPLETED, 0));
        assert_eq!(
            u64::from_le_bytes(message.data[4..12].try_into().unwrap()),
            1
        );
        assert!(!(m.pop_message)(acp, &mut message));
        assert_eq!((m.disconnect)(acp), S_OK);
        assert_eq!((m.message_count)(acp), 1, "disconnected");
        (m.release)(acp);
        assert_eq!(AcpHalReleaseShapeContexts(), S_OK);
    }

    #[test]
    fn decoder_priority_defaults_to_highest_and_honours_none_and_clamping() {
        assert_eq!(parse_decoder_priority(None), Some(2));
        assert_eq!(parse_decoder_priority(Some("none")), None);
        assert_eq!(parse_decoder_priority(Some(" none ")), None);
        assert_eq!(parse_decoder_priority(Some("0")), Some(0));
        assert_eq!(parse_decoder_priority(Some("-1")), Some(-1));
        assert_eq!(parse_decoder_priority(Some("-9")), Some(-2));
        assert_eq!(parse_decoder_priority(Some("9")), Some(2));
        assert_eq!(parse_decoder_priority(Some("bad")), Some(2));
    }

    #[test]
    fn audio_lock_is_opt_in_and_only_one_asks_for_it() {
        assert!(!audio_lock_asked(None));
        assert!(!audio_lock_asked(Some("")));
        assert!(!audio_lock_asked(Some("0")));
        assert!(!audio_lock_asked(Some("off")));
        assert!(!audio_lock_asked(Some("true")));
        assert!(audio_lock_asked(Some("1")));
        assert!(audio_lock_asked(Some(" 1 ")));
    }

    #[test]
    fn the_lock_cap_fits_a_gibibyte_and_never_wraps_past_it() {
        assert!(lock_fits(0, AUDIO_LOCK_CAP));
        assert!(!lock_fits(1, AUDIO_LOCK_CAP));
        assert!(!lock_fits(AUDIO_LOCK_CAP, 1));
        assert!(lock_fits(AUDIO_LOCK_CAP - 1, 1));
        // A huge request saturates rather than wrapping under the cap.
        assert!(!lock_fits(0, usize::MAX));
        assert!(!lock_fits(AUDIO_LOCK_CAP, usize::MAX));
    }

    #[test]
    fn the_cap_refusal_is_warned_once() {
        let warned = std::sync::atomic::AtomicBool::new(false);
        assert!(cap_refusal_first(&warned));
        assert!(!cap_refusal_first(&warned));
        assert!(!cap_refusal_first(&warned));
    }

    #[test]
    fn the_working_set_quota_grows_by_twice_the_block_at_least_64_mib() {
        let mib = 1usize << 20;
        // A small block still asks for 64 MiB of headroom (the max grows by
        // the same need on top of the new min).
        assert_eq!(working_set_grow(0, 0, 4096), (64 * mib, 128 * mib));
        // A large one asks for twice its size.
        assert_eq!(working_set_grow(0, 0, 128 * mib), (256 * mib, 512 * mib));
        // The current quota is kept and added to; the max never under the min.
        assert_eq!(working_set_grow(100 * mib, 50 * mib, 4096), (164 * mib, 228 * mib));
        // Overflow saturates.
        assert_eq!(working_set_grow(usize::MAX, usize::MAX, usize::MAX), (usize::MAX, usize::MAX));
    }

    /// With the switch off nothing is locked; with it on a block is held in
    /// the working set and counted, and freeing it unlocks and uncounts it.
    /// The cap refuses a block that would pass 1 GiB. Runs under the heap's
    /// serial lock (the accounting is process-wide).
    #[test]
    fn audio_pages_lock_and_unlock_with_the_switch_and_the_cap() {
        let _serial = lock(&CONTEXT_TESTS);
        use std::sync::atomic::Ordering::Relaxed;
        let locked = || AUDIO_LOCKED.load(Relaxed);
        let block_locked = |ptr: *mut u8| lock(&HEAP).blocks[&(ptr as usize)].locked;

        // OFF: nothing locked, nothing counted.
        TEST_LOCK_OVERRIDE.store(1, Relaxed);
        let before = locked();
        let (mut ptr, mut apu) = (std::ptr::null_mut(), 0);
        assert_eq!(ApuAlloc(&mut ptr, &mut apu, 0x1000, 0x1000, 1), S_OK);
        assert!(!block_locked(ptr.cast()));
        assert_eq!(locked(), before);
        ApuFree(ptr);
        assert_eq!(locked(), before);

        // ON: a block is locked and counted, freeing it unlocks and uncounts.
        TEST_LOCK_OVERRIDE.store(2, Relaxed);
        assert_eq!(ApuAlloc(&mut ptr, &mut apu, 0x1000, 0x1000, 1), S_OK);
        #[cfg(windows)]
        {
            assert!(block_locked(ptr.cast()));
            assert_eq!(locked(), before + 0x1000);
        }
        ApuFree(ptr);
        assert_eq!(locked(), before);

        // The cap: with almost 1 GiB already held, a block that would pass it
        // is not locked (and the accounting does not move).
        let headroom = 0x1000usize;
        AUDIO_LOCKED.fetch_add(AUDIO_LOCK_CAP - headroom, Relaxed);
        assert_eq!(ApuAlloc(&mut ptr, &mut apu, 0x2000, 0x1000, 1), S_OK);
        assert!(!block_locked(ptr.cast()), "past the 1 GiB cap");
        assert_eq!(locked(), AUDIO_LOCK_CAP - headroom);
        ApuFree(ptr);
        // A block that still fits is locked.
        assert_eq!(ApuAlloc(&mut ptr, &mut apu, 0x1000, 0x1000, 1), S_OK);
        #[cfg(windows)]
        {
            assert!(block_locked(ptr.cast()));
            assert_eq!(locked(), AUDIO_LOCK_CAP);
        }
        ApuFree(ptr);
        AUDIO_LOCKED.fetch_sub(AUDIO_LOCK_CAP - headroom, Relaxed);
        assert_eq!(locked(), before);
        TEST_LOCK_OVERRIDE.store(0, Relaxed);
    }
}
