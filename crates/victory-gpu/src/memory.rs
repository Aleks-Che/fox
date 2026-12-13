//! Title memory by address, for translated shaders that read and write
//! through raw 40-bit addresses (`victory_shader::emit::SLOT_MEMORY`: the
//! console's ray-tracing structure builder and the programs that walk its
//! structures; the structures themselves lie in plain title memory, in no
//! buffer object).
//!
//! A 64 KiB page in a title buffer that holds all of it is in that buffer's
//! copy ([`crate::shadow`]), which every other access uses. A page outside
//! buffers has a page of its own in an **arena**: memory of ours with a copy
//! on the card ([`crate::shadow::by_address`]). The streamed structures lie
//! anywhere between other data (6.6 GB of title memory in 4 MiB windows, run
//! light-1; 8 GB in windows of 256 KiB, light-2), so a page is what is kept.
//!
//! This module keeps what a shader needs to find the pages:
//!
//! - the **directory**: per 64 KiB page of title address space the number
//!   of the copy that holds the page (0: none) and the page's byte offset
//!   in it; one for all lists, entries only ever go from empty to filled.
//!   The CPU writes it in memory of its own and shaders read a copy of that
//!   on the card, brought up to date as title memory is (over the bus, every
//!   step of every ray waited for it);
//! - per view heap a run of slots with a raw unordered access view of each
//!   numbered copy (slot 0 of the run: a null view, for pages without a
//!   copy);
//! - the **faults**: the page numbers shaders found empty, read back here
//!   once a frame, so the pages are there from the next frame on. A pointer a
//!   shader takes out of memory cannot be known before it runs.
//!
//! **A page that is not there when a shader touches it is a lost access**:
//! the read gives 0, the store is dropped, and the fault note only helps
//! the next frame. For the structure builder that is the same as a dropped
//! stage, so before one of its dispatches the host makes ready what it can
//! see the dispatch name:
//!
//! - 256 KiB from each root view outside buffers, and where title memory has a
//!   packed ("dehydrated") structure there, all of it: the title ships its
//!   structures packed, and the builder's rehydration stages unpack each in
//!   place once it is streamed in;
//! - 4 MiB from each unordered access view outside buffers (structures built);
//! - the page of each pair of root constants that is a title address and of
//!   each root constant that is one in 256-byte units;
//! - the first page of every structure a list's upload memory names
//!   (a top-level build's instances).
//!
//! **What comes back to title memory**: what the builder stores in title
//! buffers of at most [`BACK`] bytes it names (the sizes the title reads to
//! make a structure smaller). Structures and scratch memory stay on the card
//! (the first whole run of the builder wrote garbage over the title's
//! objects). So an arena's page is the only place a structure is whole, and
//! title memory must not go over it: of a page the title wrote only the
//! dwords that changed since they were last taken go up. A packed structure
//! goes up whole when the builder comes to it, whatever is known of it: the
//! same bytes streamed in again do not differ from those last taken, and the
//! card holds them unpacked (run light-3: a quarter of the structures
//! unpacked a second time, into garbage all over their neighbours).
//!
//! **Stores are bounded**: a structure the builder misreads makes it store
//! anywhere. Pages of title buffers take its stores only once one of its
//! dispatches was given that buffer as an unordered access view (its scratch
//! memory, its results); what else a store reaches is an arena's.
//!
//! A packed structure is gone when title memory has no header of it any more
//! (looked at over [`SWEEP`] frames); the pages it alone has are given back.
//!
//! shortcut: a page held for anything else is kept for the rest of the run.
//! shortcut: pages a list does not name are looked at again in turn, over
//! [`SWEEP`] frames.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use victory_shader::emit::{MEMORY_FAULTS, MEMORY_PAGES, MEMORY_READ_ONLY, MEMORY_REFUSED};
use windows::Win32::Graphics::Direct3D12::*;

use crate::descriptor::host::HostHeap;
use crate::host::{HostList, host};
use crate::shadow::Shadow;

/// Flag bits stored in the top bits of a directory entry's first dword.
const ENTRY_FLAGS: u32 = MEMORY_READ_ONLY | MEMORY_REFUSED;

/// Sentinel written to dword 0 and the trailing dword of the device-local fault
/// buffer so CPU readback knows a `CopyBufferRegion` completed without stalling
/// on a fence. Shaders only write dwords `1..MEMORY_FAULTS`.
const FAULT_SENTINEL: u32 = 0x5A5A_A5A5;
const FAULT_DWORDS: usize = MEMORY_FAULTS as usize + 1;
const FAULT_BYTES: u64 = (FAULT_DWORDS as u64 * 4).next_multiple_of(256);
const FAULT_RING: usize = 4;

fn card_faults() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CARD_FAULTS").is_none_or(|v| v != "0"))
}

fn buffer_barrier(buffer: &ID3D12Resource, before: D3D12_RESOURCE_STATES, after: D3D12_RESOURCE_STATES) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                // SAFETY: the same pointer, not counted; the barrier is used
                // while the buffer lives.
                pResource: unsafe { std::mem::transmute_copy(buffer) },
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    }
}

/// Backing storage for `SLOT_FAULTS`.
enum Faults {
    /// Legacy PCIe-mapped shared buffer (`VICTORY_CARD_FAULTS=0` or fallback).
    Shared {
        buffer: ID3D12Resource,
        data: *mut u32,
        gpu: u64,
    },
    /// Device-local (`DEFAULT` VRAM) UAV buffer copied into a ring of readback
    /// buffers once per frame and cleared on the GPU (zero PCIe shader stores).
    Card {
        gpu_buffer: ID3D12Resource,
        gpu: u64,
        zero: ID3D12Resource,
        ring: [(ID3D12Resource, *mut u32, Option<u64>); FAULT_RING],
        next: usize,
        primed: bool,
        copied_frame: u64,
    },
}

impl Faults {
    fn new(host: &crate::host::Host) -> Option<Faults> {
        if card_faults()
            && let Some(card) = Self::new_card(host)
        {
            return Some(card);
        }
        let (buffer, data) = host.shared_buffer(u64::from(MEMORY_FAULTS) * 4)?;
        crate::host::name(&buffer, || "title memory by address: faults".into());
        // SAFETY: a fresh mapping of at least that many bytes.
        unsafe { std::ptr::write_bytes(data, 0, MEMORY_FAULTS as usize * 4) };
        // SAFETY: a live buffer.
        let gpu = unsafe { buffer.GetGPUVirtualAddress() };
        Some(Faults::Shared {
            buffer,
            data: data.cast::<u32>(),
            gpu,
        })
    }

    fn new_card(host: &crate::host::Host) -> Option<Faults> {
        let gpu_buffer = host.uav_buffer(FAULT_BYTES)?;
        crate::host::name(&gpu_buffer, || "title memory by address: faults (card)".into());
        // SAFETY: a live buffer.
        let gpu = unsafe { gpu_buffer.GetGPUVirtualAddress() };
        let (zero, zero_ptr) = host.upload_buffer(FAULT_BYTES)?;
        crate::host::name(&zero, || "title memory by address: faults clear".into());
        // SAFETY: a fresh mapping of `FAULT_BYTES`.
        unsafe {
            std::ptr::write_bytes(zero_ptr, 0, FAULT_BYTES as usize);
            zero_ptr.cast::<u32>().write(FAULT_SENTINEL);
            zero_ptr.cast::<u32>().add(MEMORY_FAULTS as usize).write(FAULT_SENTINEL);
        }
        let mut slots: Vec<(ID3D12Resource, *mut u32, Option<u64>)> = Vec::with_capacity(FAULT_RING);
        for i in 0..FAULT_RING {
            let rb = host.read_back_buffer(FAULT_BYTES)?;
            crate::host::name(&rb, || format!("title memory by address: faults readback {i}"));
            let mut ptr = std::ptr::null_mut();
            // SAFETY: a freshly created readback buffer of `FAULT_BYTES`.
            unsafe { rb.Map(0, None, Some(&mut ptr)) }.ok()?;
            // SAFETY: a fresh mapping of `FAULT_BYTES`.
            unsafe { std::ptr::write_bytes(ptr.cast::<u8>(), 0, FAULT_BYTES as usize) };
            slots.push((rb, ptr.cast::<u32>(), None));
        }
        let ring: [(ID3D12Resource, *mut u32, Option<u64>); FAULT_RING] = slots.try_into().ok()?;
        Some(Faults::Card {
            gpu_buffer,
            gpu,
            zero,
            ring,
            next: 0,
            primed: false,
            copied_frame: u64::MAX,
        })
    }

    fn gpu(&self) -> u64 {
        match self {
            Faults::Shared { gpu, .. } | Faults::Card { gpu, .. } => *gpu,
        }
    }

    fn buffer(&self) -> &ID3D12Resource {
        match self {
            Faults::Shared { buffer, .. } => buffer,
            Faults::Card { gpu_buffer, .. } => gpu_buffer,
        }
    }

    /// Reads any completed fault page numbers into `pages`.
    fn drain(&mut self, pages: &mut Vec<u64>) {
        match self {
            Faults::Shared { data, .. } => {
                for i in 1..MEMORY_FAULTS as usize {
                    // SAFETY: inside the faults' mapping; the GPU may be writing,
                    // a number missed now is written again next frame.
                    let at = unsafe { data.add(i) };
                    // SAFETY: as above.
                    let page = unsafe { at.read_volatile() };
                    if page != 0 {
                        pages.push(u64::from(page));
                        // SAFETY: as above.
                        unsafe { at.write_volatile(0) };
                    }
                }
            }
            Faults::Card { ring, .. } => {
                for (_, ptr, in_flight) in ring.iter_mut() {
                    if in_flight.is_none() {
                        continue;
                    }
                    // SAFETY: inside the mapped readback buffer of `FAULT_BYTES`.
                    let head = unsafe { ptr.read_volatile() };
                    // SAFETY: as above.
                    let tail = unsafe { ptr.add(MEMORY_FAULTS as usize).read_volatile() };
                    if head != FAULT_SENTINEL || tail != FAULT_SENTINEL {
                        continue;
                    }
                    std::sync::atomic::fence(std::sync::atomic::Ordering::Acquire);
                    for i in 1..MEMORY_FAULTS as usize {
                        // SAFETY: copy completed (both sentinels observed).
                        let page = unsafe { ptr.add(i).read() };
                        if page != 0 {
                            pages.push(u64::from(page));
                        }
                    }
                    // SAFETY: slot is now owned by CPU until re-scheduled.
                    unsafe {
                        std::ptr::write_bytes(ptr.cast::<u8>(), 0, FAULT_DWORDS * 4);
                    }
                    *in_flight = None;
                }
            }
        }
    }

    /// On the first by-address use of a list each frame, copies `gpu_buffer`
    /// to a free readback ring slot and clears it in VRAM.
    fn schedule_copy(&mut self, list: &HostList, frame: u64) {
        let Faults::Card {
            gpu_buffer,
            zero,
            ring,
            next,
            primed,
            copied_frame,
            ..
        } = self
        else {
            return;
        };
        if !*primed {
            // SAFETY: open list; `gpu_buffer` starts in COMMON and has not been
            // used by `list` yet (`first_read`).
            unsafe {
                list.list.ResourceBarrier(&[buffer_barrier(
                    gpu_buffer,
                    D3D12_RESOURCE_STATE_COMMON,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                )]);
                list.list.CopyBufferRegion(&*gpu_buffer, 0, &*zero, 0, FAULT_BYTES);
                list.list.ResourceBarrier(&[buffer_barrier(
                    gpu_buffer,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_COMMON,
                )]);
            }
            list.keep(zero);
            *primed = true;
            *copied_frame = frame;
            return;
        }
        if *copied_frame == frame {
            return;
        }
        let Some(offset) = (0..FAULT_RING).find(|&o| {
            let slot = &ring[(*next + o) % FAULT_RING];
            slot.2.is_none_or(|f| frame >= f.saturating_add(16))
        }) else {
            return;
        };
        let idx = (*next + offset) % FAULT_RING;
        let (ref rb, ptr, ref mut in_flight) = ring[idx];
        if in_flight.is_some() {
            // Stale slot (e.g. from a list that was dropped without running): clear before reuse.
            // SAFETY: inside mapped readback buffer.
            unsafe { std::ptr::write_bytes(ptr.cast::<u8>(), 0, FAULT_DWORDS * 4) };
        }
        // SAFETY: open list; `gpu_buffer` is in COMMON (decayed after prior submit,
        // unused so far on `list`), `rb` is COPY_DEST, `zero` is GENERIC_READ.
        unsafe {
            list.list.ResourceBarrier(&[buffer_barrier(
                gpu_buffer,
                D3D12_RESOURCE_STATE_COMMON,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            list.list.CopyBufferRegion(rb, 0, &*gpu_buffer, 0, FAULT_BYTES);
            list.list.ResourceBarrier(&[buffer_barrier(
                gpu_buffer,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
                D3D12_RESOURCE_STATE_COPY_DEST,
            )]);
            list.list.CopyBufferRegion(&*gpu_buffer, 0, &*zero, 0, FAULT_BYTES);
            list.list.ResourceBarrier(&[buffer_barrier(
                gpu_buffer,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_COMMON,
            )]);
        }
        list.keep(rb);
        list.keep(zero);
        *in_flight = Some(frame);
        *next = (idx + 1) % FAULT_RING;
        *copied_frame = frame;
    }
}

/// Copies that can be numbered (the run of heap slots is one longer).
const COPIES: u32 = (1 << 12) - 1;
/// A directory page.
const PAGE: u64 = 1 << 16;
/// An arena's bytes.
const ARENA: u64 = 64 << 20;
/// What is compared at a time.
const PIECE: usize = 4096;
/// Pages held, at most (3 GiB).
const MOST: usize = 3 << 14;
/// Pages of title memory with small title buffers in them, at most.
const WINDOWS: usize = 512;
/// The biggest packed structure taken for one.
const PACKED: u64 = 64 << 20;
/// For so many frames what a page holds may still be on its way.
const YOUNG: u64 = 4;
/// Free pages there are, at least, when a list is recorded.
const SPARE: usize = 1024;
/// A packed structure not named for so many frames is another one.
const AGAIN: u64 = 8;
/// From a root view; from one that is written (a structure being built).
const VIEW: u64 = 256 << 10;
const BUILT: u64 = 4 << 20;
/// The biggest title buffer whose builder results come back.
const BACK: u64 = 256 << 10;
/// Default pages taken from shader faults, per frame and in total
/// (`VICTORY_MEMORY_FAULTS` / `VICTORY_MEMORY_FAULTS_ALL` override).
/// A ray in a corrupt structure can touch wild addresses, so per-frame
/// intake is bounded and [`MOST`] caps total arena pages; 2,048 total
/// (128 MiB) was exhausted in the opening 19 seconds on streamed cutscenes,
/// leaving subsequent BVH/geometry pages permanently reading zero (`made=0`).
const DEFAULT_FAULTS: usize = 256;
const DEFAULT_FAULTS_ALL: usize = 16_384;

fn parse_limit(value: Option<&str>, default: usize) -> usize {
    value
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(default)
        .min(MOST)
}

fn faults_per_frame() -> usize {
    static LIMIT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(|| {
        parse_limit(
            std::env::var("VICTORY_MEMORY_FAULTS").ok().as_deref(),
            DEFAULT_FAULTS,
        )
    })
}

fn faults_total() -> usize {
    static LIMIT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *LIMIT.get_or_init(|| {
        parse_limit(
            std::env::var("VICTORY_MEMORY_FAULTS_ALL").ok().as_deref(),
            DEFAULT_FAULTS_ALL,
        )
    })
}
/// Frames over which every page is looked at once.
const SWEEP: usize = 128;

/// What a draw or dispatch does with title memory by address.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Use {
    Reads,
    /// Stores by address, as the structure builder; `back`: its results in
    /// small title buffers come back.
    Builds { back: bool },
}

/// A page of title memory in an arena.
struct Held {
    /// Where in the arena's memory, and the arena's place in `copies`.
    at: usize,
    copy: usize,
    /// The write-watch asking after which it was last taken (0: never).
    taken: u64,
    /// The frame it was last looked at in, and the one it came in.
    looked: u64,
    born: u64,
    /// Packed structures that have bytes in it, and whether it is held for
    /// them alone.
    owners: u32,
    theirs: bool,
}

/// A packed structure the builder came to.
struct Packed {
    /// The frame it last did.
    frame: u64,
    len: u64,
    /// Its first two dwords in title memory.
    header: u64,
}

/// Frames an orphaned numbered copy (`Arc::strong_count == 1`, sole owner is
/// `memory.rs`) must remain unreferenced before its slot and directory entries
/// are reclaimed (`VICTORY_MEMORY_ORPHANS=1`, #468).
const ORPHAN_IDLE_FRAMES: u64 = 8;

fn parse_orphans_on(raw: Option<&str>) -> bool {
    raw.is_some_and(|v| matches!(v.trim(), "1" | "on" | "true"))
}

fn orphans_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| parse_orphans_on(std::env::var("VICTORY_MEMORY_ORPHANS").ok().as_deref()))
}

/// Evaluates whether a non-arena copy entry is eligible for orphan reclamation
/// at `frame`, updating its `idle_since` timestamp.
fn orphan_ready(idle_since: &mut Option<u64>, sole_owner: bool, frame: u64) -> bool {
    if !sole_owner {
        *idle_since = None;
        return false;
    }
    let since = *idle_since.get_or_insert(frame);
    frame.saturating_sub(since) >= ORPHAN_IDLE_FRAMES
}

/// A numbered copy in `Memory::copies`.
struct CopyEntry {
    shadow: Arc<Shadow>,
    /// Monotonic hand-out ID (unique over the run; lets `HeapRun` detect reused slots).
    id: u64,
    /// Arena copies are managed by `Memory::arenas`/`pages` and never orphan-evicted.
    arena: bool,
    /// First frame this copy was seen with `Arc::strong_count == 1`.
    idle_since: Option<u64>,
    /// Directory pages filled for this copy (cleared on orphan reclamation).
    pages: Vec<u32>,
}

/// Per host view heap run of `COPIES + 1` dynamic UAV slots.
struct HeapRun {
    base: u32,
    shown: Vec<u64>,
    handed: u64,
}

struct Memory {
    /// The CPU's entries (number, offset), and the copy shaders read.
    directory: (*mut u32, Arc<Shadow>),
    faults: Faults,
    /// Copy `n` is `copies[n - 1]`; `None`: slot freed for reuse (`free_copies`).
    copies: Vec<Option<CopyEntry>>,
    /// Freed indices in `copies` available for reuse (`VICTORY_MEMORY_ORPHANS=1`).
    free_copies: Vec<usize>,
    /// Monotonic hand-out counter bumped whenever a copy is assigned or reclaimed.
    handed: u64,
    /// Places of title buffers' copies among `copies`.
    numbers: HashMap<usize, usize>,
    /// Arenas: place in `copies`, address.
    arenas: Vec<(usize, usize)>,
    /// By title page.
    pages: HashMap<u64, Held>,
    /// Their numbers in the order they came, and where the sweep is.
    order: Vec<u64>,
    sweep: usize,
    /// Windows of title memory itself ([`Memory::map`]).
    windows: usize,
    /// Packed structures the builder came to: the frame it last did.
    packed: HashMap<u64, Packed>,
    /// Their addresses in the order they came, and where the sweep is.
    packed_order: Vec<u64>,
    packed_sweep: usize,
    /// Places of pages that are free: the copy, the address in the arena.
    free: Vec<(usize, usize)>,
    /// Copies of title buffers the builder may store in.
    open: HashSet<usize>,
    /// Pages taken from faults.
    faulted: usize,
    /// Per host view heap (by address): its run of slots and per-slot hand-out IDs.
    heaps: HashMap<usize, HeapRun>,
    /// The frame the faults were last read in.
    frame: u64,
    /// Pages asked for this frame that are not the title's memory.
    refused: HashSet<u64>,
    /// Pages in `0x1_0000..MEMORY_PAGES - 1` currently marked `MEMORY_REFUSED`
    /// in `directory`, swept periodically so pages mapped later by streaming
    /// can be cleared back to 0 without persistent GPU fault storms.
    refused_marked: HashSet<u64>,
    refused_order: Vec<u64>,
    refused_sweep: usize,
    stats: Stats,
    #[cfg(feature = "diagnostics")]
    dump: dump::Dump,
    #[cfg(feature = "diagnostics")]
    trace: trace::Trace,
}

/// Since the last report.
#[derive(Default)]
struct Stats {
    from: Option<(std::time::Instant, u64)>,
    uses: [u64; 2],
    faults: u64,
    unknown: u64,
    back: u64,
    /// Pages looked at, bytes that changed, packed structures sent.
    looked: u64,
    changed: u64,
    packed: u64,
    packed_bytes: u64,
    gone: u64,
    /// Orphaned copies reclaimed (`VICTORY_MEMORY_ORPHANS=1`).
    orphans_reclaimed: u64,
    /// Pages that came for an address in constants, a written view, another
    /// view, a structure named in upload memory.
    came: [u64; 4],
    micros: u64,
}

// SAFETY: the mappings are of memory the struct owns; all access is under
// the mutex.
unsafe impl Send for Memory {}

static MEMORY: Mutex<Option<Memory>> = Mutex::new(None);

/// Evicts a dropped [`HostHeap`]'s raw address from `MEMORY.heaps` so allocator
/// reuse cannot alias stale `(base, made)` dynamic UAV slots onto a new heap at
/// the same address (#1836).
pub(crate) fn forget_heap(host: &crate::descriptor::host::HostHeap) {
    let key = std::ptr::from_ref(host) as usize;
    if let Some(m) = MEMORY.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        m.heaps.remove(&key);
    }
}

/// What a draw binds.
pub(crate) struct Ready {
    pub(crate) directory: u64,
    pub(crate) faults: u64,
    /// The view heap slot of the null view; copy `n`'s view is `n` further.
    pub(crate) base: u32,
}

impl Memory {
    fn new() -> Option<Memory> {
        let host = host()?;
        let bytes = u64::from(MEMORY_PAGES) * 8;
        // Zeroed, and watched for writes as the title's memory is.
        let entries = crate::upload::reserve(bytes as usize)?;
        let entries_ptr = entries as *mut u32;
        // Pre-mark addresses below 4 GiB and the clamped overflow sentinel as
        // `MEMORY_REFUSED` so wild/null pointers never trigger GPU fault stores.
        for page in 0..0x1_0000usize {
            // SAFETY: inside the freshly reserved directory before any shader reads it.
            unsafe { entries_ptr.add(page * 2).write_volatile(MEMORY_REFUSED) };
        }
        // SAFETY: last entry of the directory.
        unsafe { entries_ptr.add((MEMORY_PAGES as usize - 1) * 2).write_volatile(MEMORY_REFUSED) };
        let directory = crate::shadow::by_address(entries as u64, bytes)?;
        crate::host::name(&directory.buffer, || "title memory by address: directory".into());
        let faults = Faults::new(host)?;
        tracing::info!(
            card_faults = matches!(faults, Faults::Card { .. }),
            "title memory by address: a shader reads or writes through raw addresses"
        );
        Some(Memory {
            directory: (entries_ptr, directory),
            faults,
            copies: Vec::new(),
            free_copies: Vec::new(),
            handed: 0,
            numbers: HashMap::new(),
            arenas: Vec::new(),
            pages: HashMap::new(),
            order: Vec::new(),
            sweep: 0,
            windows: 0,
            packed: HashMap::new(),
            packed_order: Vec::new(),
            packed_sweep: 0,
            free: Vec::new(),
            open: Default::default(),
            faulted: 0,
            heaps: HashMap::new(),
            frame: u64::MAX,
            refused: Default::default(),
            refused_marked: Default::default(),
            refused_order: Vec::new(),
            refused_sweep: 0,
            stats: Stats::default(),
            #[cfg(feature = "diagnostics")]
            dump: Default::default(),
            #[cfg(feature = "diagnostics")]
            trace: Default::default(),
        })
    }

    /// The directory's entry of `page`.
    fn entry(&self, page: u64) -> *mut u32 {
        debug_assert!(page < u64::from(MEMORY_PAGES));
        // SAFETY: inside the directory.
        unsafe { self.directory.0.add(page as usize * 2) }
    }

    /// The place in `copies` of the copy that holds `page`, if one does.
    fn copy_of(&self, page: u64) -> Option<usize> {
        if page >= u64::from(MEMORY_PAGES) {
            return None;
        }
        // SAFETY: an entry of the directory.
        ((unsafe { self.entry(page).read() } & !ENTRY_FLAGS) as usize).checked_sub(1)
    }

    /// Marks an empty directory entry as `MEMORY_REFUSED` so shaders stop
    /// writing fault records for it until streaming maps title memory there.
    fn mark_refused(&mut self, page: u64) {
        if page < 0x1_0000 || page >= u64::from(MEMORY_PAGES) - 1 {
            return;
        }
        let entry = self.entry(page);
        // SAFETY: an entry of the directory, under the mutex.
        if unsafe { entry.read() } == 0 {
            // SAFETY: as above.
            unsafe { entry.write_volatile(MEMORY_REFUSED) };
            crate::watch::wrote(entry as usize, 8);
            if self.refused_marked.insert(page) {
                self.refused_order.push(page);
            }
        }
    }

    /// Whether `page` can be given a place: in the directory, not turned down
    /// this frame, and the title's GPU memory. (A shader's pointer, or a
    /// constant taken for an address, may be anything.)
    fn possible(&mut self, page: u64) -> bool {
        // Not the last entry: addresses past the directory read it, and it
        // stays empty.
        if page < 0x1_0000 || page >= u64::from(MEMORY_PAGES) - 1 || self.refused.contains(&page) {
            return false;
        }
        let at = (page * PAGE) as usize;
        let ours = crate::texture::committed(at as *const u8, PAGE as usize)
            && crate::watch::writes(at, at + PAGE as usize, true).is_some();
        if !ours {
            self.refused.insert(page);
            self.mark_refused(page);
            self.stats.unknown += 1;
        }
        ours
    }

    /// Gives a copy a number, reusing a freed orphan slot when available.
    fn number(&mut self, shadow: Arc<Shadow>, arena: bool) -> Option<usize> {
        let key = Arc::as_ptr(&shadow) as usize;
        if let Some(&n) = self.numbers.get(&key) {
            return Some(n);
        }
        // SAFETY: a live buffer.
        let flags = unsafe { shadow.buffer.GetDesc() }.Flags;
        if flags.0 & D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS.0 == 0 {
            return None;
        }
        let n = if let Some(slot) = self.free_copies.pop() {
            slot
        } else {
            if self.copies.len() >= COPIES as usize {
                static ONCE: std::sync::Once = std::sync::Once::new();
                ONCE.call_once(|| tracing::warn!(COPIES, "title memory by address: no number left for another copy; its pages read zeros"));
                return None;
            }
            self.copies.push(None);
            self.copies.len() - 1
        };
        self.handed = self.handed.wrapping_add(1).max(1);
        self.copies[n] = Some(CopyEntry {
            shadow,
            id: self.handed,
            arena,
            idle_since: None,
            pages: Vec::new(),
        });
        self.numbers.insert(key, n);
        Some(n)
    }

    /// Reclaims orphaned non-arena copies (`Arc::strong_count == 1`) that have
    /// been unreferenced for at least [`ORPHAN_IDLE_FRAMES`] frames (#468).
    /// Returns the evicted `Arc<Shadow>` handles so the caller drops their
    /// D3D12 COM buffers **outside** the `MEMORY` mutex.
    fn reclaim_orphans(&mut self, frame: u64) -> Vec<Arc<Shadow>> {
        if !orphans_on() {
            return Vec::new();
        }
        let mut evict = Vec::new();
        for (n, slot) in self.copies.iter_mut().enumerate() {
            let Some(entry) = slot.as_mut() else {
                continue;
            };
            if entry.arena {
                continue;
            }
            let sole = Arc::strong_count(&entry.shadow) == 1;
            if orphan_ready(&mut entry.idle_since, sole, frame) {
                evict.push(n);
            }
        }
        if evict.is_empty() {
            return Vec::new();
        }
        let mut dropped = Vec::with_capacity(evict.len());
        for n in evict {
            let Some(entry) = self.copies[n].take() else {
                continue;
            };
            let key = Arc::as_ptr(&entry.shadow) as usize;
            self.numbers.remove(&key);
            self.open.remove(&n);
            for page in entry.pages {
                let p = u64::from(page);
                if self.copy_of(p) == Some(n) {
                    let dir = self.entry(p);
                    // SAFETY: clearing our own directory entry under the mutex.
                    unsafe {
                        dir.write_volatile(0);
                        std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
                        dir.add(1).write_volatile(0);
                    }
                    crate::watch::wrote(dir as usize, 8);
                }
            }
            self.free_copies.push(n);
            self.handed = self.handed.wrapping_add(1).max(1);
            self.stats.orphans_reclaimed += 1;
            dropped.push(entry.shadow);
        }
        dropped
    }

    /// Gives `page` a place, if it has none and the memory is the title's;
    /// whether it has one then.
    fn map(&mut self, page: u64) -> bool {
        if self.copy_of(page).is_some() {
            return true;
        }
        if !self.possible(page) {
            return false;
        }
        let start = page * PAGE;
        if crate::shadow::in_buffer(start, PAGE).is_some() {
            let Some(shadow) = crate::shadow::find(start, PAGE) else {
                return false;
            };
            let fresh = !self.numbers.contains_key(&(Arc::as_ptr(&shadow) as usize));
            let Some(n) = self.number(shadow.clone(), false) else {
                return false;
            };
            // Every page the copy holds whole, not only the one asked for.
            // shortcut: a page of a title buffer inside this one that has a
            // copy of its own is given this copy too.
            if fresh {
                let (first, len) = shadow.span();
                let mut at = first.next_multiple_of(PAGE);
                while at + PAGE <= first + len && at / PAGE < u64::from(MEMORY_PAGES) - 1 {
                    let p = at / PAGE;
                    let entry = self.entry(p);
                    // SAFETY: an entry of the directory.
                    if unsafe { entry.read() } & !ENTRY_FLAGS == 0 {
                        close(entry, n, at - first);
                        if let Some(c) = self.copies[n].as_mut() {
                            c.pages.push(p as u32);
                        }
                    }
                    at += PAGE;
                }
            }
            // SAFETY: as above.
            if unsafe { self.entry(page).read() } & !ENTRY_FLAGS == 0 {
                close(self.entry(page), n, start - shadow.span().0);
                if let Some(c) = self.copies[n].as_mut() {
                    c.pages.push(page as u32);
                }
            }
            return true;
        }
        // Small title buffers in it: what the builder stores in them comes
        // back, so title memory itself.
        if self.windows < WINDOWS && crate::shadow::small_buffer_in(start, PAGE, BACK) {
            if let Some(shadow) = crate::shadow::by_address(start, PAGE)
                && let Some(n) = self.number(shadow, false)
            {
                self.windows += 1;
                fill(self.entry(page), n, 0);
                if let Some(c) = self.copies[n].as_mut() {
                    c.pages.push(page as u32);
                }
                return true;
            }
            return false;
        }
        if self.pages.len() >= MOST {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| tracing::warn!(MOST, "title memory by address: no more pages are taken; others read zeros"));
            return false;
        }
        if let Some((copy, at)) = self.free.pop() {
            self.hold(page, at, copy);
            return true;
        }
        if !self.another() {
            return false;
        }
        let Some((copy, at)) = self.free.pop() else {
            return false;
        };
        self.hold(page, at, copy);
        true
    }

    /// Another arena's pages.
    fn another(&mut self) -> bool {
        let Some(at) = crate::upload::reserve(ARENA as usize) else {
            return false;
        };
        let Some(n) = crate::shadow::by_address(at as u64, ARENA).and_then(|s| self.number(s, true)) else {
            return false;
        };
        self.arenas.push((n, at));
        // The lowest first.
        self.free.extend((0..(ARENA / PAGE) as usize).rev().map(|i| (n, at + i * PAGE as usize)));
        true
    }

    /// `page` is held at `at` in the arena that is `copy`.
    fn hold(&mut self, page: u64, at: usize, copy: usize) {
        let Some(entry) = self.copies[copy].as_ref() else {
            return;
        };
        let base = entry.shadow.span().0;
        self.pages.insert(page, Held { at, copy, taken: 0, looked: u64::MAX, born: self.frame, owners: 0, theirs: false });
        self.order.push(page);
        fill(self.entry(page), copy, at as u64 - base);
    }

    /// The packed structure at `address` is gone: the pages it alone had are
    /// given back.
    fn gone(&mut self, address: u64) {
        let Some(packed) = self.packed.remove(&address) else { return };
        for page in address / PAGE..=(address + packed.len - 1) / PAGE {
            let Some(held) = self.pages.get_mut(&page) else { continue };
            held.owners = held.owners.saturating_sub(1);
            if held.owners == 0 && held.theirs {
                self.free.push((held.copy, held.at));
                self.pages.remove(&page);
                // SAFETY: an entry of the directory, under the mutex.
                unsafe { self.entry(page).write_volatile(0) };
            }
        }
        self.stats.gone += 1;
    }

    /// Whether the packed structure at `address` is still in title memory.
    fn there(&self, address: u64) -> bool {
        let mut header = [0u8; 8];
        crate::texture::committed(address as *const u8, 8) && {
            crate::host::copy_mapped(header.as_mut_ptr(), address as *const u8, 8, false);
            self.packed.get(&address).is_some_and(|p| p.header == u64::from_le_bytes(header))
        }
    }

    /// Looks at some of the pages and packed structures again.
    fn look_again(&mut self) {
        for _ in 0..self.order.len().div_ceil(SWEEP) {
            self.sweep = (self.sweep + 1) % self.order.len();
            let page = self.order[self.sweep];
            if self.pages.contains_key(&page) {
                self.bring(page, page + 1);
            } else {
                self.order.swap_remove(self.sweep);
                if self.order.is_empty() {
                    break;
                }
            }
        }
        for _ in 0..self.packed_order.len().div_ceil(SWEEP) {
            self.packed_sweep = (self.packed_sweep + 1) % self.packed_order.len();
            let address = self.packed_order[self.packed_sweep];
            if !self.packed.contains_key(&address) {
                self.packed_order.swap_remove(self.packed_sweep);
                if self.packed_order.is_empty() {
                    break;
                }
            } else if !self.there(address) {
                self.gone(address);
            }
        }
        for _ in 0..self.refused_order.len().div_ceil(SWEEP) {
            if self.refused_order.is_empty() {
                break;
            }
            self.refused_sweep %= self.refused_order.len();
            let page = self.refused_order[self.refused_sweep];
            let remove = if self.copy_of(page).is_some() {
                true
            } else {
                let at = (page * PAGE) as usize;
                let ours = crate::texture::committed(at as *const u8, PAGE as usize)
                    && crate::watch::writes(at, at + PAGE as usize, true).is_some();
                if ours {
                    let entry = self.entry(page);
                    // SAFETY: an entry of the directory, under the mutex.
                    if unsafe { entry.read() } == MEMORY_REFUSED {
                        // SAFETY: as above.
                        unsafe { entry.write_volatile(0) };
                        crate::watch::wrote(entry as usize, 8);
                    }
                    true
                } else {
                    false
                }
            };
            if remove {
                self.refused_marked.remove(&page);
                self.refused_order.swap_remove(self.refused_sweep);
            } else {
                self.refused_sweep += 1;
            }
        }
    }

    /// A dispatch of the builder was given `address` to write: if it is in a
    /// title buffer's copy, stores by address reach that from here on.
    fn opens(&mut self, address: u64) {
        let Some(n) = self.map(address / PAGE).then(|| self.copy_of(address / PAGE)).flatten() else {
            return;
        };
        if self.pages.contains_key(&(address / PAGE)) || !self.open.insert(n) {
            return;
        }
        // (Its pages hold what the CPU writes beside the builder's scratch.)
        let Some(entry) = self.copies[n].as_ref() else {
            return;
        };
        entry.shadow.keep_stores();
        let (first, len) = entry.shadow.span();
        tracing::info!(
            start = format_args!("{first:#x}"),
            len,
            "title memory by address: the structure builder may store in a title buffer"
        );
        for page in first.div_ceil(PAGE)..(first + len) / PAGE {
            if self.copy_of(page) == Some(n) {
                fill(self.entry(page), n, page * PAGE - first);
            }
        }
    }

    /// [`Memory::map`] of the pages of `[address, address + len)`, up to the
    /// first that is not the title's, and what the title wrote there since
    /// they were taken goes into the arenas.
    fn ready(&mut self, address: u64, len: u64) {
        let first = address / PAGE;
        let mut end = first;
        while end * PAGE < address + len && self.map(end) {
            end += 1;
        }
        self.bring(first, end);
    }

    /// Takes the pages `[first, end)` that are in arenas from title memory
    /// where it wrote them.
    fn bring(&mut self, first: u64, end: u64) {
        // Once a frame: the builder names the same pages list after list.
        let frame = self.frame;
        if !(first..end).any(|page| self.pages.get(&page).is_some_and(|h| h.looked != frame)) {
            return;
        }
        let started = std::time::Instant::now();
        let answer = crate::watch::writes((first * PAGE) as usize, (end * PAGE) as usize, true);
        for page in first..end {
            let Some(held) = self.pages.get_mut(&page) else {
                continue;
            };
            if held.looked == frame {
                continue;
            }
            held.looked = frame;
            self.stats.looked += 1;
            let wrote = answer
                .as_ref()
                .map(|(_, w)| w.binary_search_by_key(&(page as usize), |w| w.0).map_or(0, |i| w[i].1));
            let now = answer.as_ref().map_or(1, |a| a.0);
            let stale = held.taken == 0 || wrote.is_none_or(|w| w > held.taken);
            if !stale {
                continue;
            }
            let never = std::mem::replace(&mut held.taken, now.max(1)) == 0;
            let Some(entry) = self.copies[held.copy].as_ref() else {
                continue;
            };
            let shadow = &entry.shadow;
            let base = held.at - shadow.span().0 as usize;
            let mut title = [0u8; PIECE];
            for piece in (0..PAGE as usize).step_by(PIECE) {
                let from = (page * PAGE) as usize + piece;
                // (Pages that are not there read as zeros.)
                crate::host::copy_mapped(title.as_mut_ptr(), from as *const u8, PIECE, false);
                // SAFETY: a page of an arena of ours, under the mutex.
                let ours = unsafe { std::slice::from_raw_parts_mut((held.at + piece) as *mut u8, PIECE) };
                self.stats.changed += merge(&title, ours, never) as u64 * 4;
            }
            if never {
                shadow.resend(base, base + PAGE as usize);
            }
        }
        self.stats.micros += started.elapsed().as_micros() as u64;
    }

    /// The bytes of a packed structure title memory has at `address` by now,
    /// and its first two dwords.
    fn packed_at(&self, address: u64) -> Option<(u64, u64)> {
        if address & 0xFF != 0 {
            return None;
        }
        let mut header = [0u8; 8];
        crate::host::copy_mapped(header.as_mut_ptr(), address as *const u8, 8, false);
        let header = u64::from_le_bytes(header);
        Some((packed_len(header)?, header))
    }

    /// At the submission of a list whose builder dispatch was given `address`
    /// outside buffers, in the order of its copies: what title memory has
    /// there now goes up. When the dispatch is recorded it may not be there
    /// yet: the title's queue waits for its streaming. (Nothing is asked of
    /// the write watch here: the submission's asking stands.)
    fn land(&mut self, address: u64) {
        let page = address / PAGE;
        if !crate::texture::committed((page * PAGE) as *const u8, PAGE as usize) {
            return;
        }
        let Some((len, header)) = self.packed_at(address) else {
            // Anything else: what came since its page was first taken.
            for page in page..=(address + VIEW - 1) / PAGE {
                if self.pages.get(&page).is_some_and(|h| h.born + YOUNG >= self.frame) {
                    self.take(page, 0, PAGE as usize, false);
                }
            }
            return;
        };
        if let Some(known) = self.packed.get_mut(&address) {
            let soon = known.frame + AGAIN >= self.frame;
            known.frame = self.frame;
            if known.header == header && soon {
                return;
            }
            if known.header != header {
                self.gone(address);
            }
        }
        let last = (address + len - 1) / PAGE;
        if !self.packed.contains_key(&address) {
            self.packed.insert(address, Packed { frame: self.frame, len, header });
            self.packed_order.push(address);
            for page in page..=last {
                let new = self.copy_of(page).is_none();
                if new && !self.place(page) {
                    continue;
                }
                if let Some(held) = self.pages.get_mut(&page) {
                    held.owners += 1;
                    held.theirs |= new;
                }
            }
            self.stats.packed_bytes += len;
        }
        for page in page..=last {
            let from = address.max(page * PAGE) - page * PAGE;
            let to = (address + len).min((page + 1) * PAGE) - page * PAGE;
            self.take(page, from as usize, to as usize, true);
        }
        self.stats.packed += 1;
    }

    /// A place in an arena for a page of committed title memory, at a
    /// submission: only one there is already (the list brings up the arenas
    /// it knew when it was recorded).
    fn place(&mut self, page: u64) -> bool {
        if page < 0x1_0000
            || page >= u64::from(MEMORY_PAGES) - 1
            || !crate::texture::committed((page * PAGE) as *const u8, PAGE as usize)
            || crate::shadow::in_buffer(page * PAGE, PAGE).is_some()
        {
            return false;
        }
        let Some((copy, at)) = self.free.pop() else {
            return false;
        };
        self.hold(page, at, copy);
        crate::watch::wrote(self.entry(page) as usize, 8);
        self.take(page, 0, PAGE as usize, true);
        true
    }

    /// Bytes `from..to` of `page` from title memory into its arena's page, at
    /// a submission; `whole`: sent whether they differ from those last taken
    /// or not.
    fn take(&mut self, page: u64, from: usize, to: usize, whole: bool) {
        let Some(held) = self.pages.get(&page) else { return };
        let Some(entry) = self.copies[held.copy].as_ref() else { return };
        let shadow = &entry.shadow;
        let base = held.at - shadow.span().0 as usize;
        let mut title = [0u8; PIECE];
        let mut at = from;
        while at < to {
            let n = (PIECE - at % PIECE).min(to - at);
            crate::host::copy_mapped(title.as_mut_ptr(), (page as usize * PAGE as usize + at) as *const u8, n, false);
            // SAFETY: a page of an arena of ours, under the mutex.
            let ours = unsafe { std::slice::from_raw_parts_mut((held.at + at) as *mut u8, n) };
            if *ours != title[..n] {
                ours.copy_from_slice(&title[..n]);
                crate::watch::wrote(held.at + at, n);
            }
            at += n;
        }
        if whole {
            shadow.resend(base + from, base + to);
        }
    }

    /// The pages shaders found empty since the last frame.
    fn take_faults(&mut self) {
        let mut pages = Vec::new();
        self.faults.drain(&mut pages);
        if pages.is_empty() {
            return;
        }
        pages.sort_unstable();
        pages.dedup();
        let mut made = 0;
        let per_frame = faults_per_frame();
        let total = faults_total();
        for &page in &pages {
            if made < per_frame && self.faulted < total && self.copy_of(page).is_none() && self.map(page) {
                made += 1;
                self.faulted += 1;
                self.bring(page, page + 1);
            }
        }
        self.stats.faults += pages.len() as u64;
        // Each is an access that read 0 or was dropped.
        static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let said = SAID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if said < 40 || said.is_multiple_of(100) {
            let some: Vec<String> = pages
                .iter()
                .step_by(pages.len().div_ceil(12))
                .map(|&p| format!("{:#x}", p * PAGE))
                .collect();
            tracing::warn!(
                frame = self.frame,
                pages = pages.len(),
                made,
                held = self.pages.len(),
                ?some,
                "title memory by address: shaders touched pages that had no copy (those accesses read 0 or were dropped); those that are the title's are there now"
            );
        }
    }

    /// The structures named in a list's upload memory around `address`
    /// (instances of a top-level build: a structure's address is their last
    /// 8 bytes): the first page of each.
    fn named_in_upload(&mut self, address: u64) {
        let Some((from, len)) = crate::upload::block(address as usize) else {
            return;
        };
        // SAFETY: the block is handed out and stays mapped; the title wrote
        // it before it recorded the dispatch.
        let words = unsafe { std::slice::from_raw_parts(from as *const u64, len / 8) };
        let mut seen = std::collections::HashSet::new();
        for &word in words {
            if word & 0xFF == 0 && (1 << 32..1 << 37).contains(&word) && seen.insert(word / PAGE) && self.map(word / PAGE) {
                let page = word / PAGE;
                self.bring(page, page + 1);
            }
        }
    }

    /// A small title buffer whose results come back, if its pages are
    /// windows of title memory itself (or a copy of the buffer's own).
    fn small(&mut self, list: &HostList, start: u64, len: u64) {
        let mut at = start;
        while at < start + len {
            let page = at / PAGE;
            let n = ((page + 1) * PAGE).min(start + len) - at;
            self.map(page);
            if let Some(k) = self.copy_of(page)
                && !self.pages.contains_key(&page)
                && let Some(entry) = self.copies[k].as_ref()
            {
                entry.shadow.refresh(list, at, n);
                entry.shadow.gpu_writes(list, at, n);
                self.stats.back += 1;
            }
            at += n;
        }
    }

    /// Every copy is brought up to date when `list` is submitted, after what
    /// it deferred so far (once until a copy of the title's intervenes).
    fn bring_up(&self, list: &HostList) {
        let (start, len) = self.directory.1.span();
        self.directory.1.refresh(list, start, len);
        for entry in self.copies.iter().flatten() {
            let (start, len) = entry.shadow.span();
            entry.shadow.refresh(list, start, len);
        }
    }

    /// Every ten seconds or so, what was used.
    fn report(&mut self) {
        let now = std::time::Instant::now();
        let (since, frame) = *self.stats.from.get_or_insert((now, self.frame));
        if now.duration_since(since).as_secs_f64() < 10.0 {
            return;
        }
        let frames = self.frame.wrapping_sub(frame).max(1) as f64;
        let s = std::mem::take(&mut self.stats);
        let live_copies = self.copies.iter().flatten().count();
        tracing::info!(
            "title memory by address: {} pages ({} MB) in {} arenas, {} copies in all (orphans reclaimed {}); per frame {:.0} dispatches that read, {:.0} that build, \
             {:.1} pages that had no copy, {:.1} pages turned down, {:.1} results brought back; {:.0} pages looked at, {:.1} KB changed, \
             {:.1} packed structures ({} there), {:.2} ms; {} windows; since the last line {} KB of packed structures came and {} of them went, \
             and pages for constants {}, views written {}, others {}, upload memory {}, faults in all {}",
            self.pages.len(),
            (self.pages.len() as u64 * PAGE) >> 20,
            self.arenas.len(),
            live_copies,
            s.orphans_reclaimed,
            s.uses[0] as f64 / frames,
            s.uses[1] as f64 / frames,
            s.faults as f64 / frames,
            s.unknown as f64 / frames,
            s.back as f64 / frames,
            s.looked as f64 / frames,
            s.changed as f64 / 1024.0 / frames,
            s.packed as f64 / frames,
            self.packed.len(),
            s.micros as f64 / 1000.0 / frames,
            self.windows,
            s.packed_bytes >> 10,
            s.gone,
            s.came[0],
            s.came[1],
            s.came[2],
            s.came[3],
            self.faulted
        );
        self.stats.from = Some((now, self.frame));
    }
}

/// A list with this key ([`HostList::used`]) asks the builder for sizes.
const SIZES: usize = usize::MAX - (9 << 33);

/// Whether a submission that asks for the sizes of structures is waited for,
/// and landed, before the title goes on (`VICTORY_BVH_SIZES_WAIT=1`; off).
///
/// Off: it does not help. In run light-15, with it, 33 of 154 copies had the
/// slot's old size still (all of them recorded one frame after the size was
/// asked for) against 53 of 230 in light-11, 48 of 275 dynamic structures
/// were good, and the title asks in every frame, so every frame waits (109 ms
/// against 90). The title reads the slot before our submission of the asking
/// list is through, or reads it for another purpose; not known.
///
/// The title asks for a new structure's compacted size (a program of one
/// thread stores it into a small buffer), reads it a frame or two later
/// without looking whether it is there, takes memory of that size and copies
/// the structure into it. With submissions that land up to two frames late it
/// read what the slot held before, some other structure's size, and the copy
/// wrote over its neighbours: of 230 such copies of run light-11, 99 were
/// asked for two frames earlier and landed in that frame, none of those with
/// the right size.
fn sizes_wait() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_BVH_SIZES_WAIT").is_some_and(|v| v == "1"))
}

/// Whether a dispatch of the builder is its program of a structure's size:
/// one thread, the structure's address and what to store (1: the compacted
/// size) as constants, a small title buffer to store into.
fn asks_size(written: &[u64], constants: &[u32], threads: Option<[u32; 3]>) -> bool {
    threads == Some([1, 1, 1])
        && matches!(*constants, [_, hi, 1..=3, ..] if (1..0x20).contains(&hi))
        && written.first().is_some_and(|&at| crate::shadow::in_buffer(at, 1).is_some_and(|b| b.1 <= BACK))
}

/// Whether one of `lists` asks for sizes.
pub(crate) fn asked_sizes<'a>(lists: impl Iterator<Item = &'a HostList>) -> bool {
    let mut lists = lists;
    let asked = sizes_wait() && lists.any(|l| l.used(SIZES));
    if asked {
        static TIMES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = TIMES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        if n.is_power_of_two() || n.is_multiple_of(100) {
            tracing::info!(n, frame = crate::frame::current(), "submissions that ask for structures' sizes, waited for");
        }
    }
    asked
}

/// [`fill`] of a page stores by address do not reach.
fn close(entry: *mut u32, n: usize, offset: u64) {
    fill(entry, n | MEMORY_READ_ONLY as usize, offset);
}

/// The offset first: a shader that sees the number sees it too.
fn fill(entry: *mut u32, n: usize, offset: u64) {
    // SAFETY: an entry of the directory, under the mutex.
    unsafe {
        entry.add(1).write_volatile(offset as u32);
        entry.write_volatile(n as u32 + 1);
    }
}

/// The bytes of a packed structure whose first two dwords these are: the
/// version (6) with the marks of a bottom level and of one that is packed,
/// and its size unpacked in 64-byte nodes.
fn packed_len(header: u64) -> Option<u64> {
    let (version, nodes) = (header as u32, header >> 32);
    let marks = version >> 16;
    // The header counts its nodes of 64 bytes without the last one: the
    // builder's own program of a structure's size stores one more.
    let len = (nodes + 1) * 64;
    (version & 0xFFFF == 6 && marks & 0x8100 == 0x8100 && nodes > 0 && len <= PACKED).then_some(len)
}

/// Puts what `title` holds into `ours` (what was last taken): the dwords that
/// differ. How many.
fn merge(title: &[u8; PIECE], ours: &mut [u8], never: bool) -> usize {
    if never {
        ours.copy_from_slice(title);
        return PIECE / 4;
    }
    if ours == title {
        return 0;
    }
    let mut changed = 0;
    for (t, o) in title.chunks_exact(4).zip(ours.chunks_exact_mut(4)) {
        if t != o {
            o.copy_from_slice(t);
            changed += 1;
        }
    }
    changed
}

/// Before a draw whose shader reads title memory by address: what its
/// root arguments name is made ready (`addresses`: its root views, of them
/// `written` those it writes; `constants`: its root constants, see the
/// module), every numbered copy
/// has its view in `heap`'s run and is brought up to date when `list` is
/// submitted. None if the host cannot hold it; the draw is then dropped.
pub(crate) fn ready(
    list: &HostList,
    heap: &HostHeap,
    addresses: &[u64],
    written: &[u64],
    constants: &[u32],
    use_: Use,
    threads: Option<[u32; 3]>,
) -> Option<Ready> {
    let mut dropped_orphans = Vec::new();
    let result = (|| {
        let mut guard = MEMORY.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            *guard = Memory::new();
        }
        let m = guard.as_mut()?;
        let frame = crate::frame::current();
        if m.frame != frame {
            m.frame = frame;
            m.refused.clear();
            dropped_orphans = m.reclaim_orphans(frame);
            m.take_faults();
            m.look_again();
            m.report();
            #[cfg(feature = "diagnostics")]
            m.trace.look(frame);
        }
    #[cfg(feature = "diagnostics")]
    if use_ != Use::Reads {
        m.trace.dispatch(frame, list, addresses, written, constants, threads);
    }
    let builds = use_ != Use::Reads;
    if builds && sizes_wait() && asks_size(written, constants, threads) {
        list.first_use(SIZES);
    }
    while builds && m.free.len() < SPARE && m.pages.len() + m.free.len() < MOST && m.another() {}
    m.stats.uses[usize::from(builds)] += 1;
    // Once per list and page named: the builder dispatches hundreds of times
    // a frame with the same arguments.
    const READ: usize = usize::MAX - 0x6d;
    let named = |kind: usize, at: u64| list.first_use(usize::MAX - (kind << 26) - (at / PAGE) as usize);
    // A title address in two constants (low dword, then bits 32 to 39), or
    // in one in 256-byte units (the builder's alone). A constant that only
    // looks like one names memory nothing reads; one that is not the title's
    // memory is refused.
    let held = |m: &Memory| m.pages.len() as u64;
    let before = held(m);
    for (i, &c) in constants.iter().enumerate() {
        if let Some(&high) = constants.get(i + 1)
            && (1..=0x1F).contains(&high)
            && c >= 0x1_0000
        {
            let at = u64::from(c) | u64::from(high) << 32;
            if named(1, at) {
                m.ready(at, 1);
            }
        }
        if builds && (0x0100_0000..0x2000_0000).contains(&c) {
            let at = u64::from(c) << 8;
            if named(1, at) {
                m.ready(at, 1);
            }
        }
    }
    let mut came = [held(m) - before, 0, 0, 0];
    for &at in addresses.iter().filter(|&&a| a >= 1 << 32) {
        // (Several structures to a page.)
        let mut packed = false;
        if builds
            && list.first_use(usize::MAX - (3 << 33) - (at >> 8) as usize)
            && crate::shadow::in_buffer(at, 1).is_none()
            && m.possible(at / PAGE)
        {
            // What it needs, as far as it is known now; the rest when the
            // list is submitted ([`Memory::land`]).
            if let Some((len, _)) = m.packed_at(at) {
                packed = true;
                for page in at / PAGE..=(at + len - 1) / PAGE {
                    let new = m.copy_of(page).is_none();
                    if m.map(page)
                        && new
                        && let Some(held) = m.pages.get_mut(&page)
                    {
                        held.theirs = true;
                    }
                }
                m.bring(at / PAGE, (at + len - 1) / PAGE + 1);
            }
            list.defer_host(move || {
                if let Some(m) = MEMORY.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                    m.land(at);
                }
            });
            m.bring_up(list);
        }
        if builds && written.contains(&at) && list.first_use(usize::MAX - (4 << 33) - (at >> 2 & 0x7FFF_FFFF) as usize) {
            if let Some((start, len)) = crate::shadow::in_buffer(at, 1)
                && len <= BACK
                && use_ == (Use::Builds { back: true })
                && list.first_use(usize::MAX - (5 << 33) - (start >> 2 & 0x7FFF_FFFF) as usize)
            {
                m.small(list, start, len);
            }
            m.opens(at);
            if !packed && crate::shadow::in_buffer(at, 1).is_none() {
                #[cfg(feature = "diagnostics")]
                {
                    let built = m.dump.built.entry(at).or_insert((frame, frame, 0));
                    (built.1, built.2) = (frame, built.2 + 1);
                }
                let before = held(m);
                m.ready(at, BUILT);
                came[1] += held(m).saturating_sub(before);
            }
        }
        if packed || !named(2, at) {
            continue;
        }
        let before = held(m);
        match crate::shadow::in_buffer(at, 1) {
            Some(_) => {
                m.ready(at, 1);
                m.named_in_upload(at);
                came[3] += held(m).saturating_sub(before);
            }
            None => {
                m.ready(at, if builds { VIEW } else { PAGE });
                came[2] += held(m).saturating_sub(before);
            }
        }
    }
    for (sum, n) in m.stats.came.iter_mut().zip(came) {
        *sum += n;
    }
    let key = std::ptr::from_ref(heap) as usize;
    if let std::collections::hash_map::Entry::Vacant(e) = m.heaps.entry(key) {
        // Held for the heap's life: not given back with a list's slots.
        let base = heap.dynamic(COPIES + 1)?;
        // Every slot of the run: a number shows no view of another kind.
        for n in 0..=COPIES {
            heap.null_raw_uav_at(base + n);
        }
        e.insert(HeapRun { base, shown: Vec::new(), handed: 0 });
    }
    let handed = m.handed;
    let copies = &m.copies;
    let run = m.heaps.get_mut(&key)?;
    if run.handed != handed {
        run.shown.resize(copies.len(), 0);
        for (n, entry) in copies.iter().enumerate() {
            let id = entry.as_ref().map_or(0, |e| e.id);
            if run.shown[n] == id {
                continue;
            }
            match entry {
                Some(e) => {
                    let (_, len) = e.shadow.span();
                    heap.raw_uav_at(run.base + 1 + n as u32, &e.shadow.buffer, 0, len);
                }
                None => heap.null_raw_uav_at(run.base + 1 + n as u32),
            }
            run.shown[n] = id;
        }
        run.handed = handed;
    }
    let base = run.base;
    // Every copy by every list that has come to by-address memory, whoever
    // numbered it: an arena another list made while this one was being
    // recorded was brought up to date by that list's submission alone, which
    // may run after this one's (structures unpacked from zeros, and then
    // written over by the arena's first upload: in frames that stream much in
    // half of them, run light-8).
    let first_read = list.first_use(READ);
    if list.first_use(usize::MAX - (6 << 33) - (m.handed as usize & 0x0FFF_FFFF)) {
        m.bring_up(list);
    }
    if first_read {
        m.faults.schedule_copy(list, frame);
        list.keep(m.faults.buffer());
        #[cfg(feature = "diagnostics")]
        m.dump(list, addresses);
    }
    #[cfg(feature = "diagnostics")]
    if use_ == Use::Reads {
        m.dump.walked(addresses);
    }
    let directory = &m.directory.1;
    Some(Ready {
        directory: directory.gpu(directory.span().0),
        faults: m.faults.gpu(),
        base,
    })
    })();
    // Drop reclaimed orphan `Arc<Shadow>` COM resources outside `MEMORY` mutex (#468).
    drop(dropped_orphans);
    result
}

/// `VICTORY_BVH_TRACE=1`: the sizes the builder is asked for (its program of
/// one thread that stores a structure's compacted size) and when title memory
/// has them, and the copies to a place of that size.
#[cfg(feature = "diagnostics")]
mod trace {
    use super::*;

    #[derive(Default)]
    pub(super) struct Trace {
        /// Frame, where the size goes, the structure, what title memory had.
        asked: Vec<(u64, u64, u64, u64)>,
        /// By structure, what its size was when last seen to change.
        sizes: HashMap<u64, (u64, u64)>,
        said: u32,
    }

    fn on() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("VICTORY_BVH_TRACE").is_some_and(|v| v == "1"))
    }

    fn value(at: u64) -> u64 {
        let mut b = [0u8; 8];
        crate::host::copy_mapped(b.as_mut_ptr(), at as *const u8, 8, false);
        u64::from_le_bytes(b)
    }

    impl Trace {
        fn say(&mut self, text: String) {
            self.said += 1;
            if self.said < 6000 {
                tracing::info!("bvh trace: {text}");
            }
        }

        pub(super) fn look(&mut self, frame: u64) {
            if !on() {
                return;
            }
            let mut gone = Vec::new();
            for i in 0..self.asked.len() {
                let (then, at, structure, was) = self.asked[i];
                let now = value(at);
                if now != was {
                    self.sizes.insert(structure, (now, frame));
                    gone.push(i);
                    self.say(format!("frame {frame}: size of {structure:#x} at {at:#x} asked in {then}: {was:#x} -> {now:#x}"));
                } else if frame > then + 60 {
                    gone.push(i);
                    self.say(format!("frame {frame}: size of {structure:#x} at {at:#x} asked in {then}: still {was:#x}"));
                }
            }
            for i in gone.into_iter().rev() {
                self.asked.swap_remove(i);
            }
        }

        pub(super) fn dispatch(
            &mut self,
            frame: u64,
            list: &HostList,
            addresses: &[u64],
            written: &[u64],
            constants: &[u32],
            threads: Option<[u32; 3]>,
        ) {
            if !on() {
                return;
            }
            let _ = addresses;
            let list = std::ptr::from_ref(list) as usize & 0xFFFF_FFFF;
            if threads == Some([1, 1, 1])
                && let [lo, hi, mode, ..] = *constants
                && (1..=3).contains(&mode)
                && hi < 0x20
                && let Some(&at) = written.first()
                && crate::shadow::in_buffer(at, 1).is_some_and(|b| b.1 <= BACK)
            {
                let structure = u64::from(lo) | u64::from(hi) << 32;
                let was = value(at);
                self.say(format!("frame {frame} list {list:x}: asks mode {mode} of {structure:#x} to {at:#x}, there {was:#x}"));
                if mode == 1 {
                    self.asked.push((frame, at, structure, was));
                }
            } else if threads == Some([32, 1, 1])
                && let [from, to] = *written
                && [from, to].iter().all(|&a| a >= 1 << 32 && crate::shadow::in_buffer(a, 1).is_none())
            {
                let known = self.sizes.get(&from).copied();
                self.say(format!("frame {frame} list {list:x}: copies {from:#x} to {to:#x} constants {:x?}, its size was {known:x?}", &constants[..constants.len().min(4)]));
            }
        }
    }
}

/// `VICTORY_MEMORY_DUMP=<folder>`: when a file `go` appears there, the arenas
/// as the card holds them are copied out and written (`arena-<n>.bin`), with
/// `pages.txt` (title page, arena, offset) and the structures the walking
/// programs were given: to look at the structures offline.
#[cfg(feature = "diagnostics")]
mod dump {
    use super::*;

    #[derive(Default)]
    pub(super) struct Dump {
        walked: std::collections::BTreeSet<u64>,
        /// Views the builder was given to write outside buffers: the first
        /// and the last frame, how often.
        pub(super) built: std::collections::BTreeMap<u64, (u64, u64, u64)>,
        /// The frame it is written at, and the copies.
        due: Option<(u64, Vec<(ID3D12Resource, usize)>)>,
        done: bool,
    }

    impl Dump {
        pub(super) fn walked(&mut self, addresses: &[u64]) {
            if !self.done && self.walked.len() < 64 {
                self.walked.extend(addresses);
            }
        }
    }

    fn folder() -> Option<&'static std::path::PathBuf> {
        static FOLDER: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
        FOLDER.get_or_init(|| std::env::var_os("VICTORY_MEMORY_DUMP").map(Into::into)).as_ref()
    }

    fn turn(buffer: &ID3D12Resource, before: D3D12_RESOURCE_STATES, after: D3D12_RESOURCE_STATES) -> D3D12_RESOURCE_BARRIER {
        D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                    // SAFETY: the same pointer, not counted; the barrier is
                    // used while the buffer lives.
                    pResource: unsafe { std::mem::transmute_copy(buffer) },
                    Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                    StateBefore: before,
                    StateAfter: after,
                }),
            },
        }
    }

    impl Memory {
        /// At a list's first use: the copies are recorded into it.
        pub(super) fn dump(&mut self, list: &HostList, _: &[u64]) {
            let Some(folder) = folder() else { return };
            if let Some((due, _)) = &self.dump.due {
                if self.frame < *due {
                    return;
                }
                let copies = self.dump.due.take().map(|d| d.1).unwrap_or_default();
                let mut text = String::new();
                for a in &self.dump.walked {
                    text += &format!("walked {a:#x}\n");
                }
                for (a, (first, last, n)) in &self.dump.built {
                    text += &format!("built {a:#x} {first} {last} {n}\n");
                }
                for (a, p) in &self.packed {
                    text += &format!("packed {a:#x} {} {}\n", p.len, p.frame);
                }
                text += &format!("frame {}\n", self.frame);
                for (page, held) in &self.pages {
                    let arena = self.arenas.iter().position(|a| a.0 == held.copy).unwrap_or(usize::MAX);
                    let at = held.at - self.arenas[arena].1;
                    text += &format!("{:#x} {arena} {at:#x}\n", page * PAGE);
                }
                let _ = std::fs::write(folder.join("pages.txt"), text);
                for (n, (_, data)) in copies.iter().enumerate() {
                    // SAFETY: a mapping of an arena's bytes; the copies ran
                    // frames ago.
                    let bytes = unsafe { std::slice::from_raw_parts(*data as *const u8, ARENA as usize) };
                    let _ = std::fs::write(folder.join(format!("arena-{n}.bin")), bytes);
                }
                tracing::info!(arenas = copies.len(), "title memory by address: the arenas are written out");
                return;
            }
            if self.dump.done || !folder.join("go").exists() {
                return;
            }
            self.dump.done = true;
            let Some(host) = host() else { return };
            let mut copies = Vec::new();
            for &(n, _) in &self.arenas {
                let Some(entry) = self.copies[n].as_ref() else { continue };
                let buffer = &entry.shadow.buffer;
                let Some((to, data)) = host.shared_buffer(ARENA) else { break };
                // SAFETY: an open list; live buffers of those sizes. The list
                // has not used the arena yet.
                unsafe {
                    list.list.ResourceBarrier(&[turn(buffer, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                    list.list.CopyBufferRegion(&to, 0, buffer, 0, ARENA);
                    list.list.ResourceBarrier(&[turn(buffer, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COMMON)]);
                }
                list.keep(&to);
                copies.push((to, data as usize));
            }
            self.dump.due = Some((self.frame + 12, copies));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_piece_takes_what_changed() {
        let mut title = [7u8; PIECE];
        let mut ours = vec![0u8; PIECE];
        assert_eq!(merge(&title, &mut ours, true), PIECE / 4);
        assert_eq!(ours, title);
        assert_eq!(merge(&title, &mut ours, false), 0);
        // A dword of it.
        title[41] = 8;
        assert_eq!(merge(&title, &mut ours, false), 1);
        assert_eq!(ours, title);
    }

    #[test]
    fn a_packed_structure_is_known_by_its_header() {
        let header = |version: u32, nodes: u32| u64::from(version) | u64::from(nodes) << 32;
        assert_eq!(packed_len(header(0x8102_0006, 0x9a1a)), Some(0x9a1b * 64));
        // Unpacked, a top level, another version, no size, too big.
        assert_eq!(packed_len(header(0x8002_0006, 0x9a1a)), None);
        assert_eq!(packed_len(header(0x0000_0006, 5)), None);
        assert_eq!(packed_len(header(0x8102_0007, 5)), None);
        assert_eq!(packed_len(header(0x8102_0006, 0)), None);
        assert_eq!(packed_len(header(0x8102_0006, 1 << 21)), None);
    }

    #[test]
    fn fault_limits_parse_and_clamp() {
        assert_eq!(parse_limit(None, DEFAULT_FAULTS), DEFAULT_FAULTS);
        assert_eq!(parse_limit(Some(" 512 "), DEFAULT_FAULTS), 512);
        assert_eq!(parse_limit(Some("bogus"), DEFAULT_FAULTS_ALL), DEFAULT_FAULTS_ALL);
        assert_eq!(parse_limit(Some("9999999"), DEFAULT_FAULTS_ALL), MOST);
        assert_eq!(parse_limit(Some("0"), DEFAULT_FAULTS), 0);
    }

    #[test]
    fn orphan_reclaim_waits_eight_idle_frames_and_resets_if_reacquired() {
        assert!(!parse_orphans_on(None));
        assert!(!parse_orphans_on(Some("0")));
        assert!(parse_orphans_on(Some("1")));
        assert!(parse_orphans_on(Some("true")));

        let mut idle = None;
        // Not sole owner -> stays None.
        assert!(!orphan_ready(&mut idle, false, 10));
        assert_eq!(idle, None);
        // First seen as sole owner at frame 10 -> not ready until frame 18.
        assert!(!orphan_ready(&mut idle, true, 10));
        assert_eq!(idle, Some(10));
        assert!(!orphan_ready(&mut idle, true, 17));
        // If re-acquired before frame 18, timer resets.
        assert!(!orphan_ready(&mut idle, false, 17));
        assert_eq!(idle, None);
        // Re-orphaned at frame 20 -> ready at frame 28.
        assert!(!orphan_ready(&mut idle, true, 20));
        assert!(!orphan_ready(&mut idle, true, 27));
        assert!(orphan_ready(&mut idle, true, 28));
    }
}
