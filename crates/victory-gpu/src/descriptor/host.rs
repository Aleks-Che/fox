//! Host descriptor heaps behind the title's shader-visible heaps (decision
//! 0007, step 3). Translated shaders index the heaps directly at the
//! title's descriptor positions, so each host heap keeps the title heap's
//! order: slot `i` is made from what the title wrote at slot `i`, when it
//! writes it (view creation and descriptor copies) and again when a draw
//! reads it through a table and finds the slot changed.

use std::sync::Mutex;

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use super::{VIEW_TAG, View, view_at};
use crate::host::host;

/// A resource's interface pointer, as [`HostHeap::kept_raw`] holds it.
#[inline]
fn raw_of(resource: &ID3D12Resource) -> usize {
    windows::core::Interface::as_raw(resource) as usize
}

/// Bound dynamic raw views to their host buffer. Set `VICTORY_RAW_VIEW_CLAMP=0`
/// to use the requested range without querying the host width.
fn raw_view_clamp() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_RAW_VIEW_CLAMP").is_none_or(|v| v != "0"))
}

/// `VICTORY_RELEASE_STALE_SLOTS=1` (off): host view slots made from a record
/// whose view is gone (the title released its resource) are made null in a
/// slow sweep, a window of slots a second, and the host resource each kept is
/// retired after the lists in flight.
pub(crate) fn release_stale_slots_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_RELEASE_STALE_SLOTS").is_some_and(|v| v == "1"))
}

/// Since the start: slots made null by [`release_stale_slots_on`]'s sweep,
/// and the bytes their kept resources had.
pub(crate) static STALE_RELEASED: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Whether a slot seen made from record key `seen` (a view record: its
/// generation part not 0) is to be made null, now that, under its lock, it
/// holds key `now`, whose view is `now_alive`: only if the slot was not
/// written again in between (the title's new write wins) and the view is gone.
fn stale_release(seen: u64, now: u64, now_alive: bool) -> bool {
    seen != 0 && (seen >> 32) != 0 && now == seen && !now_alive
}

/// Approximate byte footprint of a kept D3D12 resource for diagnostic logging
/// in [`HostHeap::release_stale`].
fn resource_bytes_approx(res: &ID3D12Resource) -> u64 {
    // SAFETY: live D3D12 resource.
    let d = unsafe { res.GetDesc() };
    if d.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER {
        return d.Width;
    }
    let bpp = crate::resource::element(d.Format.0 as u32).map_or(4, |(bytes, block)| {
        let pixels = block.saturating_mul(block).max(1);
        bytes.div_ceil(pixels).max(1)
    });
    let mut total = d
        .Width
        .saturating_mul(u64::from(d.Height.max(1)))
        .saturating_mul(u64::from(d.DepthOrArraySize.max(1)))
        .saturating_mul(bpp);
    if d.MipLevels > 1 {
        total = total.saturating_add(total / 3);
    }
    total
}

/// A set of a heap's slots, a bit for each: no lock (a pass that went through
/// a set of 70,000 under its lock kept everyone who writes slots waiting for
/// 5 ms of a frame, timeline thin-6).
struct Slots(Vec<std::sync::atomic::AtomicU64>);

impl Slots {
    fn new(count: usize) -> Self {
        let mut bits = Vec::new();
        bits.resize_with(count.div_ceil(64), Default::default);
        Slots(bits)
    }

    fn put(&self, slot: u32) {
        if let Some(bits) = self.0.get(slot as usize / 64) {
            bits.fetch_or(1 << (slot % 64), std::sync::atomic::Ordering::AcqRel);
        }
    }

    /// Whether it was there.
    fn remove(&self, slot: u32) -> bool {
        use std::sync::atomic::Ordering::{AcqRel, Acquire};
        let bit = 1 << (slot % 64);
        self.0.get(slot as usize / 64).is_some_and(|bits| {
            bits.load(Acquire) & bit != 0 && bits.fetch_and(!bit, AcqRel) & bit != 0
        })
    }

    fn of(n: usize, mut bits: u64, out: &mut Vec<u32>, which: &impl Fn(u32) -> bool) {
        while bits != 0 {
            let slot = n as u32 * 64 + bits.trailing_zeros();
            bits &= bits - 1;
            if which(slot) {
                out.push(slot);
            }
        }
    }

    fn selected(&self, mask: u64, which: impl Fn(u32) -> bool) -> Vec<u32> {
        let mut out = Vec::new();
        for (n, bits) in self.0.iter().enumerate() {
            let masked = bits.load(std::sync::atomic::Ordering::Acquire) & mask;
            if masked != 0 {
                Self::of(n, masked, &mut out, &which);
            }
        }
        out
    }

    fn partition(&self, part: u32, parts: u32) -> Vec<u32> {
        if parts.is_power_of_two() && parts <= 64 && part < parts {
            // The same bit positions belong to this partition in every 64-slot word.
            let mask = (part..64)
                .step_by(parts as usize)
                .fold(0u64, |bits, i| bits | (1u64 << i));
            return self.selected(mask, |_| true);
        }
        self.selected(u64::MAX, |slot| slot % parts == part)
    }

    /// Those that `which` says, in order.
    fn all(&self, which: impl Fn(u32) -> bool) -> Vec<u32> {
        self.selected(u64::MAX, which)
    }

    /// All of them, and none is left.
    fn take(&self) -> Vec<u32> {
        use std::sync::atomic::Ordering::{AcqRel, Acquire};
        let mut out = Vec::new();
        for (n, bits) in self.0.iter().enumerate() {
            if bits.load(Acquire) != 0 {
                Self::of(n, bits.swap(0, AcqRel), &mut out, &|_| true);
            }
        }
        out
    }
}

/// A made-lock on its own cache line (stripes modes 1/2): neighbouring locks
/// of the array do not share one, so slots hashed apart do not bounce the
/// line between cores (larp `MadeStripe`, Darner 710852a).
#[repr(align(64))]
struct MadeStripe(Mutex<()>);

/// The locks a [`Made`] chooses from, by `VICTORY_DESCRIPTOR_STRIPES`
/// ([`stripes_mode`]). Fixed for the heap's life; [`Made::lock`] is the only
/// place the mapping is applied, so every call site uses the same one.
enum MadeLocks {
    /// Mode 0 (default): the original 512 unpadded locks, `index % 512` —
    /// byte-for-byte the behaviour before stripes.
    Fixed([Mutex<()>; Made::LOCKS]),
    /// Modes 1/2: the slot hashed ([`Stripes`]) into at most 1024/16384
    /// cache-line-padded locks (64 KiB/1 MiB per large heap).
    Striped { map: Stripes, locks: Box<[MadeStripe]> },
}

/// The record each slot of a heap was last made from, and a lock for every
/// few hundredth of the slots: whoever makes a slot holds its lock, and no
/// other.
///
/// One lock for the heap was what everything of a frame waited for once the
/// lists were translated by threads of ours: half of what those did, two
/// thirds of the heaps' records and half of the pass over the buffer views
/// (profile thin-2).
struct Made {
    keys: Vec<std::sync::atomic::AtomicU64>,
    locks: MadeLocks,
}

impl Made {
    const LOCKS: usize = 512;

    fn new(count: usize) -> Self {
        Self::with_mode(count, stripes_mode())
    }

    fn with_mode(count: usize, mode: u8) -> Self {
        let mut keys = Vec::new();
        keys.resize_with(count, Default::default);
        let locks = match mode {
            1 | 2 => {
                let map = Stripes::new(count, mode);
                MadeLocks::Striped {
                    locks: (0..map.len()).map(|_| MadeStripe(Mutex::new(()))).collect(),
                    map,
                }
            }
            _ => MadeLocks::Fixed([const { Mutex::new(()) }; Self::LOCKS]),
        };
        let made = Made { keys, locks };
        tracing::debug!(mode, count, locks = made.lock_count(), "descriptor made locks");
        made
    }

    /// How many locks the mapping chooses from (diagnostics).
    fn lock_count(&self) -> usize {
        match &self.locks {
            MadeLocks::Fixed(locks) => locks.len(),
            MadeLocks::Striped { map, .. } => map.len(),
        }
    }

    /// The lock slot `index` is made under. Neighbours have different ones.
    fn lock(&self, index: u32) -> std::sync::MutexGuard<'_, ()> {
        match &self.locks {
            MadeLocks::Fixed(locks) => locks[index as usize % Self::LOCKS].lock(),
            MadeLocks::Striped { map, locks } => locks[map.at(index)].0.lock(),
        }
        .unwrap_or_else(|e| e.into_inner())
    }

    /// Which lock `index` maps to (tests: the mapping without a GPU).
    #[cfg(test)]
    fn lock_index(&self, index: u32) -> usize {
        match &self.locks {
            MadeLocks::Fixed(_) => index as usize % Self::LOCKS,
            MadeLocks::Striped { map, .. } => map.at(index),
        }
    }

    fn get(&self, index: u32) -> Option<u64> {
        Some(self.keys.get(index as usize)?.load(std::sync::atomic::Ordering::Acquire))
    }

    /// Under the slot's lock.
    fn set(&self, index: u32, key: u64) {
        if let Some(k) = self.keys.get(index as usize) {
            k.store(key, std::sync::atomic::Ordering::Release);
        }
    }
}

static NEXT_HEAP_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub(crate) struct HostHeap {
    /// Monotonic heap identifier distinguishing a recreated host heap at a
    /// reused title-heap address (used by shared dynamic tables).
    id: u64,
    pub(crate) buffer_sweep: Mutex<crate::draw::BufferSweep>,
    pub(crate) buffer_frame: std::sync::atomic::AtomicU64,
    pub(crate) heap: ID3D12DescriptorHeap,
    cpu: usize,
    gpu: u64,
    step: u32,
    /// Slots mirroring the title's; view heaps have `dynamic` more.
    count: u32,
    /// Dynamic slots past `count`: [`DYNAMIC`] in view heaps, none in
    /// sampler heaps. (Upstream falls back to 2^16 on a capped host heap;
    /// ours keeps 2^18 there: 2^16 and 2^17 both ran out in this title.)
    dynamic: u32,
    sampler: bool,
    /// Where the raw twins of the title's slots start
    /// (`victory_shader::emit::raw_views`; 0: there are none), and which of
    /// them are not null.
    raw: u32,
    twins: Vec<std::sync::atomic::AtomicBool>,
    /// When each slot was written last (with `crate::book`; else empty).
    #[cfg(feature = "diagnostics")]
    written: Vec<std::sync::atomic::AtomicU32>,
    /// The record (view index and generation) each slot was last made from.
    made: Made,
    /// The same for a slot whose descriptor is made and stays (else 0): what
    /// [`HostHeap::mirror`] asks first, without the lock. Changed under it.
    quick: Vec<std::sync::atomic::AtomicU64>,
    /// The records of the title's heap as the pass over records copied in
    /// as bytes last saw them ([`Copied::changes`]). Made on first
    /// use.
    copied: Mutex<Vec<u8>>,
    /// New ones of them that wait for a draw ([`HostHeap::copied_wait`]),
    /// by the frame they were found in.
    waiting: Mutex<std::collections::VecDeque<(u64, Vec<u32>)>>,
    /// The slots made from a texture whose memory was found away, with what
    /// they were made from and when that was
    /// ([`HostHeap::texture_slot_gone`]).
    away: Mutex<std::collections::HashMap<u32, (u64, u64)>>,
    /// Slots given up as streamed out while showing a gray stand-in
    /// ([`gone_neutral_on`]): prioritized in the queue when their memory returns.
    gone_slots: Mutex<std::collections::HashSet<u32>>,
    /// The host resource each slot views, held while the slot does: shaders
    /// index heaps directly, so a slot the title has not rewritten since it
    /// released the resource may still be read, and a freed host resource
    /// read there is a GPU page fault (the console reads stale memory).
    ///
    /// A lock for each slot: one for the heap was what the recording threads
    /// waited for most (5.6 % of their time, profile waits-1: each descriptor
    /// made for a draw takes it, and lets go of what the slot held under it).
    kept: Box<[Mutex<Option<ID3D12Resource>>]>,
    /// What each slot of `kept` holds (its raw COM pointer; 0: nothing),
    /// written under the slot's lock and read without it so repeated writes of
    /// the same resource skip locking the slot and COM refcount traffic.
    kept_raw: Box<[std::sync::atomic::AtomicUsize]>,
    /// Where the search for free dynamic slots starts, and a 1-bit-per-slot
    /// bitmap of taken slots (by lists not yet reset).
    next: Mutex<(u32, Vec<u64>)>,
    /// Adaptive title/dynamic boundary (`VICTORY_VIEW_SPLIT_ADAPTIVE=1`).
    split: Option<Split>,
    /// Current title-slot mirror ceiling (`self.count` unless `split` raised it).
    mirrored: std::sync::atomic::AtomicU32,
    /// How many dynamic slots are free (changed under `next`'s lock): with
    /// fewer than a table needs, the search is not made. Once the world
    /// had taken them all, every later table of the frame searched every
    /// slot before it was refused.
    free: std::sync::atomic::AtomicU32,
    /// The shortest table that found no run of free slots since slots were
    /// last given back (changed under `next`'s lock; `u32::MAX`: none).
    /// Until something is given back the free runs only shrink, so a table
    /// of that length or longer is refused without the search. Enough
    /// slots were free, but in pieces, and every such table walked the
    /// whole ring before it was refused: 0.33 ms each with 131,072 slots,
    /// 1.0 s of the recording threads in a frame that refused 3,143 (run
    /// 45), under the lock all of them need. (A free run that lies across
    /// the place the search starts from is seen by neither.)
    too_long: std::sync::atomic::AtomicU32,
    /// View heaps: the bytes per element of the buffer view at each title
    /// slot, for shaders that pick a buffer by an index they compute
    /// (`victory_shader::emit::SLOT_STRIDES`): mirrored in `DEFAULT` VRAM
    /// from an upload staging buffer via dirty 4 KiB pages before submit.
    strides: Option<std::sync::Arc<CardTable>>,
    /// The title address of each view heap slot, in two dwords (mirrored in
    /// `DEFAULT` VRAM like `strides`).
    addresses: Option<std::sync::Arc<CardTable>>,
    /// Per title slot, 2-bit tracking flags (`KIND_TEX`, `KIND_PLACED`) so
    /// buffer-only writes skip `self.textures` and `self.placed` locks.
    slot_kinds: Box<[std::sync::atomic::AtomicU8]>,
    /// Per title slot, the kind of null descriptor resident in it
    /// ([`NULL_KIND_OTHER`] and friends), noted under the slot's `made`
    /// lock on every descriptor write: repeated writes of the same kind of
    /// null view then skip making it again ([`view_mirror`]; larp's
    /// `null_kind`, adapted to our five kinds).
    null_kind: Box<[std::sync::atomic::AtomicU8]>,
    /// Title slots holding buffer views. Such a view gets its host slot
    /// (and its memory a host copy) only when something reads it: a draw
    /// through a table, or [`HostHeap::buffer_slots`] for shaders that pick
    /// buffers from the whole heap.
    buffers: Slots,
    /// Of those and of the slots that left the set: the ones written since
    /// [`HostHeap::buffer_changes`] last took them.
    changed: Slots,
    /// Title slots holding a view of a texture the title may fill itself (a
    /// placed texture, a texture object), with the frame from which they
    /// are due: such a texture is uploaded when a draw reads it through a
    /// table; one a shader picks by a computed index is brought up to date
    /// from here ([`HostHeap::texture_slots_due`]).
    textures: Mutex<TextureQueue>,
    /// Lock-free atomic marks mirroring [`HostHeap::textures`] membership,
    /// write counter, and held flag so recording/draw threads skip the mutex
    /// on no-op queue checks (`VICTORY_QUEUE_MARKS=0` disables).
    queue_marks: std::sync::Arc<QueueMarks>,
    /// Per title slot, the frame (plus one; 0: never) in which a draw last
    /// read it through a table, or made a table it lies in (with
    /// [`TABLED_READ`] set if the draw read it). The draw that
    /// reads such a slot brings its texture up to date itself and the slot
    /// then leaves `textures`; a write of a slot that was a table's within
    /// the last [`TABLED_FRAMES`] frames is due only [`TABLED_GRACE`]
    /// frames later, by when its draw has read it. A title that builds a
    /// table per draw writes thousands of texture views a frame into slots
    /// only tables read (the title: some 2,500 a frame in its
    /// opening cutscene, a few hundred textures over and over), and every
    /// one of them stood in the queue of textures picked by index, ahead
    /// of or behind the ones shaders do pick by index.
    tabled: Vec<std::sync::atomic::AtomicU32>,
    /// The title memory each placed texture view of this heap describes,
    /// by slot and by address ([`Spans`]): which slots a newer view of
    /// other memory there makes stale, and which to look at again when the
    /// runtime maps, unmaps or writes memory ([`remapped`]).
    placed: std::sync::Arc<Mutex<Spans>>,
}

impl Drop for HostHeap {
    fn drop(&mut self) {
        // Evict this heap's raw address from `memory::MEMORY`'s per-heap UAV cache
        // so slab reuse cannot alias stale `(base, made)` entries (#1836).
        crate::memory::forget_heap(self);
    }
}

/// The spans of every view heap made ([`HostHeap::placed`]), for the
/// texture code, which has no heap at hand ([`next_start`],
/// [`first_viewed`]).
static PLACED_SPANS: Mutex<Vec<std::sync::Weak<Mutex<Spans>>>> = Mutex::new(Vec::new());

const KIND_TEX: u8 = 1;
const KIND_PLACED: u8 = 2;

const CARD_TABLE_PAGE: usize = 4096;

fn card_tables_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CARD_TABLES").is_none_or(|v| v != "0"))
}

/// Host-managed shader metadata buffer (`SLOT_STRIDES`, `SLOT_VIEW_ADDRESSES`):
/// CPU writes into the persistently mapped `UPLOAD` staging buffer and marks
/// dirty 4 KiB pages; before submission, dirty page runs are copied into a
/// `DEFAULT` VRAM copy so shaders read from GDDR/L2 instead of PCIe RAM.
pub(crate) struct CardTable {
    staging: ID3D12Resource,
    data: usize,
    card: ID3D12Resource,
    gpu: u64,
    on_card: bool,
    bytes: u64,
    /// Normal-RAM shadow of the words in `staging`, avoiding redundant WC writes,
    /// atomic dirty-bitmap RMWs, and submission preludes when a slot already holds
    /// the same value (e.g. `0 -> 0` for CBVs, nulls, and texture descriptors).
    shadow: Box<[std::sync::atomic::AtomicU32]>,
    dirty: Box<[std::sync::atomic::AtomicU64]>,
}

// SAFETY: D3D12 resources are free-threaded; `data` is the persistent mapping
// of `staging` written via aligned atomic/volatile word stores.
unsafe impl Send for CardTable {}
// SAFETY: as above.
unsafe impl Sync for CardTable {}

static CARD_TABLES: Mutex<Vec<std::sync::Weak<CardTable>>> = Mutex::new(Vec::new());
static CARD_TABLES_DIRTY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

impl CardTable {
    fn new(host: &crate::host::Host, bytes: u64, label: &'static str) -> Option<std::sync::Arc<Self>> {
        Self::new_inner(host, bytes, label, true)
    }

    fn new_inner(
        host: &crate::host::Host,
        bytes: u64,
        label: &'static str,
        register: bool,
    ) -> Option<std::sync::Arc<Self>> {
        let (staging, data) = host.upload_buffer(bytes)?;
        // SAFETY: the buffer's whole mapping.
        unsafe { std::ptr::write_bytes(data, 0, bytes as usize) };
        crate::host::name(&staging, || format!("{label} (staging)"));
        let (card, on_card) = if card_tables_on()
            && let Some(card) = host.default_srv_buffer(bytes)
        {
            crate::host::name(&card, || label.to_owned());
            (card, true)
        } else {
            (staging.clone(), false)
        };
        // SAFETY: a live buffer.
        let gpu = unsafe { card.GetGPUVirtualAddress() };
        let pages = (bytes as usize).div_ceil(CARD_TABLE_PAGE);
        let words = pages.div_ceil(64);
        let shadow_words = (bytes as usize).div_ceil(4);
        let shadow = (0..shadow_words)
            .map(|_| std::sync::atomic::AtomicU32::new(0))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let dirty = (0..words)
            .map(|_| std::sync::atomic::AtomicU64::new(0))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let table = std::sync::Arc::new(Self {
            staging,
            data: data as usize,
            card,
            gpu,
            on_card,
            bytes,
            shadow,
            dirty,
        });
        if on_card && register {
            let mut tables = CARD_TABLES.lock().unwrap_or_else(|e| e.into_inner());
            tables.retain(|w| w.strong_count() != 0);
            tables.push(std::sync::Arc::downgrade(&table));
        }
        Some(table)
    }

    #[inline]
    fn mark_dirty(&self, byte_offset: usize) {
        if !self.on_card {
            return;
        }
        let page = byte_offset / CARD_TABLE_PAGE;
        let word = page >> 6;
        if let Some(slot) = self.dirty.get(word) {
            let bit = 1u64 << (page & 63);
            slot.fetch_or(bit, std::sync::atomic::Ordering::AcqRel);
            if !CARD_TABLES_DIRTY.load(std::sync::atomic::Ordering::Acquire) {
                CARD_TABLES_DIRTY.store(true, std::sync::atomic::Ordering::Release);
            }
        }
    }

    #[inline]
    fn write_u32(&self, index: u32, word: u32) {
        let i = index as usize;
        if let Some(s) = self.shadow.get(i) {
            if s.load(std::sync::atomic::Ordering::Relaxed) == word {
                return;
            }
            s.store(word, std::sync::atomic::Ordering::Relaxed);
        }
        // SAFETY: caller bounds-checks `index` within `bytes / 4`.
        unsafe { (self.data as *mut u32).add(i).write_volatile(word) };
        self.mark_dirty(i * 4);
    }

    #[inline]
    fn write_u64(&self, index: u32, value: u64) {
        let lo = value as u32;
        let hi = (value >> 32) as u32;
        let i = index as usize * 2;
        if let (Some(s0), Some(s1)) = (self.shadow.get(i), self.shadow.get(i + 1)) {
            if s0.load(std::sync::atomic::Ordering::Relaxed) == lo
                && s1.load(std::sync::atomic::Ordering::Relaxed) == hi
            {
                return;
            }
            s0.store(lo, std::sync::atomic::Ordering::Relaxed);
            s1.store(hi, std::sync::atomic::Ordering::Relaxed);
        }
        let words = self.data as *mut u32;
        // SAFETY: caller bounds-checks `index` within `bytes / 8`.
        unsafe {
            words.add(i).write_volatile(lo);
            words.add(i + 1).write_volatile(hi);
        }
        self.mark_dirty(index as usize * 8);
    }

    fn drain_dirty_spans(&self) -> Vec<(u64, u64)> {
        let mut spans = Vec::new();
        let mut run_start: Option<usize> = None;
        let mut run_end: usize = 0;
        for (w, slot) in self.dirty.iter().enumerate() {
            let mut bits = slot.swap(0, std::sync::atomic::Ordering::AcqRel);
            while bits != 0 {
                let tz = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                let page = (w << 6) + tz;
                match run_start {
                    Some(_) if page == run_end => run_end = page + 1,
                    Some(start) => {
                        let off = (start * CARD_TABLE_PAGE) as u64;
                        let len = ((run_end - start) * CARD_TABLE_PAGE) as u64;
                        spans.push((off, len.min(self.bytes.saturating_sub(off))));
                        run_start = Some(page);
                        run_end = page + 1;
                    }
                    None => {
                        run_start = Some(page);
                        run_end = page + 1;
                    }
                }
            }
        }
        if let Some(start) = run_start {
            let off = (start * CARD_TABLE_PAGE) as u64;
            let len = ((run_end - start) * CARD_TABLE_PAGE) as u64;
            spans.push((off, len.min(self.bytes.saturating_sub(off))));
        }
        spans
    }
}

/// Fast lock-free check for whether any `DEFAULT` VRAM metadata table has
/// pending dirty 4 KiB pages to copy before submission.
pub(crate) fn card_tables_dirty() -> bool {
    CARD_TABLES_DIRTY.load(std::sync::atomic::Ordering::Acquire)
}

/// Records `CopyBufferRegion` + batched `SRV <-> COPY_DEST` transitions on
/// `list` for every `CardTable` with dirty pages. Returns the live tables
/// touched so the caller keeps both `card` and `staging` alive through the
/// prelude's GPU fence.
pub(crate) fn sync_card_tables(list: &ID3D12GraphicsCommandList) -> Vec<std::sync::Arc<CardTable>> {
    if !CARD_TABLES_DIRTY.swap(false, std::sync::atomic::Ordering::AcqRel) {
        return Vec::new();
    }
    let live: Vec<std::sync::Arc<CardTable>> = {
        let mut tables = CARD_TABLES.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::with_capacity(tables.len());
        tables.retain(|w| match w.upgrade() {
            Some(t) => {
                out.push(t);
                true
            }
            None => false,
        });
        out
    };
    let mut work: Vec<(std::sync::Arc<CardTable>, Vec<(u64, u64)>)> = Vec::new();
    for table in live {
        let spans = table.drain_dirty_spans();
        if !spans.is_empty() {
            work.push((table, spans));
        }
    }
    if work.is_empty() {
        return Vec::new();
    }
    let srv_state = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE
        | D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE;
    let make_barrier = |res: &ID3D12Resource, before, after| D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                // SAFETY: borrowed pointer kept alive by `work` / caller.
                pResource: unsafe { std::mem::transmute_copy(res) },
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    };
    let to_copy: Vec<D3D12_RESOURCE_BARRIER> = work
        .iter()
        .map(|(t, _)| make_barrier(&t.card, srv_state, D3D12_RESOURCE_STATE_COPY_DEST))
        .collect();
    let to_srv: Vec<D3D12_RESOURCE_BARRIER> = work
        .iter()
        .map(|(t, _)| make_barrier(&t.card, D3D12_RESOURCE_STATE_COPY_DEST, srv_state))
        .collect();
    // SAFETY: `list` is open; every `card` buffer starts in `srv_state` and
    // returns to `srv_state`; all spans lie within `bytes`.
    unsafe {
        list.ResourceBarrier(&to_copy);
        for (table, spans) in &work {
            for &(offset, len) in spans {
                if len > 0 {
                    list.CopyBufferRegion(&table.card, offset, &table.staging, offset, len);
                }
            }
        }
        list.ResourceBarrier(&to_srv);
    }
    work.into_iter().map(|(t, _)| t).collect()
}

/// Where the next texture placed inside `[start, end)` starts, past the
/// first bytes of the one at `start` ([`HEAD`]): what is there of the
/// texture at `start` ends there, whatever its full size. `None`: no view
/// in a slot shaders pick by index describes memory in that range.
pub(crate) fn next_start(start: u64, end: u64) -> Option<u64> {
    let heaps = PLACED_SPANS.lock().unwrap_or_else(|e| e.into_inner());
    heaps
        .iter()
        .filter_map(std::sync::Weak::upgrade)
        .filter_map(|spans| spans.lock().unwrap_or_else(|e| e.into_inner()).next_start(start, end))
        .min()
}

/// The lowest level that a view of the placed texture at `start` shows,
/// over the slots shaders pick by index that hold one now. The title
/// views a texture from the first level it holds. `None`: no such slot.
pub(crate) fn first_viewed(start: u64) -> Option<u32> {
    let heaps = PLACED_SPANS.lock().unwrap_or_else(|e| e.into_inner());
    heaps
        .iter()
        .filter_map(std::sync::Weak::upgrade)
        .filter_map(|spans| spans.lock().unwrap_or_else(|e| e.into_inner()).first_viewed(start))
        .min()
}

/// Levels on demand (`crate::tiles`): where the placed textures start
/// whose first level with memory changed since a texture pass last took
/// them ([`HostHeap::texture_views_remade`]).
static RESHOWN: Mutex<Vec<u64>> = Mutex::new(Vec::new());

/// The first level with memory of the placed texture at `start` changed:
/// its slots are made again at the next texture pass.
pub(crate) fn levels_changed(start: u64) {
    RESHOWN.lock().unwrap_or_else(|e| e.into_inner()).push(start);
}

/// [`levels_changed`] once the submissions begun so far (that of the list
/// whose step calls this among them) have run.
pub(crate) fn levels_changed_after(start: u64) {
    let after = crate::host::submissions().0;
    RESHOWN_AFTER.lock().unwrap_or_else(|e| e.into_inner()).push((after, start));
}

static RESHOWN_AFTER: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());

/// Slots that show a placed texture from another level than the title's view
/// in them says now, and are made from that view when the upload it needs
/// has run ([`HostHeap::texture_slot_flip`]).
struct Flip {
    /// The submission to wait for.
    after: u64,
    /// The heap (its address), the slot, where its record is and which
    /// record it was.
    heap: usize,
    index: u32,
    handle: u64,
    key: u64,
    /// The frame it was asked in, of a slot that shows nothing of the
    /// texture until then ([`HostHeap::texture_slot_show_after`]).
    late: Option<u64>,
}

/// Whether a title slot shows a texture that is new to it only once the
/// submission with its upload has finished (`VICTORY_SHOW_AFTER=1`; off).
/// Shown at once, the lists already on the card read it by index while it is
/// made: all three losses whose report had the address book (n08, n11, n15)
/// were page faults in a texture made and shown in the last tenth of a
/// second.
pub(crate) fn show_after() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SHOW_AFTER").is_some_and(|v| v != "0"))
}

/// Slots shown late ([`show_after`]), the frames they waited, the longest;
/// those that were given the neutral texture meanwhile; those not shown any
/// more when their time came.
static LATE: [std::sync::atomic::AtomicU64; 5] = [const { std::sync::atomic::AtomicU64::new(0) }; 5];

/// What a texture slot showed before its last write: its record (0: null or
/// the neutral texture), when (ms), and the submissions begun and finished.
#[cfg(feature = "diagnostics")]
static BEFORE: Mutex<std::collections::BTreeMap<u32, (u64, u64, (u64, u64), &'static str)>> =
    Mutex::new(std::collections::BTreeMap::new());

#[cfg(feature = "diagnostics")]
fn note_before(index: u32, was: u64, by: &'static str) {
    if crate::book::on() {
        let entry = (was, crate::host::now_ms(), crate::host::submissions(), by);
        BEFORE.lock().unwrap_or_else(|e| e.into_inner()).insert(index, entry);
    }
}

/// Gray stand-in texture shapes for a slot whose texture is not there yet
/// ([`neutral_of`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Neutral {
    /// 1x1, for 2D views and arrays.
    Flat,
    /// 1 texel wide, for 1D views and arrays.
    Line,
    /// 1x1x1, for 3D views.
    Volume,
    /// 1x1 with six faces, for cube views and cube arrays.
    Cube,
}

/// Whether 1D, 3D and cube views get a gray stand-in of their kind too, not
/// a null view (`VICTORY_NEUTRAL_ALL_KINDS`, on unless `=0`).
pub(crate) fn neutral_all_kinds() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_NEUTRAL_ALL_KINDS").is_none_or(|v| v != "0"))
}

/// Since the start: slots shown a gray stand-in by [`neutral_for`], by kind
/// ([`Neutral`]: 2D, 1D, 3D, cube).
pub(crate) static NEUTRAL_KINDS: [std::sync::atomic::AtomicU64; 4] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// A 1x1 gray texture, in the place of one that is not there yet.
#[allow(dead_code)]
fn neutral() -> Option<&'static ID3D12Resource> {
    neutral_of(Neutral::Flat)
}

/// The gray stand-in texture of `kind`, made once: colour 0x80, alpha just
/// under a half (`VICTORY_NEUTRAL_ALPHA`, 0 to 255; unset: 127).
fn neutral_of(kind: Neutral) -> Option<&'static ID3D12Resource> {
    static TEXTURES: [std::sync::OnceLock<Option<ID3D12Resource>>; 4] =
        [const { std::sync::OnceLock::new() }; 4];
    TEXTURES[kind as usize].get_or_init(|| make_neutral(kind)).as_ref()
}

/// Makes the gray stand-in of `kind` ([`neutral_of`]): one level of
/// R8G8B8A8, every face of a cube filled.
fn make_neutral(kind: Neutral) -> Option<ID3D12Resource> {
    let (dimension, depth_or_array) = match kind {
        Neutral::Flat => (D3D12_RESOURCE_DIMENSION_TEXTURE2D, 1u16),
        Neutral::Line => (D3D12_RESOURCE_DIMENSION_TEXTURE1D, 1),
        Neutral::Volume => (D3D12_RESOURCE_DIMENSION_TEXTURE3D, 1),
        Neutral::Cube => (D3D12_RESOURCE_DIMENSION_TEXTURE2D, 6),
    };
    let host = host()?;
    let device = &host.device;
    let (from, data) = host.upload_buffer(256)?;
    // SAFETY: the buffer's mapping; plain creation and recording,
    // waited for before what it names goes.
    unsafe {
        // Colour 0x80 (the middle, for colour, normal and material textures alike);
        // alpha 0x7F, just under a half, so that surfaces cut out by alpha (leaves,
        // fences, wires) are discarded while their texture is not there.
        let alpha = std::env::var("VICTORY_NEUTRAL_ALPHA")
            .ok()
            .and_then(|v| v.trim().parse::<u8>().ok())
            .unwrap_or(0x7f);
        for pixel in std::slice::from_raw_parts_mut(data, 256).chunks_exact_mut(4) {
            pixel.copy_from_slice(&[0x80, 0x80, 0x80, alpha]);
        }
        let mut made: Option<ID3D12Resource> = None;
        device
            .CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                D3D12_HEAP_FLAG_NONE,
                &D3D12_RESOURCE_DESC {
                    Dimension: dimension,
                    Width: 1,
                    Height: 1,
                    DepthOrArraySize: depth_or_array,
                    MipLevels: 1,
                    Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    ..Default::default()
                },
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut made,
            )
            .ok()?;
        let made = made?;
        let queue: ID3D12CommandQueue = device
            .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_COPY, ..Default::default() })
            .ok()?;
        let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY).ok()?;
        let list: ID3D12GraphicsCommandList =
            device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &allocator, None).ok()?;
        let footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
            Offset: 0,
            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                Width: 1,
                Height: 1,
                Depth: 1,
                RowPitch: 256,
            },
        };
        let source = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(&from),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
        };
        let subresources = if dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D {
            1
        } else {
            u32::from(depth_or_array)
        };
        for sub in 0..subresources {
            let to = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&made),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: sub },
            };
            list.CopyTextureRegion(&to, 0, 0, 0, &source, None);
        }
        list.Close().ok()?;
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()?;
        queue.ExecuteCommandLists(&[Some(windows::core::Interface::cast(&list).ok()?)]);
        queue.Signal(&fence, 1).ok()?;
        // (Without an event: this waits.)
        fence.SetEventOnCompletion(1, windows::Win32::Foundation::HANDLE::default()).ok()?;
        if kind != Neutral::Flat {
            tracing::info!("textures: gray stand-in made for {kind:?} views (VICTORY_NEUTRAL_ALL_KINDS=0: a null view)");
        }
        Some(made)
    }
}

/// Makes the descriptor of a gray stand-in ([`neutral_of`]) for a slot of
/// `view` at `at`, if the view is a 2D texture's or an array's (with
/// [`neutral_all_kinds`] also a 1D, 3D or cube texture's, of a stand-in of
/// that kind); else a null one of its kind.
fn neutral_for(view: &View, at: D3D12_CPU_DESCRIPTOR_HANDLE) -> Option<ID3D12Resource> {
    const TEXTURE1D: u32 = 2;
    const TEXTURE1D_ARRAY: u32 = 3;
    const TEXTURE2D: u32 = 4;
    const TEXTURE2D_ARRAY: u32 = 5;
    const TEXTURE3D: u32 = 8;
    const TEXTURECUBE: u32 = 9;
    const TEXTURECUBE_ARRAY: u32 = 10;
    let dimension = match view {
        View::Shader(_, Some(desc)) => desc[1],
        View::Placed(false, resource, desc) if resource[0] != 1 => desc[1],
        _ => 0,
    };
    let all = neutral_all_kinds();
    let srv = |dimension, anonymous| D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        ViewDimension: dimension,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: anonymous,
    };
    let (kind, desc) = match dimension {
        TEXTURE2D => (
            Neutral::Flat,
            srv(
                D3D12_SRV_DIMENSION_TEXTURE2D,
                D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2D: D3D12_TEX2D_SRV { MipLevels: 1, ..Default::default() },
                },
            ),
        ),
        TEXTURE2D_ARRAY => (
            Neutral::Flat,
            srv(
                D3D12_SRV_DIMENSION_TEXTURE2DARRAY,
                D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2DArray: D3D12_TEX2D_ARRAY_SRV { MipLevels: 1, ArraySize: 1, ..Default::default() },
                },
            ),
        ),
        TEXTURE1D if all => (
            Neutral::Line,
            srv(
                D3D12_SRV_DIMENSION_TEXTURE1D,
                D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture1D: D3D12_TEX1D_SRV { MipLevels: 1, ..Default::default() },
                },
            ),
        ),
        TEXTURE1D_ARRAY if all => (
            Neutral::Line,
            srv(
                D3D12_SRV_DIMENSION_TEXTURE1DARRAY,
                D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture1DArray: D3D12_TEX1D_ARRAY_SRV { MipLevels: 1, ArraySize: 1, ..Default::default() },
                },
            ),
        ),
        TEXTURE3D if all => (
            Neutral::Volume,
            srv(
                D3D12_SRV_DIMENSION_TEXTURE3D,
                D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture3D: D3D12_TEX3D_SRV { MipLevels: 1, ..Default::default() },
                },
            ),
        ),
        TEXTURECUBE if all => (
            Neutral::Cube,
            srv(
                D3D12_SRV_DIMENSION_TEXTURECUBE,
                D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    TextureCube: D3D12_TEXCUBE_SRV { MipLevels: 1, ..Default::default() },
                },
            ),
        ),
        TEXTURECUBE_ARRAY if all => (
            Neutral::Cube,
            srv(
                D3D12_SRV_DIMENSION_TEXTURECUBEARRAY,
                D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    TextureCubeArray: D3D12_TEXCUBE_ARRAY_SRV { MipLevels: 1, NumCubes: 1, ..Default::default() },
                },
            ),
        ),
        _ => {
            null_for(view, at);
            return None;
        }
    };
    let (Some(texture), Some(host)) = (neutral_of(kind), host()) else {
        null_for(view, at);
        return None;
    };
    // SAFETY: a slot of our heap, a live texture of the view's kind.
    unsafe { host.device.CreateShaderResourceView(texture, Some(&desc), at) };
    NEUTRAL_KINDS[kind as usize].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    Some(texture.clone())
}

/// Gives a pending block-compressed SRV the same neutral sample as a deferred
/// upload (`VICTORY_NEUTRAL_PENDING=0`: typed null).
fn streaming_fallback(view: &View, at: D3D12_CPU_DESCRIPTOR_HANDLE, path: usize) -> Option<ID3D12Resource> {
    let format = match view {
        View::Shader(_, Some(desc)) => DXGI_FORMAT(desc[0] as i32),
        View::Placed(false, resource, desc) if resource[0] != 1 => DXGI_FORMAT(desc[0] as i32),
        _ => DXGI_FORMAT_UNKNOWN,
    };
    match format {
        DXGI_FORMAT_BC1_UNORM
        | DXGI_FORMAT_BC1_UNORM_SRGB
        | DXGI_FORMAT_BC2_UNORM
        | DXGI_FORMAT_BC2_UNORM_SRGB
        | DXGI_FORMAT_BC3_UNORM
        | DXGI_FORMAT_BC3_UNORM_SRGB
        | DXGI_FORMAT_BC4_UNORM
        | DXGI_FORMAT_BC5_UNORM
        | DXGI_FORMAT_BC7_UNORM
        | DXGI_FORMAT_BC7_UNORM_SRGB => {
            NEUTRAL[path].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if neutral_pending() {
                neutral_for(view, at)
            } else {
                null_for(view, at);
                None
            }
        }
        _ => {
            null_for(view, at);
            None
        }
    }
}

/// Whether a compressed texture that is not there yet is shown as the neutral
/// texture on the two paths of [`streaming_fallback`] (on;
/// `VICTORY_NEUTRAL_PENDING=0`: as a typed null).
fn neutral_pending() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_NEUTRAL_PENDING").is_none_or(|v| v != "0"))
}

/// Since the start, slots that got the neutral texture in place of one not
/// there yet: taken back, no host object yet, and waiting on upload.
static NEUTRAL: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];
const TAKEN_BACK: usize = 0;
const NO_OBJECT: usize = 1;
const UPLOAD_WAITS: usize = 2;

/// Since the start, slots whose upload had run but whose memory was not mapped
/// at that moment: put back in the queue ([`HostHeap::texture_slots_flip`]).
pub(crate) static FLIP_AWAY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Whether such a slot is put back into the texture pass's queue (on;
/// `VICTORY_FLIP_REQUEUE=0`: left out, as before).
fn flip_requeue() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_FLIP_REQUEUE").is_none_or(|v| v != "0"))
}

static FLIPS: Mutex<Vec<Flip>> = Mutex::new(Vec::new());

/// Deferred slot flips recorded into an open or not-yet-submitted command
/// list (`HostHeap::flip`), tracked so a one-shot decoration bake draw can
/// promote them out of the `neutral()` gray stand-in before sampling them.
pub(crate) struct PendingListFlip {
    id: u64,
    pub(crate) origin: (usize, u64),
    flip: Flip,
}

impl PendingListFlip {
    pub(crate) fn index(&self) -> u32 {
        self.flip.index
    }

    pub(crate) fn handle(&self) -> u64 {
        self.flip.handle
    }

    pub(crate) fn key(&self) -> u64 {
        self.flip.key
    }
}

static NEXT_PENDING_FLIP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
static PENDING_LIST_FLIPS: Mutex<Vec<PendingListFlip>> = Mutex::new(Vec::new());
static PENDING_LIST_COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn take_pending_list_flip(id: u64) -> Option<Flip> {
    if PENDING_LIST_COUNT.load(std::sync::atomic::Ordering::Acquire) == 0 {
        return None;
    }
    let mut pending = PENDING_LIST_FLIPS.lock().unwrap_or_else(|e| e.into_inner());
    let pos = pending.iter().position(|p| p.id == id)?;
    let entry = pending.swap_remove(pos);
    PENDING_LIST_COUNT.store(pending.len(), std::sync::atomic::Ordering::Release);
    Some(entry.flip)
}

fn remove_pending_list_flip(id: u64) {
    let _ = take_pending_list_flip(id);
}

/// Makes the slots whose new texture's upload has run
/// ([`HostHeap::texture_views_remade`] + [`HostHeap::texture_slots_flip`]); on
/// any thread. Not if the heap is at something else: the next texture pass does.
pub(crate) fn flip_now() {
    let _ = super::with_view_heap(|host| {
        if crate::texture::ahead::grown_on() {
            host.texture_views_remade();
        }
        host.texture_slots_flip()
    });
}

/// Since the start: slots made from their new view after its upload had run,
/// and those the title had written again by then.
pub(crate) static FLIPPED: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// The key of the record at `handle`, a view's descriptor slot; 0: none.
fn record_key(handle: u64) -> u64 {
    // SAFETY: the handle is a descriptor slot in title memory.
    let [tag, i, generation] = unsafe { (handle as *const [u32; 3]).read_unaligned() };
    if tag == VIEW_TAG { u64::from(generation) << 32 | u64::from(i) } else { 0 }
}

/// Levels on demand (`crate::tiles`): where the placed textures start
/// whose last upload left a held level without tiles (the card had no
/// room, or no heap could be had), and when (`crate::host::moment`). A
/// texture pass makes their slots due again once the card has room
/// ([`HostHeap::texture_slots_waiting`]).
static WAITING: Mutex<std::collections::BTreeMap<u64, u64>> = Mutex::new(std::collections::BTreeMap::new());

/// The last upload of the placed texture at `start` left a held level
/// without tiles. A texture picked by index is uploaded once and then
/// only when its memory is found changed, and its staging buffer goes
/// with the upload: without this the level stayed empty (the texture
/// blurred, or black if no level had tiles) for as long as the title left
/// its memory alone, where a texture refused for want of room is tried
/// again.
pub(crate) fn levels_waiting(start: u64) {
    WAITING.lock().unwrap_or_else(|e| e.into_inner()).insert(start, crate::host::moment());
}

/// Placed textures (by the start of their memory) filled while the runtime
/// was remapping with less than was mapped of them
/// (`crate::texture::fill_unlocked`), whose slots the next texture pass
/// makes due again; and how often in a row that was, which ends it: memory
/// that is shown and cannot be read would be uploaded again every frame.
static SHORT: Mutex<(std::collections::BTreeSet<u64>, std::collections::BTreeMap<u64, u32>)> =
    Mutex::new((std::collections::BTreeSet::new(), std::collections::BTreeMap::new()));

/// Fillings in a row of one texture that got less than was mapped, after
/// which its slots wait for the next notice of its memory.
const SHORT_IN_A_ROW: u32 = 8;

/// The placed texture at `start` was filled with less than was mapped.
pub(crate) fn read_short(start: u64) {
    let mut short = SHORT.lock().unwrap_or_else(|e| e.into_inner());
    let times = short.1.entry(start).or_insert(0);
    *times += 1;
    if *times <= SHORT_IN_A_ROW {
        short.0.insert(start);
    }
}

/// The placed texture at `start` was filled with all that was mapped.
pub(crate) fn read_all(start: u64) {
    let mut short = SHORT.lock().unwrap_or_else(|e| e.into_inner());
    if !short.1.is_empty() {
        short.1.remove(&start);
    }
}

/// Title memory by the placed texture views that describe it: per span of
/// memory (its start, its end at full size) the title slots holding a
/// view of a texture that takes exactly that span. A console title need
/// not clear a descriptor when it streams a texture out, so a newer view
/// that cannot be there together with an older one is all that says the
/// older one is stale ([`Rule`] says when that is). Views of one span with
/// different descriptions (the formats of one family, say) are one
/// texture's.
///
/// Spans may overlap: a texture's smallest levels lie at the start of its
/// memory, and a title that holds only those puts the next texture where
/// the larger ones would be (the title: three 512x256 textures
/// of 0x2c000 bytes each whose starts are 0x2000 and 0x4000 apart, all
/// three read by the same frame's draws, run 188). What is there of a
/// texture ends where the next one starts.
/// No host heap is needed, so it is tested without one.
#[derive(Default)]
pub(crate) struct Spans {
    /// When a newer view makes an older one stale.
    rule: Rule,
    by_start: std::collections::BTreeMap<u64, (u64, std::collections::BTreeSet<u32>)>,
    by_slot: std::collections::HashMap<u32, u64>,
    /// The level each slot's view starts at, and where what it is read from
    /// ends ([`Spans::shows`]).
    first: std::collections::HashMap<u32, (u32, u64)>,
    /// The bytes a placed texture takes, by resource description: worked
    /// out once for each (a title writes the views of a few thousand
    /// descriptions, thousands of times a frame).
    sizes: std::collections::HashMap<[u32; 14], Option<u64>>,
    /// `VICTORY_VIEW_REPOINT`: the slots left out, by span ([`repoint`]).
    orphans: repoint::Orphans,
}

mod repoint;
mod stripes;
use stripes::Stripes;

/// When a view the title writes makes an older view of other memory stale.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Rule {
    /// When it starts where the older one starts: at the same address
    /// with another length, or within the older one's first [`HEAD`]
    /// bytes (or the older within its own). No two textures share the
    /// block of their smallest levels. A view that only reaches into the
    /// address range of an older texture's larger levels says nothing.
    #[default]
    Start,
    /// Whenever their spans at full size overlap (the rule until run
    /// 188, where it made null the slots of textures packed as above:
    /// each view written took its neighbours out of the queue and off the
    /// card, for good). `VICTORY_STALE_TEXTURES=overlap`.
    Overlap,
    /// Never; a view that would be stale under [`Rule::Overlap`] is left
    /// out of the spans instead. `VICTORY_STALE_TEXTURES=0`, as before.
    Never,
}

/// The first bytes of a placed texture that are its own under
/// [`Rule::Start`]: the 4 KiB block its smallest levels share. (Of 129
/// pairs of overlapping neighbours in the listings of runs 188 and 189,
/// none starts closer than 0x2000 to the one before it.)
const HEAD: u64 = 4096;

impl Spans {
    /// The bytes of title memory a placed texture with the resource
    /// description `desc` takes (`crate::resource::placed_bytes`).
    fn bytes(&mut self, desc: &[u32; 14]) -> Option<u64> {
        if let Some(&known) = self.sizes.get(desc) {
            return known;
        }
        let bytes = crate::resource::placed_bytes(desc);
        self.sizes.insert(*desc, bytes);
        bytes
    }

    /// The starts of the spans that overlap `[start, end)`, each taken to
    /// end where the next one starts: the last span that starts before
    /// `start`, if it reaches past it at full size, and every span that
    /// starts inside.
    fn overlapping(&self, start: u64, end: u64) -> Vec<u64> {
        let before = self
            .by_start
            .range(..start)
            .next_back()
            .filter(|(_, span)| span.0 > start)
            .map(|(at, _)| *at);
        before.into_iter().chain(self.by_start.range(start..end).map(|(at, _)| *at)).collect()
    }

    /// Slot `index` holds a view of a texture in `[start, end)`. `newer`:
    /// the title wrote it now, so the slots whose views cannot be there
    /// with it ([`Rule`]) are stale: they are returned, and forgotten.
    /// Otherwise (a draw made the slot from what it held), and under
    /// [`Rule::Never`], a view that clashes with other spans is left out.
    fn note(&mut self, index: u32, start: u64, end: u64, newer: bool) -> Vec<u32> {
        let same = |span: Option<&(u64, std::collections::BTreeSet<u32>)>| span.is_some_and(|s| s.0 == end);
        if self.by_slot.get(&index) == Some(&start) && same(self.by_start.get(&start)) {
            return Vec::new();
        }
        self.forget(index);
        if end <= start {
            return Vec::new();
        }
        let rule = self.rule;
        let head_end = end.min(start.saturating_add(HEAD));
        // The spans the view cannot be there with.
        let clashing: Vec<u64> = match rule {
            Rule::Start => self
                .by_start
                .range(start.saturating_sub(HEAD - 1)..start.saturating_add(HEAD))
                .filter(|&(at, span)| *at < head_end && start < span.0.min(at.saturating_add(HEAD)))
                .map(|(at, _)| *at)
                .collect(),
            Rule::Overlap | Rule::Never => self.overlapping(start, end),
        };
        let mut stale = Vec::new();
        let now = if repoint::on() { crate::host::now_ms() } else { 0 };
        for at in clashing {
            if at == start && same(self.by_start.get(&at)) {
                continue;
            }
            if !newer || rule == Rule::Never {
                self.orphans.left_out(index, start, end, now);
                return stale;
            }
            if let Some((old_end, slots)) = self.by_start.remove(&at) {
                // The first of them are said with both spans, to tell a
                // replacement from a neighbour in one launch's log.
                static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                if SAID.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 48 {
                    tracing::info!(
                        slot = index,
                        start = format_args!("{start:#x}"),
                        end = format_args!("{end:#x}"),
                        stale_start = format_args!("{at:#x}"),
                        stale_end = format_args!("{old_end:#x}"),
                        stale_slots = slots.len(),
                        rule = ?rule,
                        "a placed texture view makes older views of other memory stale"
                    );
                }
                for slot in slots {
                    self.by_slot.remove(&slot);
                    self.orphans.left_out(slot, at, old_end, now);
                    stale.push(slot);
                }
            }
        }
        self.by_start.entry(start).or_insert_with(|| (end, Default::default())).1.insert(index);
        self.by_slot.insert(index, start);
        stale
    }

    /// The view in slot `index` starts at level `first` of its texture; the
    /// memory of that and the smaller levels ends at `end`.
    fn shows(&mut self, index: u32, first: u32, end: u64) {
        self.first.insert(index, (first, end));
    }

    /// Whether slot `index`'s view is read from memory at or past `start`.
    fn reaches(&self, index: u32, start: u64) -> bool {
        self.first.get(&index).is_none_or(|&(_, end)| end > start)
    }

    /// The lowest level a view of the texture at `start` starts at.
    fn first_viewed(&self, start: u64) -> Option<u32> {
        self.by_start.get(&start)?.1.iter().filter_map(|slot| self.first.get(slot)).map(|&(first, _)| first).min()
    }

    /// The first span that starts inside `[start, end)` past the first
    /// [`HEAD`] bytes of it.
    fn next_start(&self, start: u64, end: u64) -> Option<u64> {
        self.by_start.range(start.saturating_add(HEAD)..end).next().map(|(at, _)| *at)
    }

    /// The slots that hold a view of the texture at `start`.
    fn slots_at(&self, start: u64) -> Vec<u32> {
        self.by_start.get(&start).map(|span| span.1.iter().copied().collect()).unwrap_or_default()
    }

    /// Slot `index` holds no placed texture view any more.
    fn forget(&mut self, index: u32) {
        self.first.remove(&index);
        self.orphans.forget(index);
        let Some(start) = self.by_slot.remove(&index) else {
            return;
        };
        if let Some(span) = self.by_start.get_mut(&start) {
            span.1.remove(&index);
            if span.1.is_empty() {
                let end = span.0;
                self.by_start.remove(&start);
                if repoint::on() {
                    self.orphans.touched(start, end, repoint::Why::Freed, crate::host::now_ms());
                }
            }
        }
    }

    /// The slots whose texture's memory overlaps `[start, end)`.
    fn slots_in(&self, start: u64, end: u64) -> Vec<u32> {
        self.overlapping(start, end)
            .iter()
            .filter_map(|at| self.by_start.get(at))
            .flat_map(|span| span.1.iter().copied())
            .filter(|&slot| self.reaches(slot, start))
            .collect()
    }

    /// The slots of the textures that hold bytes of `[start, end)`, for a
    /// write there: as [`Spans::slots_in`], but when a texture starts at
    /// `start` itself the one before it is left out (it ends where that
    /// one starts, and a request that fills a texture begins at its first
    /// byte: `slots_in` would name its neighbour with every such write).
    fn slots_holding(&self, start: u64, end: u64) -> Vec<u32> {
        if end <= start {
            return Vec::new();
        }
        let before = if self.by_start.contains_key(&start) {
            None
        } else {
            self.by_start.range(..start).next_back().filter(|(_, span)| span.0 > start).map(|(_, span)| span)
        };
        before
            .into_iter()
            .chain(self.by_start.range(start..end).map(|(_, span)| span))
            .flat_map(|span| span.1.iter().copied())
            .filter(|&slot| self.reaches(slot, start))
            .collect()
    }
}

/// Title memory written behind the guards' back whose bytes are there
/// (DirectStorage's reads into physical pages, at the addresses the title
/// has them mapped; `crate::watch::title_memory_written`), since a texture
/// pass last took the ranges ([`page_written`]). Kept apart from
/// [`REMAPPED`] so that what such writes do is counted by itself.
static PAGE_WRITTEN: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());
/// Physical-page writes retained specifically for one-shot decoration/ped
/// texture bakes when `VICTORY_PAGE_WRITES` bit 2 is off (the default): normal
/// frames stay free of queue flooding while every bake still sees freshly
/// DirectStorage-streamed texture bytes immediately instead of waiting on
/// `RECHECK_FRAMES`.
static BAKE_PAGE_WRITTEN: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());

/// Since the start: such ranges kept for a pass; ranges dropped because no
/// pass took them; slots of placed textures that held bytes of them when a
/// pass took them; of those, the slots whose texture had been uploaded
/// before the write (out of the queue, or in it after an upload): they are
/// the ones that kept the bytes from before, and the ones made due when
/// `VICTORY_PAGE_WRITES` asks for it.
pub(crate) static PAGE_WRITES: [std::sync::atomic::AtomicU64; 4] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Frames from the pass that takes a written range to the look at its
/// slots: the levels of one texture arrive in a few requests, and a look
/// two frames on takes those of the next frame with it.
const PAGE_WRITE_AFTER: u64 = 2;

/// The bytes of a write the guards do not see are in title memory `[at,
/// at + len)`: the placed textures there changed with no descriptor
/// written and nothing mapped. Kept for the next texture pass
/// ([`HostHeap::texture_slots_page_written`]), as [`remapped`] keeps its
/// ranges; locks one mutex and calls nothing.
pub(crate) fn page_written(at: usize, len: usize) {
    use std::sync::atomic::Ordering::Relaxed;
    let (keep, most) = kept_ranges();
    let (start, end) = (at as u64, at.saturating_add(len) as u64);
    if end <= SPANNED[0].load(Relaxed) || start >= SPANNED[1].load(Relaxed) {
        return;
    }
    let mut ranges = PAGE_WRITTEN.lock().unwrap_or_else(|e| e.into_inner());
    PAGE_WRITES[0].fetch_add(1, Relaxed);
    if let Some(last) = ranges.last_mut()
        && last.1 == start
    {
        last.1 = end;
        return;
    }
    if ranges.len() >= most {
        if keep {
            join(&mut ranges);
        }
        if ranges.len() >= most {
            PAGE_WRITES[1].fetch_add(ranges.len() as u64, Relaxed);
            ranges.clear();
        }
    }
    ranges.push((start, end));
}

/// Title memory the runtime mapped, unmapped or is about to write since a
/// texture pass last took the ranges ([`remapped`]).
static REMAPPED: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());

/// The lowest start and the highest end of any span of [`Spans`] so far
/// (the start is `u64::MAX` until there is one): what the runtime does to
/// memory outside is none of the texture pass's business.
static SPANNED: [std::sync::atomic::AtomicU64; 2] = [
    std::sync::atomic::AtomicU64::new(u64::MAX),
    std::sync::atomic::AtomicU64::new(0),
];

/// Since the start: slots whose view a newer view of other memory there
/// made stale; ranges of memory noted as mapped, unmapped or written;
/// ranges dropped because no pass took them; slots made due by such
/// ranges; and made slots whose memory was found unmapped (made null).
pub(crate) static STALE: [std::sync::atomic::AtomicU64; 5] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 5];

/// Since the start: slots given up as streamed out that were shown a gray
/// stand-in instead of a null view ([`HostHeap::texture_slot_gone`]), and of
/// them those put first in the queue when their memory was noted as mapped
/// again ([`HostHeap::texture_slots_remapped`]).
pub(crate) static GONE_NEUTRAL: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Whether a slot given up as streamed out shows a gray stand-in of its kind
/// and goes first in the queue when its memory comes back
/// (`VICTORY_GONE_NEUTRAL=0`: fallback of a taken-back slot, as before).
fn gone_neutral_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_GONE_NEUTRAL").is_none_or(|v| v != "0"))
}

/// When a view the title writes makes older views of other memory stale
/// ([`Rule`]): where it starts in the block of their smallest levels, by
/// default; `VICTORY_STALE_TEXTURES=0`: never, as before;
/// `VICTORY_STALE_TEXTURES=overlap`: wherever their spans overlap, the rule
/// until run 188.
fn stale_rule() -> Rule {
    static RULE: std::sync::OnceLock<Rule> = std::sync::OnceLock::new();
    *RULE.get_or_init(|| match std::env::var("VICTORY_STALE_TEXTURES").as_deref() {
        Ok("0") => Rule::Never,
        Ok("overlap") => Rule::Overlap,
        _ => Rule::Start,
    })
}

/// How many ranges of mapped or written memory are kept until a texture pass
/// takes them, and whether they are joined ([`join`]) before any are thrown
/// away: 131,072 and joined (`VICTORY_REMAP_KEEP=0`: 32,768, cleared when full).
fn kept_ranges() -> (bool, usize) {
    static KEEP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let keep = *KEEP.get_or_init(|| std::env::var_os("VICTORY_REMAP_KEEP").is_none_or(|v| v != "0"));
    (keep, if keep { 1 << 17 } else { 1 << 15 })
}

/// The runtime mapped or unmapped title memory `[at, at + len)`, or is
/// about to write it through the kernel (`crate::watch`): the placed
/// textures there may have arrived, gone, or changed with no descriptor
/// written. The range is kept for the next texture pass
/// ([`HostHeap::texture_slots_remapped`]). Called with the runtime's own
/// locks held: this locks one mutex of its own and calls nothing.
pub(crate) fn remapped(at: usize, len: usize) {
    use std::sync::atomic::Ordering::Relaxed;
    let (keep, most) = kept_ranges();
    let (start, end) = (at as u64, at.saturating_add(len) as u64);
    if end <= SPANNED[0].load(Relaxed) || start >= SPANNED[1].load(Relaxed) {
        return;
    }
    let mut ranges = REMAPPED.lock().unwrap_or_else(|e| e.into_inner());
    STALE[1].fetch_add(1, Relaxed);
    // Pages are mapped one after the other.
    if let Some(last) = ranges.last_mut()
        && last.1 == start
    {
        last.1 = end;
        return;
    }
    if ranges.len() >= most {
        if keep {
            join(&mut ranges);
        }
        if ranges.len() >= most {
            // No pass runs (no shader that picks textures by index is bound):
            // the slots there are looked at when they are due, as before.
            STALE[2].fetch_add(ranges.len() as u64, Relaxed);
            ranges.clear();
        }
    }
    ranges.push((start, end));
}

/// Ranges of memory, those that touch made one (DexNom/VIctory 921d8d3b:
/// several threads map and write, some 5,000 ranges a frame, the same
/// textures' over and over, and each was looked up).
fn join(ranges: &mut Vec<(u64, u64)>) {
    ranges.sort_unstable();
    ranges.dedup_by(|next, last| {
        if next.0 > last.1 {
            return false;
        }
        last.1 = last.1.max(next.1);
        true
    });
}

/// Frames for which a slot a draw read through a table counts as a table's
/// slot ([`HostHeap::tabled`]).
const TABLED_FRAMES: u64 = 240;

/// Frames a write of a table's slot waits in the queue for the draw that
/// reads it, before the slot is taken for one shaders pick by index.
/// Frames as `crate::frame::current` counts them: in its opening cutscene
/// The title begins two or three of them per frame it presents
/// (435 begun in the 353 s of run 52's, for some 140 presented).
const TABLED_GRACE: u64 = 8;

/// Frames for which a record copied into a slot a draw read through a
/// table is left to such a draw ([`HostHeap::copied_tabled`]).
const COPIED_FRAMES: u32 = 8;

/// Frames a record copied into any other slot waits for one, before it is
/// taken for one shaders pick by index ([`HostHeap::copied_wait`]).
const COPIED_GRACE: u64 = 4;

/// In [`HostHeap::tabled`]: a draw read the slot in that frame.
const TABLED_READ: u32 = 1 << 31;

/// Since the start: writes of texture views into slots that count as a
/// table's (due later), and slots that left the queue because a draw read
/// them through a table.
pub(crate) static TABLED_WRITES: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Whether slots draws read through tables leave the queue of textures
/// picked by index; `VICTORY_TABLED_TEXTURES=1` keeps them in it as
/// before.
fn tabled_out() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TABLED_TEXTURES").is_none_or(|v| v != "1"))
}

/// Fast hash map keyed by title descriptor slot index (`u32`).
type SlotMap<V> = std::collections::HashMap<u32, V, std::hash::BuildHasherDefault<crate::host::AddressHash>>;

/// Entry has cold recheck metadata in [`TextureQueue::checked`].
const FLAG_CHECKED: u8 = 1;
/// Entry has partial-upload mapped byte count in [`TextureQueue::mapped`].
const FLAG_MAPPED: u8 = 2;
/// Entry is a slot given up as streamed out whose memory came back
/// ([`TextureQueue::changed_soon`]): prioritized ahead of fresh slots.
const FLAG_SOON: u8 = 4;

/// Dense 32-byte hot entry for [`TextureQueue`]: two entries fit per 64-byte
/// cache line so `texture_slots_due_known` and `census` stream linearly without
/// `BTreeMap` pointer chasing or touching cold 40-byte [`TextureRecheck`] state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct QueueEntry {
    /// The frame from which the slot is due.
    due: u64,
    /// The frame it was written in.
    written: u64,
    /// Which write of the queue put it here: the pass hands it back with
    /// what it did, so a slot written again meanwhile stays as written.
    write: u64,
    /// Title descriptor slot index.
    index: u32,
    /// Looks in a row that found nothing to upload (its memory not mapped,
    /// or no more of it than at the last upload).
    looks: u8,
    /// Bitmask of [`FLAG_CHECKED`] and [`FLAG_MAPPED`].
    flags: u8,
}

const _: () = assert!(std::mem::size_of::<QueueEntry>() == 32);

/// What the pass over textures picked by index found of a slot it took, as
/// told to the queue in one batch ([`HostHeap::texture_slots_told`]).
#[derive(Clone, Copy, Debug)]
pub(crate) enum Told {
    /// Up to date ([`HostHeap::texture_slot_done`]): due again from frame
    /// `.0` with `.1` bytes of its memory there, or not until written.
    Done(Option<(u64, u64)>),
    /// Uploaded whole, looked at again ([`HostHeap::texture_slot_recheck`]).
    Recheck(u64, TextureRecheck),
    /// Nothing to upload now ([`HostHeap::texture_slot_later`]): frame and cap.
    Later(u64, u64),
    /// Held for want of room on the card ([`HostHeap::texture_slot_held`]).
    Held(u64),
}

/// What a single-pass due scan collects under `textures`'s lock before sorting.
struct Due {
    again: Vec<(u32, u64, Option<TextureRecheck>)>,
    fresh: Vec<(u32, u64, Option<TextureRecheck>)>,
}

impl Due {
    fn ordered(mut self, max: usize) -> (Vec<(u32, u64)>, Vec<Option<TextureRecheck>>) {
        let newest_first =
            |a: &(u32, u64, Option<TextureRecheck>), b: &(u32, u64, Option<TextureRecheck>)| b.1.cmp(&a.1);
        self.again.sort_unstable_by(newest_first);
        self.fresh.sort_unstable_by(newest_first);
        let cap = (self.again.len() + self.fresh.len()).min(max);
        let mut order = Vec::with_capacity(cap);
        let mut known = Vec::with_capacity(cap);
        for &(index, write, checked) in self.again.iter().take(max) {
            order.push((index, write));
            known.push(checked);
        }
        let (mut new, mut old) = (0, self.fresh.len());
        while new < old && order.len() < max {
            let (index, write, checked) = self.fresh[new];
            order.push((index, write));
            known.push(checked);
            new += 1;
            if new < old && order.len() < max {
                old -= 1;
                let (index, write, checked) = self.fresh[old];
                order.push((index, write));
                known.push(checked);
            }
        }
        (order, known)
    }
}

/// The last whole upload of a texture picked by index. A zero fingerprint
/// means the slot has no recheck scheduled.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TextureRecheck {
    pub(crate) address: u64,
    pub(crate) bytes: u64,
    pub(crate) fingerprint: u64,
    pub(crate) unchanged_looks: u8,
    pub(crate) uploaded: u64,
    /// This descriptor has already had an in-place change without a notice.
    pub(crate) changed_in_place: bool,
}

/// The queue of title slots whose texture view waits to be brought up to
/// Lock-free atomic shadow of [`TextureQueue`] membership (`slots[i]` holds
/// the slot's current write number, or `0` if absent), write counter, and
/// whether any slots are held back (`VICTORY_QUEUE_MARKS=0` disables).
#[derive(Default)]
pub(crate) struct QueueMarks {
    slots: Box<[std::sync::atomic::AtomicU64]>,
    writes: std::sync::atomic::AtomicU64,
    has_held: std::sync::atomic::AtomicBool,
}

impl QueueMarks {
    fn new(count: usize) -> Self {
        QueueMarks {
            slots: (0..count).map(|_| std::sync::atomic::AtomicU64::new(0)).collect(),
            writes: std::sync::atomic::AtomicU64::new(0),
            has_held: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn set(&self, index: u32, write: u64) {
        if let Some(mark) = self.slots.get(index as usize) {
            mark.store(write, std::sync::atomic::Ordering::Release);
        }
    }

    fn get(&self, index: u32) -> Option<u64> {
        Some(self.slots.get(index as usize)?.load(std::sync::atomic::Ordering::Acquire))
    }

    fn note_write(&self, write: u64) {
        self.writes.store(write, std::sync::atomic::Ordering::Release);
    }

    fn writes(&self) -> u64 {
        self.writes.load(std::sync::atomic::Ordering::Acquire)
    }

    fn set_held(&self, held: bool) {
        self.has_held.store(held, std::sync::atomic::Ordering::Release);
    }

    fn has_held(&self) -> bool {
        self.has_held.load(std::sync::atomic::Ordering::Acquire)
    }
}

/// Whether [`QueueMarks`] avoids locking [`HostHeap::textures`] on no-ops
/// (`VICTORY_QUEUE_MARKS=0` disables; on by default).
fn queue_marks() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_QUEUE_MARKS").is_none_or(|v| v != "0"))
}

/// Whether a title slot that would show a freshly pooled texture waits until
/// submissions begun before that texture was made have finished
/// (`VICTORY_SHOW_NEW_LATER=1`; off by default).
pub(crate) fn show_new_later() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SHOW_NEW_LATER").is_some_and(|v| v == "1"))
}

/// Slots [`show_new_later`] holds back now: heap, slot, record.
static NEW_PENDING: std::sync::LazyLock<Mutex<std::collections::HashSet<(usize, u32, u64)>>> =
    std::sync::LazyLock::new(Default::default);

/// Slots held back by [`show_new_later`] since the start.
pub(crate) static NEW_LATER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The submissions begun when the host texture `view` shows was made, if
/// one begun before that may still run (`crate::pool::begun_before`).
fn begun_before(view: &View) -> Option<u64> {
    let shader = match view {
        View::Placed(false, resource, _) if resource[0] != 1 => placed_texture(view)?,
        View::Shader(..) => view.clone(),
        _ => return None,
    };
    let View::Shader(resource, _) = shader else {
        return None;
    };
    let texture = crate::resource::host_resource(resource as crate::object::This)?;
    crate::pool::begun_before(texture)
}

/// Whether host-rendered texture objects (`!resource::title_fills`) are queued
/// for the CPU texture pass (`VICTORY_QUEUE_HOST_TEXTURES=0` skips them).
pub(crate) fn queue_host_textures() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_QUEUE_HOST_TEXTURES").is_none_or(|v| v != "0"))
}

/// Whether subsequent table reads of a slot in the same frame re-clear it from
/// `TextureQueue` if it was rewritten since the first read (`VICTORY_TABLED_REREAD=1`).
pub(crate) fn tabled_reread() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TABLED_REREAD").is_some_and(|v| v == "1"))
}

/// Queue of title slots whose texture view waits to be brought up to date for
/// shaders that pick textures by index: contiguous 32-byte hot entries with an
/// O(1) swap-remove index and separate cold maps so scans never chase tree
/// pointers or pull 40-byte [`TextureRecheck`] metadata into cache.
#[derive(Default)]
pub(crate) struct TextureQueue {
    /// Dense hot entries (`by_slot[index] == pos` iff `entries[pos].index == index`).
    entries: Vec<QueueEntry>,
    by_slot: SlotMap<u32>,
    /// Cold recheck state; contains `index` iff `entry.flags & FLAG_CHECKED != 0`.
    checked: SlotMap<TextureRecheck>,
    /// Cold partial-upload mapped bytes (`>= 1`); contains `index` iff `entry.flags & FLAG_MAPPED != 0`.
    mapped: SlotMap<u64>,
    writes: u64,
    /// Slots held back because the card had no room for the host copy
    /// they need ([`TextureQueue::hold`]), each with the write it was
    /// held as.
    held: SlotMap<u64>,
    marks: Option<std::sync::Arc<QueueMarks>>,
}

impl TextureQueue {
    fn with_marks(marks: std::sync::Arc<QueueMarks>) -> Self {
        TextureQueue {
            marks: Some(marks),
            ..TextureQueue::default()
        }
    }

    fn sync_held(&self) {
        if let Some(marks) = &self.marks {
            marks.set_held(!self.held.is_empty());
        }
    }

    #[inline]
    fn entry(&self, index: u32) -> Option<&QueueEntry> {
        let &pos = self.by_slot.get(&index)?;
        Some(&self.entries[pos as usize])
    }

    #[inline]
    fn uploaded_before(&self, index: u32) -> bool {
        self.entry(index)
            .is_none_or(|e| e.flags & (FLAG_MAPPED | FLAG_CHECKED) != 0)
    }

    /// Inserts or overwrites `entry` (`flags == 0`) for `index` in O(1).
    fn put(&mut self, index: u32, entry: QueueEntry) {
        debug_assert_eq!(entry.index, index);
        debug_assert_eq!(entry.flags, 0);
        if let Some(&pos) = self.by_slot.get(&index) {
            let slot = &mut self.entries[pos as usize];
            let old_flags = slot.flags;
            *slot = entry;
            if old_flags & FLAG_CHECKED != 0 {
                self.checked.remove(&index);
            }
            if old_flags & FLAG_MAPPED != 0 {
                self.mapped.remove(&index);
            }
        } else {
            let pos = self.entries.len() as u32;
            self.entries.push(entry);
            self.by_slot.insert(index, pos);
        }
        if self.held.remove(&index).is_some() {
            self.sync_held();
        }
        if let Some(marks) = &self.marks {
            marks.set(index, entry.write);
            marks.note_write(entry.write);
        }
    }

    /// A texture view was written into slot `index` in `frame`, due from
    /// frame `due`. `seen`: it was not written, a draw or the pass made
    /// the host slot from a view the queue may hold already, which then
    /// stays as it is.
    fn written(&mut self, index: u32, frame: u64, due: u64, seen: bool) {
        if seen && self.by_slot.contains_key(&index) {
            return;
        }
        self.writes += 1;
        let write = self.writes;
        self.put(
            index,
            QueueEntry {
                due,
                written: frame,
                write,
                index,
                looks: 0,
                flags: 0,
            },
        );
    }

    fn remove(&mut self, index: u32) {
        self.take_out(index);
    }

    fn take_out(&mut self, index: u32) -> bool {
        let Some(pos) = self.by_slot.remove(&index) else {
            if self.held.remove(&index).is_some() {
                self.sync_held();
            }
            return false;
        };
        let removed = self.entries.swap_remove(pos as usize);
        debug_assert_eq!(removed.index, index);
        if let Some(moved) = self.entries.get(pos as usize) {
            self.by_slot.insert(moved.index, pos);
        }
        if removed.flags & FLAG_CHECKED != 0 {
            self.checked.remove(&index);
        }
        if removed.flags & FLAG_MAPPED != 0 {
            self.mapped.remove(&index);
        }
        if self.held.remove(&index).is_some() {
            self.sync_held();
        }
        if let Some(marks) = &self.marks {
            marks.set(index, 0);
        }
        true
    }

    /// Up to `max` slots due at `frame`, each with its write number, in
    /// the order to serve them:
    /// - first the ones looked at before (their memory was not mapped, or
    ///   only part of it): the look is a query, and memory that has
    ///   arrived since is what the title streamed in last;
    /// - then the others, the newest write first and the oldest next, in
    ///   turns: slot order served the low slots of a backlog of
    ///   25,000-40,000 while the textures of the shot on screen waited
    ///   (run 52: 98% of the drawn pixels had no colour texture in the
    ///   first 3D frames).
    #[cfg(test)]
    fn due(&self, frame: u64, max: usize) -> Vec<(u32, u64)> {
        let mut again: Vec<(u64, u32, u64)> = Vec::new();
        let mut fresh: Vec<(u64, u32, u64)> = Vec::new();
        for e in self.entries.iter().filter(|e| e.due <= frame) {
            let class = if e.looks > 0 || e.flags & (FLAG_MAPPED | FLAG_SOON) != 0 {
                &mut again
            } else {
                &mut fresh
            };
            class.push((e.written, e.index, e.write));
        }
        // By the number of the write, counted over the run.
        let newest_first = |a: &(u64, u32, u64), b: &(u64, u32, u64)| b.2.cmp(&a.2);
        again.sort_unstable_by(newest_first);
        fresh.sort_unstable_by(newest_first);
        let mut order: Vec<(u32, u64)> = again.iter().map(|&(_, index, write)| (index, write)).collect();
        let (mut new, mut old) = (0, fresh.len());
        while new < old && order.len() < max {
            order.push((fresh[new].1, fresh[new].2));
            new += 1;
            if new < old && order.len() < max {
                old -= 1;
                order.push((fresh[old].1, fresh[old].2));
            }
        }
        order.truncate(max);
        order
    }

    /// Position in `self.entries` if `index` is still the write the pass was handed.
    #[inline]
    fn same_pos(&self, index: u32, write: u64) -> Option<usize> {
        let &pos = self.by_slot.get(&index)?;
        (self.entries[pos as usize].write == write).then_some(pos as usize)
    }

    /// The entry of `index` if it is still the write the pass was handed.
    #[inline]
    fn same(&mut self, index: u32, write: u64) -> Option<&mut QueueEntry> {
        let pos = self.same_pos(index, write)?;
        Some(&mut self.entries[pos])
    }

    /// A new wait for memory or a recheck supersedes a space hold for the same write.
    fn reschedule(&mut self, index: u32, write: u64) -> Option<usize> {
        if self.held.get(&index) == Some(&write) {
            self.held.remove(&index);
            self.sync_held();
        }
        self.same_pos(index, write)
    }

    /// Slot `index` is up to date: out of the queue until written again.
    fn done(&mut self, index: u32, write: u64) {
        if self.same_pos(index, write).is_some() {
            self.take_out(index);
        }
    }

    /// Nothing to upload at slot `index` now: looked at again after 1, 2,
    /// 4, ... frames, at most `most`.
    fn later(&mut self, index: u32, write: u64, frame: u64, most: u64) {
        if let Some(pos) = self.reschedule(index, write) {
            let e = &mut self.entries[pos];
            e.due = frame + (1u64 << e.looks.min(16)).min(most.max(1));
            e.looks = e.looks.saturating_add(1);
        }
    }

    /// The card has no room for the host copy slot `index` needs: it is
    /// not handed out again before frame `due`, or before the card has
    /// room again ([`TextureQueue::room`]). Nothing else of it changes: it
    /// is not a slot "waiting for its memory", and when it is due it has
    /// its old place among the slots never looked at.
    fn hold(&mut self, index: u32, write: u64, due: u64) {
        if let Some(e) = self.same(index, write) {
            e.due = e.due.max(due);
            self.held.insert(index, write);
            self.sync_held();
        }
    }

    /// The card has room again at `frame`: the slots held back for lack of
    /// it are due now, as if they had never been held. Returns how many.
    fn room(&mut self, frame: u64) -> usize {
        if self.held.is_empty() {
            return 0;
        }
        let held = std::mem::take(&mut self.held);
        self.sync_held();
        let mut back = 0;
        for (index, write) in held {
            if let Some(e) = self.same(index, write) {
                e.due = e.due.min(frame);
                back += 1;
            }
        }
        back
    }

    /// Slot `index` was uploaded with `mapped` bytes of its memory there,
    /// not all of it: looked at again from frame `due`.
    fn partly(&mut self, index: u32, write: u64, due: u64, mapped: u64) {
        if let Some(pos) = self.reschedule(index, write) {
            let e = &mut self.entries[pos];
            e.due = due;
            e.looks = 0;
            e.flags |= FLAG_MAPPED;
            self.mapped.insert(index, mapped.max(1));
        }
    }

    /// Look at the texture again from frame `due`, unless its descriptor
    /// was rewritten during the pass.
    fn recheck(&mut self, index: u32, write: u64, due: u64, checked: TextureRecheck) {
        if let Some(pos) = self.reschedule(index, write) {
            let e = &mut self.entries[pos];
            let was_mapped = e.flags & FLAG_MAPPED != 0;
            let was_checked = e.flags & FLAG_CHECKED != 0;
            e.due = due;
            e.looks = 1;
            e.flags &= !FLAG_MAPPED;
            if checked.fingerprint != 0 {
                e.flags |= FLAG_CHECKED;
                self.checked.insert(index, checked);
            } else {
                e.flags &= !FLAG_CHECKED;
                if was_checked {
                    self.checked.remove(&index);
                }
            }
            if was_mapped {
                self.mapped.remove(&index);
            }
        }
    }

    /// What [`TextureQueue::recheck`] noted of slot `index`, if it is
    /// waiting for such a look.
    fn checked(&self, index: u32, write: u64) -> Option<TextureRecheck> {
        let e = self.entry(index)?;
        if e.write != write || e.flags & FLAG_CHECKED == 0 {
            return None;
        }
        self.checked.get(&index).copied()
    }

    /// The memory slot `index`'s texture lies in was mapped, unmapped or
    /// written in `frame`: the slot is looked at from frame `due` as one
    /// written now, whatever was known of it (a pass at work on it does
    /// not take it out).
    fn changed(&mut self, index: u32, frame: u64, due: u64) {
        self.writes += 1;
        let write = self.writes;
        let due = self.entry(index).map_or(due, |e| e.due.min(due));
        self.put(
            index,
            QueueEntry {
                due,
                written: frame,
                write,
                index,
                looks: 0,
                flags: 0,
            },
        );
    }

    /// [`TextureQueue::changed`] of a slot given up as streamed out whose
    /// memory came back: taken first by the next pass that has it due.
    fn changed_soon(&mut self, index: u32, frame: u64, due: u64) {
        self.changed(index, frame, due);
        if let Some(&pos) = self.by_slot.get(&index) {
            self.entries[pos as usize].flags |= FLAG_SOON;
        }
    }

    /// Bytes of slot `index`'s memory that were mapped at its last upload
    /// (0: not uploaded, or all of it was).
    fn mapped(&self, index: u32) -> u64 {
        let Some(e) = self.entry(index) else {
            return 0;
        };
        if e.flags & FLAG_MAPPED == 0 {
            return 0;
        }
        self.mapped.get(&index).copied().unwrap_or(0)
    }

    /// For the frame line: slots in the queue; of them due at `frame`;
    /// waiting for their memory (looked at, never uploaded); uploaded in
    /// part; and the frames the oldest due one has waited since its write.
    fn census(&self, frame: u64) -> [u64; 5] {
        let mut c = [self.entries.len() as u64, 0, 0, 0, 0];
        for e in &self.entries {
            if e.flags & FLAG_MAPPED != 0 {
                c[3] += 1;
            } else if e.looks > 0 {
                c[2] += 1;
            }
            if e.due <= frame {
                c[1] += 1;
                c[4] = c[4].max(frame.saturating_sub(e.written));
            }
        }
        c
    }
}

/// Whether `view` is of a texture the title may fill itself: a texture it
/// placed in memory, or a texture object.
pub(crate) fn is_texture_view(view: &View) -> bool {
    match view {
        View::Placed(false, resource, _) => resource[0] != 1,
        View::Shader(r, _) => crate::resource::buffer_bytes(*r as crate::object::This).is_none(),
        _ => false,
    }
}

/// Validated element range for a dynamic raw SRV/UAV (`raw_view_clamp`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RawRange {
    first: u64,
    elements: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cut {
    /// Start offset is at or past the host buffer's end.
    Past,
    /// Requested byte length extended past the host buffer's end and was clamped.
    Length,
    /// Requested byte length was under a dword (floored to 1 element).
    Short,
    /// Start offset is not 16-byte aligned as required for a raw view.
    Unaligned,
}

fn raw_range(size: u64, offset: u64, len: u64) -> (Option<RawRange>, Option<Cut>) {
    let words = size / 4;
    if !offset.is_multiple_of(16) {
        return (None, Some(Cut::Unaligned));
    }
    let asked = offset / 4;
    if asked >= words {
        return (None, Some(Cut::Past));
    }
    let avail = words - asked;
    let want = (len / 4).max(1);
    let elements = want.min(avail).min(u64::from(u32::MAX));
    let cut = if elements < want {
        Some(Cut::Length)
    } else if len < 4 {
        Some(Cut::Short)
    } else {
        None
    };
    (Some(RawRange { first: asked, elements: elements as u32 }), cut)
}

// Since launch, in Cut order: past the end, shortened, sub-dword, unaligned.
static RAW_SRV_CUTS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];
static RAW_UAV_CUTS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

#[allow(dead_code)]
pub(crate) fn raw_view_counts() -> [[u64; 4]; 2] {
    [&RAW_SRV_CUTS, &RAW_UAV_CUTS].map(|cuts| cuts.each_ref().map(|n| n.load(std::sync::atomic::Ordering::Relaxed)))
}

fn raw_view_range(
    buffer: &ID3D12Resource,
    buffer_width: Option<u64>,
    offset: u64,
    len: u64,
    counts: &[std::sync::atomic::AtomicU64; 4],
) -> Option<RawRange> {
    if !raw_view_clamp() {
        return Some(RawRange {
            first: offset / 4,
            elements: (len / 4).clamp(1, u64::from(u32::MAX)) as u32,
        });
    }
    let size = buffer_width.unwrap_or_else(|| {
        // SAFETY: buffer is a live resource.
        unsafe { buffer.GetDesc() }.Width
    });
    let (range, cut) = raw_range(size, offset, len);
    if let Some(cut) = cut {
        counts[cut as usize].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    range
}

/// Buffer views left null because the host would refuse them
/// ([`buffer_view_ok`]), since the start.
pub(crate) static REFUSED_VIEWS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Whether the host device is gone, and why (the first time it is asked
/// after that): for passes that make many views, to name the one that did
/// it.
pub(crate) fn device_removed() -> Option<String> {
    let host = host()?;
    // SAFETY: a plain query.
    let reason = unsafe { host.device.GetDeviceRemovedReason() };
    reason.err().map(|e| e.to_string())
}

/// Writes of title view-heap slots with a placed texture view and with a
/// view of a texture object, since the start (diagnostic counts).
pub(crate) static PLACED_TEXTURE_SLOTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub(crate) static OBJECT_TEXTURE_SLOTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Bytes per element and typed integer format bits of a buffer view, decoded
/// in a single pass over the view descriptor; `(None, 0)` if not a buffer view.
fn view_stride_and_kind(view: &View) -> (Option<u32>, u32) {
    use victory_shader::emit::{VIEW_INTEGER, VIEW_SIGNED};
    let Some((stride, raw, format)) = view_elements(view) else {
        return (None, 0);
    };
    let bytes = if stride > 0 {
        stride
    } else if raw {
        1
    } else {
        crate::resource::element(format).map_or(0, |(bytes, _)| bytes as u32)
    };
    let kind = if stride == 0 && !raw {
        match format {
            3 | 7 | 12 | 17 | 25 | 30 | 36 | 42 | 50 | 57 | 62 => VIEW_INTEGER,
            4 | 8 | 14 | 18 | 32 | 38 | 43 | 52 | 59 | 64 => VIEW_INTEGER | VIEW_SIGNED,
            _ => 0,
        }
    } else {
        0
    };
    (Some(bytes), kind)
}

/// Packed [`victory_shader::emit::SLOT_STRIDES`] word for `view`.
fn view_stride_word(view: &View) -> u32 {
    let (stride, kind) = view_stride_and_kind(view);
    stride.unwrap_or(0) | kind
}

#[cfg(test)]
fn view_stride(view: &View) -> Option<u32> {
    view_stride_and_kind(view).0
}

#[cfg(test)]
fn view_kind(view: &View) -> u32 {
    view_stride_and_kind(view).1
}

/// A buffer view's structure stride, whether it is raw, and its format;
/// `None` if `view` is not a buffer view.
fn view_elements(view: &View) -> Option<(u32, bool, u32)> {
    const BUFFER: u32 = 1;
    let (words, unordered): (&[u32; 10], bool) = match view {
        View::Shader(_, Some(d)) if d[1] == BUFFER => (d, false),
        View::Unordered(_, _, Some(d)) if d[1] == BUFFER => (d, true),
        View::Placed(unordered, resource, d) if resource[0] == BUFFER => {
            (d[..10].try_into().ok()?, *unordered)
        }
        _ => return None,
    };
    // SAFETY: buffer views' union members.
    Some(unsafe {
        if unordered {
            let d = uav_desc(words);
            let b = d.Anonymous.Buffer;
            (b.StructureByteStride, b.Flags.0 & D3D12_BUFFER_UAV_FLAG_RAW.0 != 0, d.Format.0 as u32)
        } else {
            let d = srv_desc(words);
            let b = d.Anonymous.Buffer;
            (b.StructureByteStride, b.Flags.0 & D3D12_BUFFER_SRV_FLAG_RAW.0 != 0, d.Format.0 as u32)
        }
    })
}

/// Whether a buffer view that begins `offset` bytes into its host copy begins
/// where no host view can: raw views begin on 16 bytes, others on a multiple
/// of their elements (`stride` of a structured one, which is made raw where it
/// can be, `element` of a typed one). The console's begin on any dword, and
/// the title puts parameter blocks at ring positions: a raw view of 128 bytes
/// at 8 (the colour table bakes'), structured ones of elements that are no
/// divisor of their place (the culling's 456-byte constants). Such a view gets
/// a copy of its own bytes ([`crate::shadow::exact`]). (A typed view of
/// 12-byte elements at a multiple of 16 that is none of 12 is one of them: it
/// was passed over, and stayed null.)
fn off_elements(offset: u64, stride: u32, raw: bool, element: u64) -> bool {
    if raw {
        !offset.is_multiple_of(16)
    } else if stride > 0 {
        !offset.is_multiple_of(16) && !offset.is_multiple_of(u64::from(stride))
    } else {
        element > 0 && !offset.is_multiple_of(element)
    }
}

/// Whether `view` has a raw twin when its host slot is made ([`raw_twins`]):
/// a buffer view or a constant buffer's.
fn twinned(view: &View) -> bool {
    matches!(view, View::Constant(..)) || view_elements(view).is_some()
}

/// Whether views off their copy's elements get a copy of their own bytes. On by
/// default; `VICTORY_VIEW_BYTES=0` leaves them null, as before.
fn view_bytes() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_VIEW_BYTES").is_none_or(|v| v != "0"))
}

/// The copy the buffer view of `[start, start + len)` is made on: `shadow`, the one
/// its buffer has, or one of the view's own bytes ([`off_elements`]).
fn view_home(
    shadow: std::sync::Arc<crate::shadow::Shadow>,
    start: u64,
    len: u64,
    (stride, raw, format): (u32, bool, u32),
) -> std::sync::Arc<crate::shadow::Shadow> {
    let Some(offset) = shadow.offset_in(start).map(|_| shadow.offset(start)) else {
        return shadow;
    };
    if !view_bytes() {
        return shadow;
    }
    let element = crate::resource::element(format).map_or(0, |(bytes, _)| bytes);
    if !off_elements(offset, stride, raw, element) {
        return shadow;
    }
    crate::shadow::exact(start, len).unwrap_or(shadow)
}

/// For device-removed reports: what the slots of the title's view heap that
/// the words of user data may name hold now ([`crate::host::indirects`]).
#[cfg(feature = "diagnostics")]
pub(crate) fn describe_slots(words: &[u32]) -> Vec<(usize, u32, String)> {
    super::with_view_heap(|host| {
        crate::host::indirects::slots(words, host.count, 6)
            .into_iter()
            .take(24)
            .map(|(word, slot)| (word, slot, host.describe_slot(slot).unwrap_or_default()))
            .collect()
    })
    .unwrap_or_default()
}

/// For `crate::book`: the bytes of up to `n` descriptors of the view heap from
/// slot `at` on (from the first twin on, where `at` lies before it and past
/// the others), as the card's heap has them: the first slot, the bytes, and
/// the slot behind the last one worth reading.
#[cfg(feature = "diagnostics")]
pub(crate) fn shown_bytes(at: u32, n: u32) -> Option<(u32, Vec<u8>, u32)> {
    super::with_view_heap(|host| {
        let own = host.count + host.dynamic;
        let end = if host.raw == 0 { own } else { host.raw + own };
        let at = if at >= own && at < host.raw { host.raw } else { at };
        let stop = if at < own { own } else { end };
        let n = n.min(stop.saturating_sub(at));
        if n == 0 || host.step != 32 {
            return None;
        }
        let mut bytes = vec![0u8; n as usize * 32];
        crate::host::read_into(host.cpu(at).ptr as *const u8, &mut bytes).then_some((at, bytes, end))
    })?
}

/// For `crate::book`: what our books say of a slot of the view heap.
#[cfg(feature = "diagnostics")]
pub(crate) fn slot_story(slot: u32) -> String {
    use std::sync::atomic::Ordering::Relaxed;
    use windows::core::Interface;
    super::with_view_heap(|host| {
        let (index, twin) = if host.raw != 0 && slot >= host.raw { (slot - host.raw, true) } else { (slot, false) };
        let mut text = if index < host.count {
            format!("title slot {index}, made from {}", host.describe_slot(index).unwrap_or_default())
        } else {
            let taken = host.next.lock().unwrap_or_else(|e| e.into_inner()).1.get((index - host.count) as usize).copied();
            format!("dynamic slot {} (taken {taken:?})", index - host.count)
        };
        if twin {
            let made = host.twins.get(index as usize).map(|t| t.load(Relaxed));
            text.push_str(&format!(", its raw twin (made {made:?})"));
        }
        if let Some(at) = host.written.get(slot as usize) {
            text.push_str(&format!(", written last at {:.1} s", f64::from(at.load(Relaxed)) / 1e3));
        }
        let before = BEFORE.lock().unwrap_or_else(|e| e.into_inner()).get(&index).copied();
        if let Some((was, at, (started, finished), by)) = before {
            let what = match view_at(was as u32, (was >> 32) as u32) {
                _ if was == 0 => "nothing (or the neutral texture)".into(),
                None => "a view that is gone".into(),
                Some(view) => format!("{view:?}").chars().take(160).collect::<String>(),
            };
            text.push_str(&format!(
                ", changed ({by}) at {:.3} s with submissions {started} begun and {finished} finished, showed before: {what}",
                at as f64 / 1e3
            ));
        }
        let kept = host.kept_in(index);
        match kept {
            None => text.push_str(", holds nothing"),
            Some(resource) => {
                // SAFETY: a resource the slot holds.
                let d = unsafe { resource.GetDesc() };
                let gpu = if d.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER {
                    // SAFETY: as above.
                    unsafe { resource.GetGPUVirtualAddress() }
                } else {
                    0
                };
                text.push_str(&format!(
                    ", holds {:#x}: dimension {} {}x{}x{} levels {} f{} at {gpu:#x}, {} references",
                    resource.as_raw() as usize,
                    d.Dimension.0,
                    d.Width,
                    d.Height,
                    d.DepthOrArraySize,
                    d.MipLevels,
                    d.Format.0,
                    crate::host::references(&resource)
                ));
            }
        }
        text
    })
    .unwrap_or_default()
}

/// Host heaps' GPU ranges (start, bytes, bytes per slot, sampler), for
/// device-removed reports: a shader indexing a heap past its end faults.
static GPU_RANGES: Mutex<Vec<(u64, u64, u64, bool)>> = Mutex::new(Vec::new());

/// For device-removed reports: where host GPU address `va` lies against
/// the host descriptor heaps.
pub(crate) fn near_heaps(va: u64) -> String {
    let ranges = GPU_RANGES.lock().unwrap_or_else(|e| e.into_inner());
    let mut text = String::new();
    for &(start, bytes, step, sampler) in ranges.iter() {
        let kind = if sampler { "sampler" } else { "view" };
        let place = if va < start {
            format!("{:#x} below", start - va)
        } else if va < start + bytes {
            format!("inside, slot {}", (va - start) / step)
        } else {
            format!("{:#x} past its end (slot {})", va - start - bytes, (va - start) / step)
        };
        text.push_str(&format!("; {kind} heap {start:#x}+{bytes:#x}: {place}"));
    }
    text
}

/// The host's limit for shader-visible view heaps on resource binding
/// tiers 1 and 2; tier 3 hardware may take more.
const PORTABLE_VIEWS: u32 = 1_000_000;

/// The size of every host view heap on a host that takes more than
/// [`PORTABLE_VIEWS`] (AMD): the title's heap (a little over 1,000,000
/// views in the retail game) plus [`DYNAMIC`] fits with room to spare, and
/// the last slot is the null slot every view index at or past it reads.
const UNCAPPED_VIEWS: u32 = 1 << 21;

/// Where the raw twins of the title's slots start in a heap that has them
/// ([`raw_twins`]): past every slot a title's heap and the dynamic ones take.
const RAW_TWINS: u32 = 1 << 21;

/// Whether view heaps keep a raw twin of every buffer view of the title's
/// slots, which shaders read that pick buffers by an index they compute
/// (`victory_shader::emit::raw_views` says why; `VICTORY_RAW_VIEWS=0`: they
/// read the title's slots themselves, as before). Needs a host that takes
/// heaps of 2^22 views.
fn raw_twins() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_RAW_VIEWS").is_none_or(|v| v != "0"))
}

/// Picks, once, the null slot at the end of every host view heap and tells
/// the translator now (`set_view_heap_limit`) instead of when the title's
/// heap is made: a shader keeps the limit it was translated with, and the
/// title makes 25 pipelines (their shaders translated at once) before it
/// makes its view heap. Called before a shader is translated and before a
/// view heap is made.
///
/// Every host clamps. A host that caps view heaps at [`PORTABLE_VIEWS`]
/// (NVIDIA) hung on a view index past the heap; one that does not (AMD
/// RDNA3, RX 7900 XT) took a page fault and removed the device on entering
/// the world: a compute program read view slot 16,777,088 (0xffff80) of a
/// heap of 1,507,328, past its end. Unclamped, that index is undefined on
/// any host.
pub(crate) fn probe_view_limit() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let Some(host) = host() else { return };
        let fits = |count: u32| {
            // SAFETY: plain heap creation; the heap is released at once.
            let made: windows::core::Result<ID3D12DescriptorHeap> = unsafe {
                host.device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                        NumDescriptors: count,
                        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                        NodeMask: 0,
                    })
            };
            made.is_ok()
        };
        let twins = raw_twins() && fits(2 * RAW_TWINS);
        if twins {
            victory_shader::emit::set_raw_views(RAW_TWINS);
        }
        // (The twins lie past the null slot.)
        let views = if twins {
            RAW_TWINS
        } else if fits(UNCAPPED_VIEWS) {
            UNCAPPED_VIEWS
        } else {
            PORTABLE_VIEWS
        };
        tracing::info!(
            views,
            raw_twins = twins,
            "host view heaps hold {views} views; view indices are clamped to the null slot at the end from the first shader on"
        );
        victory_shader::emit::set_view_heap_limit(views - 1);
    });
}

/// Slots past the title's in a view heap, for tables a draw needs made
/// afresh (constant buffers copied per draw). A list holds the slots it
/// took until it is reset (its submissions have run) or released.
/// 2^16 ran out in the world ("no free dynamic descriptor slots", run 11;
/// upstream PR #336 takes 2^18). On a host heap capped at 1,000,000 views
/// (NVIDIA) these come out of the title's slots, whose highest seen is
/// about 720,000: 2^17 left 868,000 of them, and ran out in the opening
/// cutscene (a frame asks for up to 16,000 tables while the frame before
/// still holds its own; a draw refused its table read slots never made
/// for it, and the card stopped within frames). 2^18 leaves 737,000; a
/// table past them is made afresh in these slots like any other.
pub(crate) const DYNAMIC: u32 = 1 << 18;

/// Cap on dynamic slots when the host caps shader-visible view heaps at
/// [`PORTABLE_VIEWS`] (`1_000_000`, e.g. NVIDIA where `null == 999_999`):
/// `524_288`, leaving at least `475_711` title descriptor slots and ensuring
/// `null - extra` can never underflow.
const PORTABLE_DYNAMIC_CAP: u32 = DYNAMIC << 1;

/// Default dynamic slots on a [`PORTABLE_VIEWS`]-capped host heap without
/// `VICTORY_DYNAMIC_SLOTS`: `393_216`, leaving the title `606_783`.
const PORTABLE_DYNAMIC_DEFAULT: u32 = DYNAMIC + (DYNAMIC >> 1);

fn dynamic_slots_override() -> Option<u32> {
    static OVERRIDE: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
    *OVERRIDE.get_or_init(|| {
        std::env::var("VICTORY_DYNAMIC_SLOTS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
    })
}

/// Pure dynamic-slot sizing for a heap of `count` title slots whose null
/// sentinel is `null` (`0`: unprobed) and optional explicit
/// `VICTORY_DYNAMIC_SLOTS` override (`requested`).
///
/// Returns `(extra, clamped_override)` where `clamped_override` is true if an
/// explicit override exceeded the safe cap within [`PORTABLE_VIEWS`].
fn dynamic_slots_for(count: u32, null: u32, requested: Option<u32>) -> (u32, bool) {
    if null == 0 {
        let extra = requested.map_or(DYNAMIC, |req| req.clamp(DYNAMIC, DYNAMIC << 2));
        return (extra, false);
    }
    if null < PORTABLE_VIEWS {
        // On NVIDIA (`probe_view_limit` -> `PORTABLE_VIEWS = 1_000_000`),
        // `null == PORTABLE_VIEWS - 1 == 999_999 < PORTABLE_VIEWS`. Honoring
        // explicit `VICTORY_DYNAMIC_SLOTS` within `PORTABLE_DYNAMIC_CAP`
        // avoids hard-capping dynamic slots at 262,144.
        let ceiling = PORTABLE_DYNAMIC_CAP.min(null.saturating_sub(1));
        let floor = DYNAMIC.min(ceiling);
        return match requested {
            Some(req) => (req.clamp(floor, ceiling), req > ceiling),
            None => {
                // Never shrink title slots below `count` without an override,
                // while granting unused headroom up to `ceiling` (even count).
                let spare = (null.saturating_sub(count) & !1).min(ceiling);
                (spare.max(PORTABLE_DYNAMIC_DEFAULT.min(ceiling)).max(floor), false)
            }
        };
    }
    let most = requested.unwrap_or(DYNAMIC << 2);
    let ceiling = null.saturating_sub(1);
    let extra = null.saturating_sub(count).min(most).max(DYNAMIC).min(ceiling);
    (extra, false)
}

/// [`DYNAMIC`] for a heap of `count` title slots whose null slot is `null`
/// (0: none): up to four times as many on uncapped hosts, and up to
/// [`PORTABLE_DYNAMIC_CAP`] on [`PORTABLE_VIEWS`]-capped hosts when requested
/// via `VICTORY_DYNAMIC_SLOTS` or when `count` leaves headroom.
fn dynamic_slots(count: u32, null: u32, requested: Option<u32>) -> u32 {
    let (extra, clamped) = dynamic_slots_for(count, null, requested);
    if clamped {
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            tracing::warn!(
                requested = requested.unwrap_or(0),
                capped = extra,
                null,
                "VICTORY_DYNAMIC_SLOTS capped within PORTABLE_VIEWS to preserve title descriptor slots"
            );
        });
    }
    extra
}

/// `VICTORY_VIEW_SPLIT_ADAPTIVE=1` (off): on a host view heap capped below
/// the title's heap, the line between the title's slots and the per-draw
/// tables' follows the title.
fn view_split_adaptive() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_VIEW_SPLIT_ADAPTIVE").is_some_and(|v| v == "1"))
}

/// Slots held back past the title's high mark ([`view_split_adaptive`]):
/// `VICTORY_VIEW_SPLIT_MARGIN`, 16,384 by default.
fn view_split_margin() -> u32 {
    static MARGIN: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *MARGIN.get_or_init(|| {
        std::env::var("VICTORY_VIEW_SPLIT_MARGIN")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(1 << 14)
    })
}

/// Since the start: adaptive-split rises, free slots held back at once,
/// released table slots kept for the title, title views deferred while a
/// table held their slot, and those mirrored when it came free.
pub(crate) static SPLIT_STATS: [std::sync::atomic::AtomicU64; 5] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 5];

/// The title's side of an adaptive split ([`view_split_adaptive`]).
struct Split {
    high: std::sync::atomic::AtomicU32,
    deferred: Vec<std::sync::atomic::AtomicBool>,
    outstanding: std::sync::atomic::AtomicU32,
    handles: Mutex<std::collections::HashMap<u32, u64>>,
}

impl Split {
    fn new(dynamic: u32) -> Split {
        Split {
            high: std::sync::atomic::AtomicU32::new(0),
            deferred: (0..dynamic).map(|_| std::sync::atomic::AtomicBool::new(false)).collect(),
            outstanding: std::sync::atomic::AtomicU32::new(0),
            handles: Mutex::default(),
        }
    }

    fn hold_back(&self, bits: &mut [u64], len: usize, floor: usize, new_floor: usize) -> u32 {
        use std::sync::atomic::Ordering::Relaxed;
        let mut taken = 0;
        for i in floor..new_floor.min(len) {
            if bitmap_taken(bits, len, i) {
                if !self.deferred[i].swap(true, std::sync::atomic::Ordering::AcqRel) {
                    self.outstanding.fetch_add(1, Relaxed);
                }
            } else {
                bitmap_set(bits, i, 1);
                taken += 1;
            }
        }
        taken
    }

    fn defer(&self, i: usize, index: u32, handle: u64) -> bool {
        let mut held = self.handles.lock().unwrap_or_else(|e| e.into_inner());
        if self.deferred.get(i).is_some_and(|d| d.load(std::sync::atomic::Ordering::Acquire)) {
            held.insert(index, handle);
            return true;
        }
        false
    }

    fn take_handles(&self, base: u32, released: &[usize]) -> Vec<(u32, u64)> {
        let mut held = self.handles.lock().unwrap_or_else(|e| e.into_inner());
        released
            .iter()
            .filter_map(|&i| held.remove(&(base + i as u32)).map(|h| (base + i as u32, h)))
            .collect()
    }

    fn keep_released(&self, bits: &mut [u64], start: usize, end: usize, out: &mut Vec<usize>) -> u32 {
        use std::sync::atomic::Ordering::Relaxed;
        if self.outstanding.load(Relaxed) == 0 {
            return 0;
        }
        let mut kept = 0;
        for i in start..end.min(self.deferred.len()) {
            if self.deferred[i].swap(false, std::sync::atomic::Ordering::AcqRel) {
                self.outstanding.fetch_sub(1, Relaxed);
                bitmap_set(bits, i, 1);
                out.push(i);
                kept += 1;
            }
        }
        kept
    }
}

impl HostHeap {
    pub(crate) fn new(sampler: bool, count: u32) -> Option<Self> {
        Self::new_with(sampler, count, None, dynamic_slots_override())
    }

    fn new_with(
        sampler: bool,
        count: u32,
        null_override: Option<u32>,
        requested_dynamic: Option<u32>,
    ) -> Option<Self> {
        let host = host()?;
        let kind = if sampler {
            D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER
        } else {
            D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV
        };
        let make = |count: u32| -> windows::core::Result<ID3D12DescriptorHeap> {
            // SAFETY: plain heap creation.
            unsafe {
                host.device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: kind,
                        NumDescriptors: count,
                        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                        NodeMask: 0,
                    })
            }
        };
        // A view heap ends at the null slot shaders clamp view indices to
        // (`probe_view_limit`), whatever the title's own count: the title's
        // slots, then the dynamic ones, then null up to and with that slot.
        if !sampler && null_override.is_none() {
            probe_view_limit();
        }
        let null = if sampler {
            0
        } else {
            null_override.unwrap_or_else(victory_shader::emit::view_heap_limit)
        };
        let raw = if sampler || null_override.is_some() {
            0
        } else {
            victory_shader::emit::raw_views()
        };
        let extra = if sampler {
            0
        } else {
            dynamic_slots(count, null, requested_dynamic)
        };
        let (heap, count, size) = if null == 0 {
            match make(count + extra) {
                Ok(heap) => (heap, count, count + extra),
                Err(e) => {
                    tracing::warn!(error = %e, count, sampler, "no host descriptor heap");
                    return None;
                }
            }
        } else {
            let size = if raw == 0 { null + 1 } else { 2 * raw };
            let fitted = if count + extra <= null {
                count
            } else {
                // shortcut: descriptors past the host's limit are left out; a title that reaches
                // them needs remapping. They read the null slot instead.
                tracing::warn!(count, "host view heap capped at {size}; views past it read a null slot");
                null - extra
            };
            match make(size) {
                Ok(heap) => (heap, fitted, size),
                Err(e) => {
                    tracing::warn!(error = %e, count, size, "no host view heap");
                    return None;
                }
            }
        };
        // SAFETY: a live heap.
        let (cpu, step) = unsafe {
            (
                heap.GetCPUDescriptorHandleForHeapStart().ptr,
                host.device.GetDescriptorHandleIncrementSize(kind),
            )
        };
        tracing::debug!(count, sampler, "host descriptor heap");
        // SAFETY: a live shader-visible heap.
        let gpu = unsafe { heap.GetGPUDescriptorHandleForHeapStart().ptr };
        GPU_RANGES.lock().unwrap_or_else(|e| e.into_inner()).push((
            gpu,
            u64::from(size) * u64::from(step),
            u64::from(step),
            sampler,
        ));
        let strides = (!sampler)
            .then(|| {
                let bytes = u64::from(victory_shader::emit::SLOT_STRIDES_COUNT) * 4;
                CardTable::new(host, bytes, "element strides by view heap slot")
            })
            .flatten();
        let addresses = (!sampler)
            .then(|| {
                // Header (entry 0: slot count), one 64-bit guest address per slot at `slot + 1`,
                // and a zero sentinel at `count + 1` (`victory_shader::emit::SLOT_VIEW_ADDRESSES`).
                let max_slots = victory_shader::emit::SLOT_STRIDES_COUNT;
                let bytes = (u64::from(max_slots) + 2) * 8;
                let table = CardTable::new(host, bytes, "title view addresses by view heap slot")?;
                let header = count.saturating_add(extra).min(max_slots);
                table.write_u64(0, u64::from(header));
                Some(table)
            })
            .flatten();
        // With an adaptive split the title's slots may reach into the dynamic
        // ones: the per-slot books cover both.
        let adaptive = !sampler && null != 0 && view_split_adaptive() && extra > 0;
        let room = if adaptive { count + extra } else { count };
        let queue_marks = std::sync::Arc::new(QueueMarks::new(if sampler { 0 } else { room as usize }));
        let h = HostHeap {
            id: NEXT_HEAP_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            buffer_sweep: Mutex::default(),
            buffer_frame: std::sync::atomic::AtomicU64::new(u64::MAX),
            heap,
            cpu,
            gpu,
            step,
            count,
            dynamic: extra,
            sampler,
            raw,
            twins: (0..if raw == 0 { 0 } else { count + extra }).map(|_| std::sync::atomic::AtomicBool::new(false)).collect(),
            #[cfg(feature = "diagnostics")]
            written: (0..if sampler || !crate::book::on() { 0 } else { size })
                .map(|_| std::sync::atomic::AtomicU32::new(0))
                .collect(),
            made: Made::new(room as usize),
            quick: (0..room).map(|_| std::sync::atomic::AtomicU64::new(0)).collect(),
            copied: Mutex::new(Vec::new()),
            waiting: Mutex::default(),
            away: Mutex::default(),
            gone_slots: Mutex::default(),
            kept: (0..count + extra).map(|_| Mutex::new(None)).collect(),
            kept_raw: (0..count + extra).map(|_| std::sync::atomic::AtomicUsize::new(0)).collect(),
            next: Mutex::new((0, vec![0u64; (extra as usize).div_ceil(64)])),
            split: adaptive.then(|| Split::new(extra)),
            mirrored: std::sync::atomic::AtomicU32::new(count),
            free: std::sync::atomic::AtomicU32::new(extra),
            too_long: std::sync::atomic::AtomicU32::new(u32::MAX),
            strides,
            addresses,
            slot_kinds: (0..if sampler { 0 } else { room as usize })
                .map(|_| std::sync::atomic::AtomicU8::new(0))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
            // Every slot starts as the default null 2D SRV (`fill_null`).
            null_kind: (0..if sampler { 0 } else { room as usize })
                .map(|_| std::sync::atomic::AtomicU8::new(NULL_KIND_DEFAULT_SRV))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
            buffers: Slots::new(room as usize),
            changed: Slots::new(room as usize),
            textures: Mutex::new(TextureQueue::with_marks(queue_marks.clone())),
            queue_marks,
            tabled: (0..if sampler { 0 } else { room })
                .map(|_| std::sync::atomic::AtomicU32::new(0))
                .collect(),
            placed: {
                let spans = std::sync::Arc::<Mutex<Spans>>::default();
                if !sampler {
                    PLACED_SPANS
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(std::sync::Arc::downgrade(&spans));
                }
                spans
            },
        };
        // A slot never written is undefined: shaders reading one (a slot
        // the title wrote in a way we do not know, or a table entry no
        // used-resource entry names) read a wild address. Every slot starts
        // null instead.
        let started = std::time::Instant::now();
        if let Err(e) = h.fill_null(kind, size) {
            tracing::warn!(error = %e, "host descriptor heap not made null");
        }
        tracing::debug!(ms = started.elapsed().as_millis(), "host descriptor heap made null");
        // The loop report's buffer (diagnostics, `VICTORY_LOOP_REPORT`): the
        // slot before the null one, the same in every heap, which shaders
        // store through (`victory_shader::emit::loop_report_slot`). Reserved
        // from the dynamic allocator when it falls in the dynamic range; the
        // null filler past the dynamic slots is no one's to take. (With
        // `VICTORY_VIEW_SPLIT_ADAPTIVE=1` the title's mirror may still reach
        // a reserved last dynamic slot: a diagnostics-only combination.)
        #[cfg(feature = "diagnostics")]
        if !sampler && null != 0 && victory_shader::emit::loop_report() {
            let slot = null - 1;
            if slot >= h.count {
                if slot < h.count + h.dynamic {
                    let at = (slot - h.count) as usize;
                    let mut guard = h.next.lock().unwrap_or_else(|e| e.into_inner());
                    bitmap_set(&mut guard.1, at, 1);
                    h.free.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                }
                crate::loopreport::show(&h, slot);
            } else {
                tracing::warn!(slot, "loop report: its slot is a title slot in this heap; not shown");
            }
        }
        Some(h)
    }

    /// Makes the first `total` slots null: one null slot in a CPU-side heap,
    /// doubled by copies to a block, the block copied over the heap.
    fn fill_null(&self, kind: D3D12_DESCRIPTOR_HEAP_TYPE, total: u32) -> windows::core::Result<()> {
        const BLOCK: u32 = 1 << 16;
        let Some(host) = host() else { return Ok(()) };
        // SAFETY: plain heap creation and copies inside live heaps.
        unsafe {
            let block: ID3D12DescriptorHeap =
                host.device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: kind,
                    NumDescriptors: BLOCK,
                    ..Default::default()
                })?;
            let start = block.GetCPUDescriptorHandleForHeapStart();
            let at = |i: u32| D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: start.ptr + (i * self.step) as usize,
            };
            // (The twins are null buffer views.)
            let ends = if self.raw == 0 { [total, total] } else { [self.raw.min(total), total] };
            let mut done = 0;
            for (twin, end) in ends.into_iter().enumerate() {
                if done == end {
                    continue;
                }
                if self.sampler {
                    null_sampler(start);
                } else if twin == 1 {
                    null_buffer_view(start);
                } else {
                    null_view(start);
                }
                let mut filled = 1;
                while filled < BLOCK {
                    let n = filled.min(BLOCK - filled);
                    host.device.CopyDescriptorsSimple(n, at(filled), start, kind);
                    filled += n;
                }
                while done < end {
                    let n = BLOCK.min(end - done);
                    host.device.CopyDescriptorsSimple(n, self.cpu(done), start, kind);
                    done += n;
                }
            }
        }
        Ok(())
    }

    /// A plain point sampler at slot `index`, for sampler slots without a
    /// view.
    fn null_sampler(&self, index: u32) {
        if let (Some(nulls), Some(host)) = (null_descriptors(), host()) {
            #[cfg(feature = "diagnostics")]
            if let Some(written) = self.written.get(index as usize) {
                written.store(crate::host::coarse_ms() as u32, std::sync::atomic::Ordering::Relaxed);
            }
            // SAFETY: destination is a live sampler-heap slot; source is our static CPU-only null sampler.
            unsafe {
                host.device.CopyDescriptorsSimple(
                    1,
                    self.cpu(index),
                    nulls.sampler,
                    D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER,
                );
            }
            return;
        }
        null_sampler(self.at(index));
        self.put(index);
    }
}

/// Pre-created CPU-only null descriptors copied directly into shader-visible
/// heaps with a single `CopyDescriptorsSimple` (or batched `CopyDescriptors`)
/// instead of calling `CreateShaderResourceView(None, ...)` + copy every time.
/// Holds [`NULL_RUN`] contiguous `view` nulls so consecutive empty slots in a
/// descriptor table coalesce into one `CopyDescriptors` source range.
const NULL_RUN: usize = 16;

struct NullDescriptors {
    view: D3D12_CPU_DESCRIPTOR_HANDLE,
    buffer: D3D12_CPU_DESCRIPTOR_HANDLE,
    sampler: D3D12_CPU_DESCRIPTOR_HANDLE,
    step: usize,
    _view_heap: ID3D12DescriptorHeap,
    _sampler_heap: ID3D12DescriptorHeap,
}

// SAFETY: CPU-only heaps written once during `OnceLock` initialization and
// read concurrently via `CopyDescriptors*` thereafter.
unsafe impl Send for NullDescriptors {}
// SAFETY: as above.
unsafe impl Sync for NullDescriptors {}

fn null_descriptors() -> Option<&'static NullDescriptors> {
    static NULLS: std::sync::OnceLock<Option<NullDescriptors>> = std::sync::OnceLock::new();
    NULLS
        .get_or_init(|| {
            let host = host()?;
            // SAFETY: plain CPU-only descriptor heap creation and one-time initialization.
            unsafe {
                let view_heap: ID3D12DescriptorHeap = host
                    .device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                        NumDescriptors: (NULL_RUN + 1) as u32,
                        ..Default::default()
                    })
                    .ok()?;
                let sampler_heap: ID3D12DescriptorHeap = host
                    .device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER,
                        NumDescriptors: 1,
                        ..Default::default()
                    })
                    .ok()?;
                let step = host
                    .device
                    .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
                    as usize;
                let view = view_heap.GetCPUDescriptorHandleForHeapStart();
                null_view(view);
                for k in 1..NULL_RUN {
                    host.device.CopyDescriptorsSimple(
                        1,
                        D3D12_CPU_DESCRIPTOR_HANDLE { ptr: view.ptr + k * step },
                        view,
                        D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    );
                }
                let buffer = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: view.ptr + NULL_RUN * step };
                let sampler = sampler_heap.GetCPUDescriptorHandleForHeapStart();
                null_buffer_view(buffer);
                null_sampler(sampler);
                Some(NullDescriptors {
                    view,
                    buffer,
                    sampler,
                    step,
                    _view_heap: view_heap,
                    _sampler_heap: sampler_heap,
                })
            }
        })
        .as_ref()
}

fn copy_null_buffer_view(at: D3D12_CPU_DESCRIPTOR_HANDLE) {
    if let (Some(nulls), Some(host)) = (null_descriptors(), host()) {
        // SAFETY: destination is a live view-heap slot; source is our static CPU-only null buffer view.
        unsafe {
            host.device.CopyDescriptorsSimple(
                1,
                at,
                nulls.buffer,
                D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            );
        }
        return;
    }
    null_buffer_view(at);
}

/// A plain point sampler at `at`.
fn null_sampler(at: D3D12_CPU_DESCRIPTOR_HANDLE) {
    let Some(host) = host() else { return };
    let desc = D3D12_SAMPLER_DESC {
        Filter: D3D12_FILTER_MIN_MAG_MIP_POINT,
        AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        MaxAnisotropy: 1,
        ComparisonFunc: D3D12_COMPARISON_FUNC_NEVER,
        ..Default::default()
    };
    // SAFETY: a slot of a sampler heap of ours.
    unsafe { host.device.CreateSampler(&desc, at) };
}

fn bitmap_taken(bits: &[u64], len: usize, i: usize) -> bool {
    i >= len || (bits[i >> 6] & (1u64 << (i & 63))) != 0
}

fn bitmap_set(bits: &mut [u64], first: usize, n: usize) {
    let mut at = first;
    let mut left = n;
    while left > 0 {
        let w = at >> 6;
        let off = at & 63;
        let take = left.min(64 - off);
        let mask = if take == 64 { u64::MAX } else { ((1u64 << take) - 1) << off };
        bits[w] |= mask;
        at += take;
        left -= take;
    }
}

fn bitmap_clear(bits: &mut [u64], first: usize, n: usize) -> u32 {
    let mut at = first;
    let mut left = n;
    let mut cleared = 0u32;
    while left > 0 {
        let w = at >> 6;
        let off = at & 63;
        let take = left.min(64 - off);
        let mask = if take == 64 { u64::MAX } else { ((1u64 << take) - 1) << off };
        let prev = bits[w];
        cleared += (prev & mask).count_ones();
        bits[w] = prev & !mask;
        at += take;
        left -= take;
    }
    cleared
}

fn bitmap_find_run(bits: &[u64], from: usize, to: usize, n: usize) -> Option<usize> {
    if n == 0 || to.saturating_sub(from) < n {
        return None;
    }
    if n == 1 {
        let mut at = from;
        while at < to {
            let w = at >> 6;
            let off = at & 63;
            let avail = (to - at).min(64 - off);
            let mask = if avail == 64 { u64::MAX } else { ((1u64 << avail) - 1) << off };
            let free = (!bits[w]) & mask;
            if free != 0 {
                return Some((w << 6) + free.trailing_zeros() as usize);
            }
            at += avail;
        }
        return None;
    }
    let mut run = 0usize;
    let mut at = from;
    while at < to {
        let w = at >> 6;
        let off = at & 63;
        let avail = (to - at).min(64 - off);
        let word = bits[w];
        if off == 0 && avail == 64 {
            if word == u64::MAX {
                run = 0;
                at += 64;
                continue;
            }
            if word == 0 {
                if run + 64 >= n {
                    return Some(at - run);
                }
                run += 64;
                at += 64;
                continue;
            }
        }
        let mut pos = off;
        let end_bit = off + avail;
        while pos < end_bit {
            let shifted = word >> pos;
            if shifted & 1 == 0 {
                let zeros = if shifted == 0 {
                    end_bit - pos
                } else {
                    (shifted.trailing_zeros() as usize).min(end_bit - pos)
                };
                if run + zeros >= n {
                    return Some((w << 6) + pos - run);
                }
                run += zeros;
                pos += zeros;
            } else {
                run = 0;
                let ones = (shifted.trailing_ones() as usize).min(end_bit - pos);
                pos += ones;
            }
        }
        at += avail;
    }
    None
}

fn bitmap_largest_free(bits: &[u64], end: usize) -> usize {
    let mut run = 0usize;
    let mut best = 0usize;
    let mut at = 0usize;
    while at < end {
        let w = at >> 6;
        let avail = (end - at).min(64);
        let word = bits[w];
        if avail == 64 && word == 0 {
            run += 64;
            best = best.max(run);
            at += 64;
            continue;
        }
        if avail == 64 && word == u64::MAX {
            run = 0;
            at += 64;
            continue;
        }
        for bit in 0..avail {
            if (word >> bit) & 1 == 0 {
                run += 1;
                best = best.max(run);
            } else {
                run = 0;
            }
        }
        at += avail;
    }
    best
}

impl HostHeap {
    /// Monotonic host-heap identifier distinguishing recreated host heaps.
    #[inline]
    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    /// `n` consecutive free dynamic slots (view heaps only), taken until
    /// [`HostHeap::release`]: the first's index. Logs a one-time warning if
    /// no contiguous run is available; callers that intend to reclaim slots
    /// and retry should call [`HostHeap::dynamic_try`] first.
    pub(crate) fn dynamic(&self, n: u32) -> Option<u32> {
        self.dynamic_inner(n, true)
    }

    /// Quiet variant of [`HostHeap::dynamic`] for callers that reclaim parked
    /// or landed tables before falling back to [`HostHeap::dynamic`].
    pub(crate) fn dynamic_try(&self, n: u32) -> Option<u32> {
        self.dynamic_inner(n, false)
    }

    fn dynamic_inner(&self, n: u32, warn: bool) -> Option<u32> {
        if self.sampler || n == 0 || n > self.dynamic {
            return None;
        }
        #[cfg(feature = "diagnostics")]
        let started = std::time::Instant::now();
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::DynamicAsked, 1);
        let mut guard = self.next.lock().unwrap_or_else(|e| e.into_inner());
        let (next, taken) = &mut *guard;
        let enough = self.free.load(std::sync::atomic::Ordering::Relaxed) >= n
            && n < self.too_long.load(std::sync::atomic::Ordering::Relaxed);
        let n_usize = n as usize;
        let cursor = *next as usize;
        let end = self.dynamic as usize;
        let second_end = cursor.saturating_add(n_usize.saturating_sub(1)).min(end);
        let found = if enough {
            bitmap_find_run(taken, cursor, end, n_usize)
                .or_else(|| bitmap_find_run(taken, 0, second_end, n_usize))
        } else {
            None
        };
        let Some(first) = found else {
            if enough {
                self.too_long.fetch_min(n, std::sync::atomic::Ordering::Relaxed);
            }
            if warn {
                static ONCE: std::sync::Once = std::sync::Once::new();
                ONCE.call_once(|| {
                    let largest_free = bitmap_largest_free(taken, end);
                    tracing::warn!(n, largest_free,
                        free = self.free.load(std::sync::atomic::Ordering::Relaxed),
                        capacity = self.dynamic,
                        "no free dynamic descriptor slots: a table is not made");
                });
            }
            #[cfg(feature = "diagnostics")]
            {
                use crate::copystat::{C, add};
                add(C::DynamicRefused, 1);
                add(C::DynamicNs, started.elapsed().as_nanos() as u64);
            }
            return None;
        };
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::DynamicNs, started.elapsed().as_nanos() as u64);
        bitmap_set(taken, first, n_usize);
        self.free.fetch_sub(n, std::sync::atomic::Ordering::Relaxed);
        *next = ((first + n_usize) % end) as u32;
        Some(self.count + first as u32)
    }

    /// The title slots this heap has host slots for; fewer than the title's
    /// when the host caps its size (may grow with `VICTORY_VIEW_SPLIT_ADAPTIVE=1`).
    pub(crate) fn count(&self) -> u32 {
        self.mirrored()
    }

    /// The title slots the heap was made with a host counterpart for: fixed
    /// for the heap's life.
    #[allow(dead_code)]
    pub(crate) fn share(&self) -> u32 {
        self.count
    }

    /// Host slots in all (for [`HostHeap::release_stale`]'s windows).
    pub(crate) fn slots(&self) -> usize {
        self.kept.len()
    }

    /// `VICTORY_RELEASE_STALE_SLOTS=1`: scans `[from, from + n)` and nulls any
    /// slot whose record is dead and unchanged under its lock, retiring its kept
    /// host resource. Returns `(nulled_slots, approximate_bytes)`.
    pub(crate) fn release_stale(&self, from: usize, n: usize) -> (u64, u64) {
        let (mut nulled, mut bytes) = (0u64, 0u64);
        let end = from.saturating_add(n).min(self.kept.len()).min(self.made.keys.len());
        for index in from..end {
            let seen = self.made.get(index as u32).unwrap_or(0);
            if seen == 0 || (seen >> 32) == 0 || self.keeps(index as u32, None) {
                continue;
            }
            if super::record_alive(seen) {
                continue;
            }
            let _made = self.made.lock(index as u32);
            let now = self.made.get(index as u32).unwrap_or(0);
            if !stale_release(seen, now, super::record_alive(now)) {
                continue;
            }
            let (held, is_buffer) = self.kept[index]
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .map_or((0, false), |res| {
                    // SAFETY: live D3D12 resource inspected under `kept` lock (#910).
                    let is_buf =
                        unsafe { res.GetDesc() }.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER;
                    (resource_bytes_approx(res), is_buf)
                });
            if is_buffer && !self.sampler {
                self.make_null_buffer(index as u32);
            } else {
                self.make_null(index as u32);
            }
            self.made.set(index as u32, 0);
            if let Some(q) = self.quick.get(index) {
                q.store(0, std::sync::atomic::Ordering::Release);
            }
            nulled += 1;
            bytes += held;
        }
        (nulled, bytes)
    }

    /// The title slots with a host counterpart now ([`HostHeap::mirrored`]).
    #[inline]
    fn mirrored(&self) -> u32 {
        self.mirrored.load(std::sync::atomic::Ordering::Acquire)
    }

    /// `VICTORY_VIEW_SPLIT_ADAPTIVE=1`: the title wrote title slot `slot`.
    /// Past its share, rises the split line to `slot + 1 + margin` (at most all
    /// dynamic slots). Without the switch, or below the line: one load.
    pub(crate) fn title_reaches(&self, slot: u32) {
        use std::sync::atomic::Ordering::{Relaxed, Release};
        let Some(split) = &self.split else {
            return;
        };
        if slot < self.mirrored() {
            return;
        }
        let mut guard = self.next.lock().unwrap_or_else(|e| e.into_inner());
        if slot < self.mirrored() {
            return;
        }
        split.high.fetch_max(slot, Relaxed);
        let floor = (self.mirrored() - self.count) as usize;
        let new_floor = ((slot - self.count) as usize + 1 + view_split_margin() as usize)
            .min(self.dynamic as usize);
        if new_floor <= floor {
            return;
        }
        let taken = split.hold_back(&mut guard.1, self.dynamic as usize, floor, new_floor);
        self.free.fetch_sub(taken, Relaxed);
        self.too_long.store(u32::MAX, Relaxed);
        if (guard.0 as usize) < new_floor {
            guard.0 = new_floor as u32 % self.dynamic.max(1);
        }
        self.mirrored.store(self.count + new_floor as u32, Release);
        SPLIT_STATS[0].fetch_add(1, Relaxed);
        SPLIT_STATS[1].fetch_add(u64::from(taken), Relaxed);
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            tracing::info!(
                slot,
                share = self.count,
                line = self.count + new_floor as u32,
                "the title wrote a view slot past its share: the line to the per-draw tables follows it (VICTORY_VIEW_SPLIT_ADAPTIVE)"
            )
        });
    }

    /// Whether title slot `index` is held back for the title while a table
    /// still holds its host slot ([`view_split_adaptive`]).
    fn deferred(&self, index: u32) -> bool {
        self.split.as_ref().is_some_and(|split| {
            index >= self.count
                && split
                    .deferred
                    .get((index - self.count) as usize)
                    .is_some_and(|d| d.load(std::sync::atomic::Ordering::Acquire))
        })
    }

    /// Current free dynamic descriptor slots in this view heap (lock-free).
    pub(crate) fn dynamic_free(&self) -> u32 {
        self.free.load(std::sync::atomic::Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn dynamic_capacity(&self) -> u32 {
        self.dynamic
    }

    /// The GPU address of the table of element strides by title slot (view
    /// heaps).
    pub(crate) fn strides_gpu(&self) -> Option<u64> {
        self.strides.as_ref().map(|s| s.gpu)
    }

    /// The table's buffer, for a list to hold.
    pub(crate) fn strides_buffer(&self) -> Option<&ID3D12Resource> {
        self.strides.as_ref().map(|s| &s.card)
    }

    /// The GPU address of the table of title-view addresses by slot.
    pub(crate) fn addresses_gpu(&self) -> Option<u64> {
        self.addresses.as_ref().map(|a| a.gpu)
    }

    /// The address table's buffer, for a list to hold.
    pub(crate) fn addresses_buffer(&self) -> Option<&ID3D12Resource> {
        self.addresses.as_ref().map(|a| &a.card)
    }

    /// Up to `max` title slots whose texture view is due at `frame`, each
    /// with its write number, in the order to serve them
    /// ([`TextureQueue::due`]), and the queue's counts
    /// ([`TextureQueue::census`]).
    #[cfg(test)]
    pub(crate) fn texture_slots_due(&self, frame: u64, max: usize) -> (Vec<(u32, u64)>, [u64; 5]) {
        let (order, _, census) = self.texture_slots_due_known(frame, max);
        (order, census)
    }

    /// As [`Self::texture_slots_due`], collecting both the due slots, their
    /// recheck state (`Option<TextureRecheck>`), and the queue census in one
    /// pass under `self.textures`'s lock so the pass does not re-lock per slot.
    pub(crate) fn texture_slots_due_known(
        &self,
        frame: u64,
        max: usize,
    ) -> (Vec<(u32, u64)>, Vec<Option<TextureRecheck>>, [u64; 5]) {
        let textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
        if max == 0 {
            return (Vec::new(), Vec::new(), textures.census(frame));
        }
        let mut c = [textures.entries.len() as u64, 0, 0, 0, 0];
        let mut due = Due {
            again: Vec::new(),
            fresh: Vec::new(),
        };
        for e in &textures.entries {
            let mapped = e.flags & FLAG_MAPPED != 0;
            if mapped {
                c[3] += 1;
            } else if e.looks > 0 {
                c[2] += 1;
            }
            if e.due <= frame {
                c[1] += 1;
                c[4] = c[4].max(frame.saturating_sub(e.written));
                let checked = (e.flags & FLAG_CHECKED != 0)
                    .then(|| textures.checked.get(&e.index).copied())
                    .flatten();
                let class = if e.looks > 0 || mapped || e.flags & FLAG_SOON != 0 {
                    &mut due.again
                } else {
                    &mut due.fresh
                };
                class.push((e.index, e.write, checked));
            }
        }
        drop(textures);
        let (order, known) = due.ordered(max);
        (order, known, c)
    }

    /// Collects due slots for a synchronous in-world decoration bake in one
    /// pass under `self.textures`'s lock: includes every partially mapped or
    /// recheck-due slot (`FLAG_MAPPED | FLAG_CHECKED`) plus every slot written
    /// or becoming due within `recent_frames` of `frame`, ordered strictly
    /// newest-first (`again` before `fresh`, without oldest-tail interleaving)
    /// so stale distant open-world streaming backlog never stalls a bake draw.
    pub(crate) fn texture_slots_due_for_bake(
        &self,
        frame: u64,
        ahead_frame: u64,
        recent_frames: u64,
    ) -> (Vec<(u32, u64)>, Vec<Option<TextureRecheck>>, [u64; 5], usize) {
        let textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
        let mut c = [textures.entries.len() as u64, 0, 0, 0, 0];
        let mut again: Vec<(u32, u64, Option<TextureRecheck>)> = Vec::new();
        let mut fresh: Vec<(u32, u64, Option<TextureRecheck>)> = Vec::new();
        let mut on_time = 0usize;
        for e in &textures.entries {
            let mapped = e.flags & FLAG_MAPPED != 0;
            let checked_flag = e.flags & FLAG_CHECKED != 0;
            if mapped {
                c[3] += 1;
            } else if e.looks > 0 {
                c[2] += 1;
            }
            if e.due <= frame {
                c[1] += 1;
                c[4] = c[4].max(frame.saturating_sub(e.written));
            }
            if e.due <= ahead_frame {
                let soon = e.flags & FLAG_SOON != 0;
                let urgent = mapped
                    || checked_flag
                    || soon
                    || frame.saturating_sub(e.written) <= recent_frames
                    || frame.saturating_sub(e.due) <= recent_frames;
                if urgent {
                    if e.due <= frame {
                        on_time += 1;
                    }
                    let checked = checked_flag
                        .then(|| textures.checked.get(&e.index).copied())
                        .flatten();
                    if e.looks > 0 || mapped || checked_flag || soon {
                        again.push((e.index, e.write, checked));
                    } else {
                        fresh.push((e.index, e.write, checked));
                    }
                }
            }
        }
        drop(textures);
        let newest_first =
            |a: &(u32, u64, Option<TextureRecheck>), b: &(u32, u64, Option<TextureRecheck>)| b.1.cmp(&a.1);
        again.sort_unstable_by(newest_first);
        fresh.sort_unstable_by(newest_first);
        let total = again.len() + fresh.len();
        let mut order = Vec::with_capacity(total);
        let mut known = Vec::with_capacity(total);
        for (index, write, checked) in again.into_iter().chain(fresh) {
            order.push((index, write));
            known.push(checked);
        }
        (order, known, c, on_time)
    }

    /// Tells the queue what came of a batch of slots in one lock acquisition
    /// (instead of locking per slot). Leaves `told` empty.
    pub(crate) fn texture_slots_told(&self, told: &mut Vec<(u32, u64, Told)>) {
        if told.is_empty() {
            return;
        }
        let mut textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
        for (index, write, what) in told.drain(..) {
            match what {
                Told::Done(again) => match again {
                    Some((frame, mapped)) => textures.partly(index, write, frame, mapped),
                    None => textures.done(index, write),
                },
                Told::Recheck(due, checked) => textures.recheck(index, write, due, checked),
                Told::Later(frame, most) => textures.later(index, write, frame, most),
                Told::Held(due) => textures.hold(index, write, due),
            }
        }
    }

    /// Lock-free membership query for title slot `index` in `self.textures`.
    fn queued(&self, index: u32) -> Option<bool> {
        queue_marks().then(|| self.queue_marks.get(index).map(|w| w != 0)).flatten()
    }

    /// A number that changes when a slot is written or made due anew, and
    /// whether memory was noted since a pass last took the notes.
    pub(crate) fn texture_news(&self) -> (u64, bool) {
        let writes = if queue_marks() {
            self.queue_marks.writes()
        } else {
            self.textures.lock().unwrap_or_else(|e| e.into_inner()).writes
        };
        let noted = |ranges: &Mutex<Vec<(u64, u64)>>| !ranges.lock().unwrap_or_else(|e| e.into_inner()).is_empty();
        (writes, noted(&REMAPPED) || noted(&PAGE_WRITTEN) || noted(&BAKE_PAGE_WRITTEN))
    }

    /// Every title slot of the queue that is due at `frame`, and whether
    /// it was uploaded before (in part, or whole and waiting for another
    /// look): for the card accounting line
    /// (`crate::resource::card_accounting`).
    pub(crate) fn texture_slots_all_due(&self, frame: u64) -> Vec<(u32, bool)> {
        let textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
        textures
            .entries
            .iter()
            .filter(|e| e.due <= frame)
            .map(|e| (e.index, e.flags & (FLAG_MAPPED | FLAG_CHECKED) != 0))
            .collect()
    }

    /// The texture view of title slot `index` (as handed out with `write`)
    /// was brought up to date: due again from frame `again` (uploaded with
    /// that many bytes of its memory there, not all), or not until the
    /// slot is written again.
    pub(crate) fn texture_slot_done(&self, index: u32, write: u64, again: Option<(u64, u64)>) {
        let mut textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
        match again {
            Some((frame, mapped)) => textures.partly(index, write, frame, mapped),
            None => textures.done(index, write),
        }
    }

    /// Title slot `index` was uploaded whole: see [`TextureQueue::recheck`].
    pub(crate) fn texture_slot_recheck(&self, index: u32, write: u64, due: u64, checked: TextureRecheck) {
        let mut textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
        textures.recheck(index, write, due, checked);
    }

    /// See [`TextureQueue::checked`].
    pub(crate) fn texture_slot_checked(&self, index: u32, write: u64) -> Option<TextureRecheck> {
        if queue_marks() && self.queue_marks.get(index).is_some_and(|w| w != write) {
            return None;
        }
        self.textures.lock().unwrap_or_else(|e| e.into_inner()).checked(index, write)
    }

    /// Nothing to upload at title slot `index` now (its memory is not
    /// mapped, or no more of it than before): looked at again after 1, 2,
    /// 4, ... frames, at most `most`.
    pub(crate) fn texture_slot_later(&self, index: u32, write: u64, frame: u64, most: u64) {
        let mut textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
        textures.later(index, write, frame, most);
    }

    /// See [`TextureQueue::hold`].
    pub(crate) fn texture_slot_held(&self, index: u32, write: u64, due: u64) {
        self.textures.lock().unwrap_or_else(|e| e.into_inner()).hold(index, write, due);
    }

    /// See [`TextureQueue::room`].
    pub(crate) fn texture_slots_room(&self, frame: u64) -> usize {
        if queue_marks() && !self.queue_marks.has_held() {
            return 0;
        }
        self.textures.lock().unwrap_or_else(|e| e.into_inner()).room(frame)
    }

    /// Bytes of title slot `index`'s memory that were mapped when it was
    /// last uploaded in part (0: not uploaded, or whole).
    pub(crate) fn texture_slot_mapped(&self, index: u32) -> u64 {
        if self.queued(index) == Some(false) {
            return 0;
        }
        self.textures.lock().unwrap_or_else(|e| e.into_inner()).mapped(index)
    }

    /// Takes the ranges of title memory the runtime mapped, unmapped or
    /// wrote since the last call ([`remapped`]) and makes the slots whose
    /// placed texture lies there due from the next frame (by when a write
    /// under way has landed): memory that arrived is uploaded, memory that
    /// went makes the slot null ([`HostHeap::texture_slot_gone`]), and a
    /// texture streamed into the place of another of the same description
    /// is uploaded although no descriptor says so. Slots tables read are
    /// left to their draws. Returns how many slots it made due.
    /// shortcut: the ranges are kept in one place for all heaps; the heap
    /// whose pass runs first takes them (a title has one view heap).
    pub(crate) fn texture_slots_remapped(&self, frame: u64) -> usize {
        use std::sync::atomic::Ordering::Relaxed;
        self.texture_slots_page_written(frame);
        let mut ranges = std::mem::take(&mut *REMAPPED.lock().unwrap_or_else(|e| e.into_inner()));
        join(&mut ranges);
        // `VICTORY_VIEW_REPOINT`: slots left out of the spans under this
        // memory, or whose clashing span went, due next frame ([`repoint`]).
        self.repoint(&ranges, frame, 1);
        if ranges.is_empty() {
            return 0;
        }
        let mut slots: Vec<u32> = {
            let placed = self.placed.lock().unwrap_or_else(|e| e.into_inner());
            ranges.iter().flat_map(|&(start, end)| placed.slots_in(start, end)).collect()
        };
        slots.sort_unstable();
        slots.dedup();
        slots.retain(|&slot| !self.tabled_lately(slot, frame));
        if slots.is_empty() {
            return 0;
        }
        let soon: Vec<bool> = {
            let mut gone = self.gone_slots.lock().unwrap_or_else(|e| e.into_inner());
            if gone.is_empty() {
                vec![false; slots.len()]
            } else {
                slots.iter().map(|slot| gone.remove(slot)).collect()
            }
        };
        let mut textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
        for (&slot, is_soon) in slots.iter().zip(soon) {
            if is_soon {
                textures.changed_soon(slot, frame, frame + 1);
                GONE_NEUTRAL[1].fetch_add(1, Relaxed);
            } else {
                textures.changed(slot, frame, frame + 1);
            }
        }
        STALE[3].fetch_add(slots.len() as u64, Relaxed);
        slots.len()
    }

    /// Makes the slots of the textures filled with less than was mapped
    /// ([`read_short`]) due from the next frame on. Returns how many.
    pub(crate) fn texture_slots_short(&self, frame: u64) -> usize {
        if self.sampler {
            return 0;
        }
        let starts = std::mem::take(&mut SHORT.lock().unwrap_or_else(|e| e.into_inner()).0);
        if starts.is_empty() {
            return 0;
        }
        let mut slots: Vec<u32> = {
            let placed = self.placed.lock().unwrap_or_else(|e| e.into_inner());
            starts.iter().flat_map(|&start| placed.slots_at(start)).collect()
        };
        slots.sort_unstable();
        slots.dedup();
        slots.retain(|&slot| !self.tabled_lately(slot, frame));
        let mut textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
        for &slot in &slots {
            textures.changed(slot, frame, frame + 1);
        }
        slots.len()
    }

    /// Takes the ranges of title memory written behind the guards' back
    /// since the last call ([`page_written`]) and finds the slots whose
    /// placed texture holds bytes of them ([`Spans::slots_holding`]). A
    /// slot whose texture was uploaded before the write shows the bytes
    /// from before: with `VICTORY_PAGE_WRITES` (`crate::watch::page_writes`,
    /// bit 2) it is due again [`PAGE_WRITE_AFTER`] frames on, as memory
    /// mapped under it would make it ([`HostHeap::texture_slots_remapped`]);
    /// its host copy exists, so the upload needs no room on the card. A
    /// slot still waiting for its first upload is left as it is: that
    /// upload takes the bytes that are there by then. Slots tables read
    /// are left to their draws. Counted either way; returns how many slots
    /// it made due.
    fn texture_slots_page_written(&self, frame: u64) -> usize {
        let ranges = std::mem::take(&mut *PAGE_WRITTEN.lock().unwrap_or_else(|e| e.into_inner()));
        if ranges.is_empty() {
            return 0;
        }
        let due = crate::watch::page_writes() & 2 != 0;
        self.repoint(&ranges, frame, PAGE_WRITE_AFTER);
        let made_due = self.slots_written_under(&ranges, frame, due)[2];
        if !due {
            let mut kept = BAKE_PAGE_WRITTEN.lock().unwrap_or_else(|e| e.into_inner());
            kept.extend(ranges);
            if kept.len() > 256 {
                join(&mut kept);
                const MOST: usize = 1 << 14;
                if kept.len() > MOST {
                    let drop_n = kept.len() - MOST;
                    kept.drain(..drop_n);
                }
            }
        }
        made_due
    }

    /// Wakes uploaded placed-texture slots touched by recent physical-page
    /// writes (DirectStorage completions) immediately (`due = frame`) right
    /// before a one-shot ped/decoration bake draw.
    pub(crate) fn texture_slots_bake_written(&self, frame: u64) -> usize {
        let mut ranges = std::mem::take(&mut *BAKE_PAGE_WRITTEN.lock().unwrap_or_else(|e| e.into_inner()));
        if ranges.is_empty() {
            return 0;
        }
        join(&mut ranges);
        let mut slots: Vec<u32> = {
            let placed = self.placed.lock().unwrap_or_else(|e| e.into_inner());
            ranges.iter().flat_map(|&(start, end)| placed.slots_holding(start, end)).collect()
        };
        if slots.is_empty() {
            return 0;
        }
        slots.sort_unstable();
        slots.dedup();
        slots.retain(|&slot| !self.tabled_lately(slot, frame));
        let mut textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
        slots.retain(|&slot| textures.uploaded_before(slot));
        for &slot in &slots {
            textures.changed(slot, frame, frame);
        }
        slots.len()
    }

    /// [`HostHeap::texture_slots_page_written`] for `ranges` (start, end):
    /// the slots that held bytes of them, those of them uploaded before,
    /// and those made due (the latter, if `due`).
    fn slots_written_under(&self, ranges: &[(u64, u64)], frame: u64, due: bool) -> [usize; 3] {
        use std::sync::atomic::Ordering::Relaxed;
        let mut slots: Vec<u32> = {
            let placed = self.placed.lock().unwrap_or_else(|e| e.into_inner());
            ranges.iter().flat_map(|&(start, end)| placed.slots_holding(start, end)).collect()
        };
        slots.sort_unstable();
        slots.dedup();
        slots.retain(|&slot| !self.tabled_lately(slot, frame));
        let held = slots.len();
        let mut textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
        // Uploaded before: out of the queue, or in it after an upload (in
        // part, or whole and being looked at again).
        slots.retain(|&slot| textures.uploaded_before(slot));
        PAGE_WRITES[2].fetch_add(held as u64, Relaxed);
        PAGE_WRITES[3].fetch_add(slots.len() as u64, Relaxed);
        if !due {
            return [held, slots.len(), 0];
        }
        for &slot in &slots {
            textures.changed(slot, frame, frame + PAGE_WRITE_AFTER);
        }
        [held, slots.len(), slots.len()]
    }

    /// Whether host slot `index` is made from the very record the title
    /// has at `handle` now. Its host texture then exists (a slot keeps what
    /// it views), so bringing that texture up to date takes no memory of
    /// the card.
    pub(crate) fn texture_slot_made_from(&self, index: u32, handle: u64) -> bool {
        if index >= self.mirrored() || self.deferred(index) {
            return false;
        }
        // SAFETY: the handle is a descriptor slot in title memory.
        let [tag, i, generation] = unsafe { (handle as *const [u32; 3]).read_unaligned() };
        let key = u64::from(generation) << 32 | u64::from(i);
        if tag != VIEW_TAG {
            return false;
        }
        // And the slot holds a host resource: a slot is also noted as made
        // from a view the host could not make (`make` gave nothing, the
        // slot is null and keeps nothing). The host copy of such a
        // texture is held by no slot, may have been let go, and would be
        // made anew here, with the card full.
        if key == 0 || self.made.get(index) != Some(key) {
            return false;
        }
        let _made = self.made.lock(index);
        self.made.get(index) == Some(key) && !self.keeps(index, None)
    }

    /// Levels on demand (`crate::tiles`): makes again the host slots of the
    /// placed textures whose first level with memory changed since the
    /// last call ([`levels_changed`]), each from the view it was made
    /// from, so that it shows the texture from that level ([`make`]). Only
    /// slots that are made; a slot draws read through a table is made by
    /// its draw. Returns how many it made.
    /// shortcut: the starts are kept in one place for all heaps; the heap
    /// whose pass runs first takes them (a title has one view heap).
    /// Levels on demand (`crate::tiles`): the card has room, so the slots
    /// of up to [`Self::WAITING_A_PASS`] placed textures whose upload left
    /// a held level without tiles at least a second ago
    /// ([`levels_waiting`]) are due again from the next frame, as memory
    /// mapped under them would make them
    /// ([`HostHeap::texture_slots_remapped`]): the upload then gives the
    /// level its tiles. To be called only while the card has room: without
    /// it the upload would give nothing again. Slots tables read are left
    /// to their draws (`texture.rs` `upload` asks again for those). Returns
    /// how many slots it made due.
    /// shortcut: kept in one place for all heaps, as the starts below.
    pub(crate) fn texture_slots_waiting(&self, frame: u64) -> usize {
        if self.sampler {
            return 0;
        }
        let starts: Vec<u64> = {
            let mut waiting = WAITING.lock().unwrap_or_else(|e| e.into_inner());
            if waiting.is_empty() {
                return 0;
            }
            let starts: Vec<u64> = waiting
                .iter()
                .filter(|&(_, &since)| crate::host::long_ago(since, 1000, 2))
                .map(|(&start, _)| start)
                .take(Self::WAITING_A_PASS)
                .collect();
            for start in &starts {
                waiting.remove(start);
            }
            starts
        };
        if starts.is_empty() {
            return 0;
        }
        let mut slots: Vec<u32> = {
            let placed = self.placed.lock().unwrap_or_else(|e| e.into_inner());
            starts.iter().flat_map(|&start| placed.slots_at(start)).collect()
        };
        slots.sort_unstable();
        slots.dedup();
        slots.retain(|&slot| !self.tabled_lately(slot, frame));
        let mut textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
        for &slot in &slots {
            textures.changed(slot, frame, frame + 1);
        }
        crate::tiles::STATS[10].fetch_add(slots.len() as u64, std::sync::atomic::Ordering::Relaxed);
        slots.len()
    }

    /// Textures a pass asks again for their levels
    /// ([`HostHeap::texture_slots_waiting`]): the first ones given tiles
    /// may take the room the others were asked for, and an upload that
    /// gives nothing is a whole texture staged and copied for nothing.
    const WAITING_A_PASS: usize = 128;

    pub(crate) fn texture_views_remade(&self) -> usize {
        if self.sampler {
            return 0;
        }
        {
            let mut after = RESHOWN_AFTER.lock().unwrap_or_else(|e| e.into_inner());
            if !after.is_empty() {
                let finished = crate::host::submissions().1;
                let mut now = RESHOWN.lock().unwrap_or_else(|e| e.into_inner());
                after.retain(|&(at, start)| {
                    if at <= finished {
                        now.push(start);
                    }
                    at > finished
                });
            }
        }
        let starts = std::mem::take(&mut *RESHOWN.lock().unwrap_or_else(|e| e.into_inner()));
        if starts.is_empty() {
            return 0;
        }
        let slots: Vec<u32> = {
            let placed = self.placed.lock().unwrap_or_else(|e| e.into_inner());
            starts.iter().flat_map(|&start| placed.slots_at(start)).collect()
        };
        let mut remade = 0;
        for slot in slots {
            let _made = self.made.lock(slot);
            let Some(key) = self.made.get(slot).filter(|&key| key != 0) else {
                continue;
            };
            let Some(view) = view_at(key as u32, (key >> 32) as u32) else {
                continue;
            };
            if let Some(kept) = make(&view, self.at(slot)) {
                self.put(slot);
                self.note_null_kind(slot, NULL_KIND_OTHER);
                self.keep(slot, kept);
                remade += 1;
            }
        }
        remade
    }

    /// The memory of the texture title slot `index` views is not mapped
    /// (any more): a host slot made from it becomes null again, so that
    /// the host copy can be let go (`crate::resource::let_go_idle`; a slot
    /// keeps what it views). True if the slot was made.
    ///
    /// Not at the first look: a title that moves a texture in its streaming
    /// memory unmaps it before it maps it again, and what was shown went
    /// black for the pictures in between (session play-1125-0127: faces,
    /// books, posters and sleeves for 0.3 to 2 s). Only when it is still
    /// away `AWAY_MS` after it was first found away
    /// (`VICTORY_TEXTURE_AWAY_MS`; 0: at once, as before).
    pub(crate) fn texture_slot_gone(&self, index: u32) -> bool {
        const AWAY_MS: u64 = 3000;
        static WAIT: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        let wait = *WAIT.get_or_init(|| {
            std::env::var("VICTORY_TEXTURE_AWAY_MS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(AWAY_MS)
        });
        let _made = self.made.lock(index);
        let Some(key) = self.made.get(index).filter(|&key| key != 0) else {
            return false;
        };
        let now = crate::host::now_ms();
        {
            let mut away = self.away.lock().unwrap_or_else(|e| e.into_inner());
            match away.get(&index) {
                Some(&(was, since)) if was == key && now.saturating_sub(since) < wait => return false,
                Some(&(was, _)) if was == key => {
                    away.remove(&index);
                }
                _ if wait == 0 => {}
                _ => {
                    away.insert(index, (key, now));
                    return false;
                }
            }
        }
        if gone_neutral_on() {
            self.unmake_neutral(index);
            self.gone_slots.lock().unwrap_or_else(|e| e.into_inner()).insert(index);
            GONE_NEUTRAL[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        } else {
            self.unmake(index);
        }
        STALE[4].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        true
    }

    /// Whether host slot `index` shows the placed texture the title's record
    /// at `handle` views, by an earlier view of it.
    pub(crate) fn texture_slot_shows_other(&self, index: u32, handle: u64) -> bool {
        let key = record_key(handle);
        let Some(shown) = self.made.get(index) else {
            return false;
        };
        if key == 0 || shown == 0 || shown == key {
            return false;
        }
        let view = |key: u64| view_at(key as u32, (key >> 32) as u32);
        matches!((view(shown), view(key)), (Some(a), Some(b)) if same_placed_texture(&a, &b))
    }

    /// Slot `index` is made from the record at `handle` (what it is now)
    /// when `list`, which holds the upload of what that view shows, has run:
    /// until then it shows what it showed. (Made at once, the frames on the
    /// card read the new view before its levels were filled.)
    pub(crate) fn texture_slot_flip(&self, list: &crate::host::HostList, index: u32, handle: u64) {
        self.flip(list, index, handle, None);
    }

    /// The same of a slot that shows nothing of the texture the record at
    /// `handle` views, or something else: until then it shows the neutral
    /// texture ([`show_after`]).
    pub(crate) fn texture_slot_show_after(&self, list: &crate::host::HostList, index: u32, handle: u64) {
        if self.show_later(index, handle) {
            self.flip(list, index, handle, Some(crate::frame::current()));
        }
    }

    /// What slot `index` shows until the texture the record at `handle` views
    /// is shown. False: it shows it, or there is none.
    fn show_later(&self, index: u32, handle: u64) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        let key = record_key(handle);
        let view = view_at(key as u32, (key >> 32) as u32);
        let (true, Some(view)) = (key != 0, view) else {
            return false;
        };
        let stale = {
            let _made = self.made.lock(index);
            let Some(shown) = self.made.get(index) else {
                return false;
            };
            if shown == key {
                return false;
            }
            // (As `mirror`.)
            let stale = self.note_buffer(index, Some(&view), true);
            let old = view_at(shown as u32, (shown >> 32) as u32);
            let kept = old.is_some_and(|old| match kin(&old, &view) {
                Kin::Same => true,
                kin => kin.kept(keep_shown()),
            });
            if shown == 0 || !kept {
                #[cfg(feature = "diagnostics")]
                note_before(index, shown, "neutral");
                self.quick_is(index, 0);
                self.made.set(index, 0);
                let kept = neutral_for(&view, self.at(index));
                self.put(index);
                self.note_null_kind(index, NULL_KIND_OTHER);
                self.clear_twin(index);
                LATE[3].fetch_add(u64::from(kept.is_some()), Relaxed);
                NEUTRAL[UPLOAD_WAITS].fetch_add(u64::from(kept.is_some()), Relaxed);
                self.keep(index, kept);
            }
            stale
        };
        self.unmake_stale(index, stale);
        true
    }

    /// [`HostHeap::texture_slot_show_after`] of a texture whose upload `job`
    /// makes: shown when that has run.
    pub(crate) fn texture_slot_show_ahead(&self, job: &crate::texture::ahead::Job, index: u32, handle: u64) {
        if !self.show_later(index, handle) {
            return;
        }
        let (heap, key) = (std::ptr::from_ref(self) as usize, record_key(handle));
        let after = if show_new_later() {
            view_at(key as u32, (key >> 32) as u32)
                .and_then(|v| begun_before(&v))
                .unwrap_or(0)
        } else {
            0
        };
        let late = Some(crate::frame::current());
        job.then(move || {
            let flip = Flip { after, heap, index, handle, key, late };
            FLIPS.lock().unwrap_or_else(|e| e.into_inner()).push(flip);
        });
    }

    /// [`HostHeap::texture_slot_flip`] of a placed texture mip upgrade whose
    /// brand-new host copy is uploaded asynchronously by `job` on the copy
    /// queue: keeps the slot's existing lower-mip view visible (no neutral
    /// stand-in flash) and flips to the new view once both `job` and any
    /// `VICTORY_SHOW_NEW_LATER` submissions have finished.
    pub(crate) fn texture_slot_flip_ahead(&self, job: &crate::texture::ahead::Job, index: u32, handle: u64) {
        let key = record_key(handle);
        if key == 0 {
            return;
        }
        let heap = std::ptr::from_ref(self) as usize;
        let after = if show_new_later() {
            view_at(key as u32, (key >> 32) as u32)
                .and_then(|v| begun_before(&v))
                .unwrap_or(0)
        } else {
            0
        };
        job.then(move || {
            let flip = Flip { after, heap, index, handle, key, late: None };
            FLIPS.lock().unwrap_or_else(|e| e.into_inner()).push(flip);
        });
    }

    /// [`HostHeap::mirror`] of a slot whose table a draw read: a texture made
    /// a moment ago is shown after the draw's list ([`show_after`]; the draw
    /// reads the table's dynamic slots).
    pub(crate) fn mirror_after(&self, list: &crate::host::HostList, index: u32, handle: u64) {
        if index >= self.mirrored() || self.deferred(index) {
            return;
        }
        // Fast path: when `self.quick[index]` already matches the record at
        // `handle`, both `show_later` (`shown == key`) and `mirror` are no-ops
        // whose returned `View` would be discarded. Avoid locking `self.made`,
        // `self.kept`, and `VIEWS`/`VIEW_SHAPES`.
        if quick_mirror() {
            // SAFETY: the handle is a descriptor slot in title memory.
            let [tag, i, generation] = unsafe { (handle as *const [u32; 3]).read_unaligned() };
            let key = u64::from(generation) << 32 | u64::from(i);
            if tag == VIEW_TAG
                && self
                    .quick
                    .get(index as usize)
                    .is_some_and(|k| k.load(std::sync::atomic::Ordering::Acquire) == key)
            {
                return;
            }
        }
        if show_after()
            && !crate::texture::BAKING.get()
            && !self.texture_slot_made_from(index, handle)
            && let Some(view) = super::view(handle)
            && let Some(View::Shader(resource, _)) = placed_texture(&view).or(Some(view))
            && crate::resource::buffer_bytes(resource as crate::object::This).is_none()
            && crate::resource::host_resource(resource as crate::object::This).is_some_and(crate::pool::fresh)
            && !crate::texture::ahead::there(resource as crate::object::This)
        {
            return self.texture_slot_show_after(list, index, handle);
        }
        self.mirror(index, handle, true);
    }

    fn flip(&self, list: &crate::host::HostList, index: u32, handle: u64, late: Option<u64>) {
        use std::sync::atomic::Ordering::{Relaxed, Release};
        let (heap, key) = (std::ptr::from_ref(self) as usize, record_key(handle));
        let id = NEXT_PENDING_FLIP.fetch_add(1, Relaxed);
        let origin = (std::ptr::from_ref(list) as usize, list.epoch());
        {
            let mut pending = PENDING_LIST_FLIPS.lock().unwrap_or_else(|e| e.into_inner());
            pending.push(PendingListFlip {
                id,
                origin,
                flip: Flip { after: 0, heap, index, handle, key, late },
            });
            PENDING_LIST_COUNT.store(pending.len(), Release);
        }
        struct PendingGuard(u64);
        impl PendingGuard {
            fn id(&self) -> u64 {
                self.0
            }
        }
        impl Drop for PendingGuard {
            fn drop(&mut self) {
                remove_pending_list_flip(self.0);
            }
        }
        let guard = PendingGuard(id);
        list.defer_host(move || {
            // Call a `&self` method so Rust 2021+ moves the whole `guard`
            // into this closure rather than copying `guard.0` and dropping
            // `guard` immediately at the end of `flip()`.
            let Some(mut flip) = take_pending_list_flip(guard.id()) else {
                return;
            };
            flip.after = crate::host::submissions().0;
            FLIPS.lock().unwrap_or_else(|e| e.into_inner()).push(flip);
        });
    }

    /// Whether any submitted deferred slot flip or view remake for this heap
    /// requires settling in-flight GPU submissions before exposing real textures
    /// to a one-shot decoration bake draw. Unsubmitted `PENDING_LIST_FLIPS` are
    /// excluded because `settle_for_fence()` cannot drain unsubmitted lists; they
    /// are promoted directly onto `bake_list` immediately after this check.
    pub(crate) fn needs_gpu_settle_for_bake(&self) -> bool {
        let own = std::ptr::from_ref(self) as usize;
        let finished = crate::host::submissions().1;
        {
            let flips = FLIPS.lock().unwrap_or_else(|e| e.into_inner());
            if flips.iter().any(|f| f.heap == own && f.after > finished) {
                return true;
            }
        }
        let after = RESHOWN_AFTER.lock().unwrap_or_else(|e| e.into_inner());
        after.iter().any(|&(at, _)| at > finished)
    }

    /// Drains deferred flips still sitting in unsubmitted command lists for
    /// this heap so a decoration bake can mirror them out of `neutral()`.
    /// Entries that cannot be promoted yet (unmapped memory or deferred
    /// staging) must be returned via [`HostHeap::restore_pending_list_flip`].
    pub(crate) fn take_pending_list_flips(&self) -> Vec<PendingListFlip> {
        if PENDING_LIST_COUNT.load(std::sync::atomic::Ordering::Acquire) == 0 {
            return Vec::new();
        }
        let own = std::ptr::from_ref(self) as usize;
        let mut pending = PENDING_LIST_FLIPS.lock().unwrap_or_else(|e| e.into_inner());
        let (mine, rest): (Vec<PendingListFlip>, Vec<PendingListFlip>) =
            pending.drain(..).partition(|p| p.flip.heap == own);
        *pending = rest;
        PENDING_LIST_COUNT.store(pending.len(), std::sync::atomic::Ordering::Release);
        mine
    }

    /// Re-queues an unpromoted deferred flip drained by
    /// [`HostHeap::take_pending_list_flips`] so its originating command list
    /// still flips it out of `neutral()` once submitted.
    pub(crate) fn restore_pending_list_flip(&self, item: PendingListFlip) {
        let mut pending = PENDING_LIST_FLIPS.lock().unwrap_or_else(|e| e.into_inner());
        pending.push(item);
        PENDING_LIST_COUNT.store(pending.len(), std::sync::atomic::Ordering::Release);
    }

    /// Whether title descriptor slot `handle` still holds record `key`.
    pub(crate) fn slot_still_at(&self, handle: u64, key: u64) -> bool {
        key != 0 && record_key(handle) == key
    }

    /// Looks up `(view, key)` for slot `index` prior to a synchronous bake
    /// upload without replacing its current host descriptor with `neutral()`;
    /// [`HostHeap::publish_uploaded_slot`] exposes the real descriptor and
    /// updates `Spans`/stride tracking once the GPU copy finishes.
    pub(crate) fn prepare_bake_slot(&self, index: u32, handle: u64) -> Option<(View, u64)> {
        if index >= self.mirrored() || self.deferred(index) {
            return None;
        }
        let key = record_key(handle);
        let view = (key != 0).then(|| view_at(key as u32, (key >> 32) as u32)).flatten()?;
        Some((view, key))
    }

    /// Exposes the real host descriptor for slot `index` after its synchronous
    /// bake upload has completed on the GPU, updating `Spans`/stride tracking
    /// without re-queuing the slot in `TextureQueue`.
    pub(crate) fn publish_uploaded_slot(&self, index: u32, handle: u64, key: u64) -> bool {
        if index >= self.mirrored() || self.deferred(index) || key == 0 {
            return false;
        }
        let (published, stale) = {
            let _made = self.made.lock(index);
            if self.made.get(index) == Some(key) {
                return false;
            }
            if record_key(handle) != key {
                return false;
            }
            let Some(view) = view_at(key as u32, (key >> 32) as u32) else {
                return false;
            };
            let stale = self.note_buffer(index, Some(&view), true);
            if let Some(kept) = make(&view, self.at(index)) {
                self.put(index);
                self.note_null_kind(index, NULL_KIND_OTHER);
                self.quick_is(index, 0);
                self.clear_twin(index);
                self.made.set(index, key);
                self.keep(index, kept);
                (true, stale)
            } else {
                (false, stale)
            }
        };
        self.unmake_stale(index, stale);
        published
    }

    /// Makes the slots whose new view's upload has run
    /// ([`HostHeap::texture_slot_flip`]); returns how many.
    pub(crate) fn texture_slots_flip(&self) -> usize {
        use std::sync::atomic::Ordering::Relaxed;
        let finished = crate::host::submissions().1;
        let ready: Vec<Flip> = {
            let mut flips = FLIPS.lock().unwrap_or_else(|e| e.into_inner());
            if flips.is_empty() {
                return 0;
            }
            let own = std::ptr::from_ref(self) as usize;
            let (ready, wait): (Vec<Flip>, Vec<Flip>) =
                flips.drain(..).partition(|f| f.after <= finished && f.heap == own);
            *flips = wait;
            ready
        };
        {
            let mut pending = NEW_PENDING.lock().unwrap_or_else(|e| e.into_inner());
            if !pending.is_empty() {
                for f in &ready {
                    pending.remove(&(f.heap, f.index, f.key));
                }
            }
        }
        let mut flipped = 0;
        let mut late_flipped = 0;
        for f in ready {
            let _made = self.made.lock(f.index);
            let Some(shown) = self.made.get(f.index) else {
                continue;
            };
            if shown == f.key {
                continue;
            }
            // Written again since, or made null: that write is in the queue.
            // (A slot shown late is null until now.)
            let view = view_at(f.key as u32, (f.key >> 32) as u32);
            let there = shown != 0 || f.late.is_some();
            let (true, true, Some(view)) = (f.key != 0 && record_key(f.handle) == f.key, there, view) else {
                FLIPPED[1].fetch_add(1, Relaxed);
                LATE[4].fetch_add(u64::from(f.late.is_some()), Relaxed);
                continue;
            };
            // Its memory went meanwhile: put the slot back into the queue so
            // it does not stay stuck neutral when the memory returns.
            if f.late.is_some()
                && let View::Placed(_, resource, desc) = &view
            {
                let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
                let len = crate::resource::placed_bytes(resource).unwrap_or(1);
                if crate::texture::mapped_bytes(address as *const u8, len as usize) == 0 {
                    LATE[4].fetch_add(1, Relaxed);
                    if flip_requeue() {
                        FLIP_AWAY.fetch_add(1, Relaxed);
                        drop(_made);
                        self.queue_texture(f.index, true, true, crate::frame::current());
                    }
                    continue;
                }
            }
            if let Some(kept) = make(&view, self.at(f.index)) {
                #[cfg(feature = "diagnostics")]
                note_before(f.index, shown, if f.late.is_some() { "shown after its upload" } else { "flip" });
                self.put(f.index);
                self.note_null_kind(f.index, NULL_KIND_OTHER);
                #[cfg(feature = "diagnostics")]
                let was = shown;
                self.quick_is(f.index, 0);
                self.made.set(f.index, f.key);
                self.keep(f.index, kept);
                #[cfg(feature = "diagnostics")]
                if f.late.is_some() && was != 0 {
                    same_bytes(was, f.key);
                }
                if let Some(since) = f.late {
                    late_flipped += 1;
                    let frames = crate::frame::current().saturating_sub(since);
                    let n = LATE[0].fetch_add(1, Relaxed) + 1;
                    let all = LATE[1].fetch_add(frames, Relaxed) + frames;
                    let most = LATE[2].fetch_max(frames, Relaxed).max(frames);
                    if n == 1 || n.is_multiple_of(5000) {
                        tracing::info!(
                            "slots shown after their texture's upload (VICTORY_SHOW_AFTER=1), since the start: {n}, {:.2} frames after they were asked for, the longest {most}; the neutral texture meanwhile in {}; {} not shown any more by then",
                            all as f64 / n as f64,
                            LATE[3].load(Relaxed),
                            LATE[4].load(Relaxed)
                        );
                    }
                } else {
                    flipped += 1;
                }
            }
        }
        FLIPPED[0].fetch_add(flipped as u64, Relaxed);
        flipped + late_flipped
    }

    /// The memory of the texture title slot `index` views is there (again):
    /// see [`HostHeap::texture_slot_gone`].
    pub(crate) fn texture_slot_here(&self, index: u32) {
        let mut away = self.away.lock().unwrap_or_else(|e| e.into_inner());
        if !away.is_empty() {
            away.remove(&index);
        }
    }

    /// Makes host slot `index` null (or neutral stand-in for pending
    /// compressed views) again, as it is before its view is made. Under its
    /// lock ([`Made`]).
    fn unmake(&self, index: u32) {
        self.quick_is(index, 0);
        let Some(key) = self.made.get(index) else {
            return;
        };
        self.made.set(index, 0);
        if key == 0 {
            return;
        }
        let kept = match view_at(key as u32, (key >> 32) as u32) {
            Some(view) => {
                let kept = streaming_fallback(&view, self.at(index), TAKEN_BACK);
                // A neutral stand-in is its own descriptor; without one the
                // fallback made exactly the null `null_for` would.
                self.note_null_kind(index, if kept.is_some() { NULL_KIND_OTHER } else { null_kind_for(&view) });
                kept
            }
            None => {
                null_view(self.at(index));
                self.note_null_kind(index, NULL_KIND_DEFAULT_SRV);
                None
            }
        };
        self.put(index);
        self.clear_twin(index);
        self.write_stride(index, 0);
        self.write_address(index, 0);
        self.keep(index, kept);
    }

    /// [`HostHeap::unmake`], but the slot shows a gray stand-in of its kind
    /// ([`neutral_for`]; a null view for a kind that has none): what a slot
    /// shows while its texture's first upload runs, not black. Under its lock.
    fn unmake_neutral(&self, index: u32) {
        self.quick_is(index, 0);
        let Some(key) = self.made.get(index) else {
            return;
        };
        self.made.set(index, 0);
        if key == 0 {
            return;
        }
        let kept = match view_at(key as u32, (key >> 32) as u32) {
            Some(view) => {
                let kept = neutral_for(&view, self.at(index));
                self.note_null_kind(index, if kept.is_some() { NULL_KIND_OTHER } else { null_kind_for(&view) });
                kept
            }
            None => {
                null_view(self.at(index));
                self.note_null_kind(index, NULL_KIND_DEFAULT_SRV);
                None
            }
        };
        self.put(index);
        self.clear_twin(index);
        self.write_stride(index, 0);
        self.write_address(index, 0);
        self.keep(index, kept);
    }

    /// The slots [`HostHeap::note_buffer`] found stale for slot `index`, with
    /// what they were made from then, become null. None of their locks is
    /// held here; one made from another record meanwhile is left as it is.
    fn unmake_stale(&self, index: u32, stale: Vec<(u32, u64)>) {
        for (slot, key) in stale {
            if slot == index || key == 0 {
                continue;
            }
            let _made = self.made.lock(slot);
            if self.made.get(slot) == Some(key) {
                self.unmake(slot);
            }
        }
    }

    /// Title slot `index` is a table's ([`HostHeap::tabled`]). `read`: a
    /// draw read it through the table and brought what it views up to
    /// date, so the slot leaves the queue of textures picked by index; the
    /// caller makes the host slot in place ([`HostHeap::mirror`]), as the
    /// pass would have, for a shader that picks it by index all the same.
    pub(crate) fn texture_slot_tabled(&self, index: u32, read: bool) {
        self.tabled_in(index, read, crate::frame::current());
    }

    /// [`HostHeap::texture_slot_tabled`] in frame `frame`.
    fn tabled_in(&self, index: u32, read: bool, frame: u64) {
        use std::sync::atomic::Ordering::Relaxed;
        let Some(stamp) = self.tabled.get(index as usize) else {
            return;
        };
        let now = (frame as u32).wrapping_add(1) & !TABLED_READ;
        let old = stamp.load(Relaxed);
        if !read {
            if old & !TABLED_READ != now {
                stamp.store(now, Relaxed);
            }
            return;
        }
        // Once per slot and frame: tables are read by every draw.
        if old != now | TABLED_READ {
            stamp.store(now | TABLED_READ, Relaxed);
            if tabled_out() {
                if self.queued(index) == Some(false) {
                    return;
                }
                let mut textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
                if textures.take_out(index) {
                    TABLED_WRITES[1].fetch_add(1, Relaxed);
                }
            }
        } else if tabled_out() && tabled_reread() && self.queued(index) == Some(true) {
            let mut textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
            if textures.take_out(index) {
                TABLED_WRITES[1].fetch_add(1, Relaxed);
            }
        }
    }

    /// Whether title slot `index` was a table's within the last
    /// [`TABLED_FRAMES`] frames before `frame` (never, if such slots are
    /// to be queued as any other).
    fn tabled_lately(&self, index: u32, frame: u64) -> bool {
        let stamp = self.tabled_stamp(index) & !TABLED_READ;
        let now = (frame as u32).wrapping_add(1) & !TABLED_READ;
        tabled_out() && stamp != 0 && u64::from(now.wrapping_sub(stamp)) <= TABLED_FRAMES
    }

    /// What `tabled` holds for title slot `index`; 0: never a table's.
    fn tabled_stamp(&self, index: u32) -> u32 {
        self.tabled
            .get(index as usize)
            .map_or(0, |s| s.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// The queue's part of a write of title slot `index` in `frame`:
    /// `texture`, whether it now holds a view of a texture the title may
    /// fill; `seen` as for [`HostHeap::note_buffer`].
    fn queue_texture(&self, index: u32, texture: bool, seen: bool, frame: u64) {
        let stamp = if tabled_out() { self.tabled_stamp(index) } else { 0 };
        let now = (frame as u32).wrapping_add(1) & !TABLED_READ;
        // A table's slot lately: the draw that reads it uploads its
        // texture, so its write waits for that draw.
        let lately = stamp != 0 && u64::from(now.wrapping_sub(stamp & !TABLED_READ)) <= TABLED_FRAMES;
        // Made now by a draw of this frame that read it through a table:
        // up to date.
        let read_now = seen && stamp == now | TABLED_READ;
        let want_in = texture && !read_now;
        if want_in {
            if seen && self.queued(index) == Some(true) {
                return;
            }
        } else if self.queued(index) == Some(false) {
            return;
        }
        let mut textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
        if want_in {
            let due = if lately && !seen {
                TABLED_WRITES[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                frame + TABLED_GRACE
            } else {
                0
            };
            textures.written(index, frame, due, seen);
        } else {
            textures.remove(index);
        }
    }

    /// Title slot `index` lies in a table a draw reads or had made afresh:
    /// what it holds is the draw's to make ([`HostHeap::copied_tabled`]).
    pub(crate) fn slot_tabled(&self, index: u32) {
        self.tabled_in(index, false, crate::frame::current());
    }

    /// As [`HostHeap::slot_tabled`], reusing a caller-loaded frame number.
    #[inline]
    pub(crate) fn slot_tabled_at(&self, index: u32, frame: u64) {
        self.tabled_in(index, false, frame);
    }

    /// The title slots that hold buffer views.
    pub(crate) fn buffer_slots(&self) -> Vec<u32> {
        self.buffers.all(|_| true)
    }

    /// Of [`HostHeap::buffer_slots`], those of one of `parts` parts: every
    /// slot is in the same part each time.
    pub(crate) fn buffer_slots_of(&self, part: u32, parts: u32) -> Vec<u32> {
        static RYZEN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *RYZEN.get_or_init(|| crate::switch::on("VICTORY_RYZEN_PREP")) {
            self.buffers.partition(part, parts)
        } else {
            self.buffers.all(|slot| slot % parts == part)
        }
    }

    /// The title slots whose buffer view was written, or went, since the
    /// last call.
    pub(crate) fn buffer_changes(&self) -> Vec<u32> {
        self.changed.take()
    }

    /// Records what title slot `index` now holds for shaders that pick
    /// buffers from the heap: its element stride in the table, and whether
    /// it is a buffer view at all.
    /// `seen`: the slot was not written now, a draw or a pass made its
    /// host slot from what it held.
    /// Returns the title slots whose placed texture view the write made
    /// stale ([`Spans`]), each with the record its host slot is made from:
    /// out of the queue of textures already, their host slots are the
    /// caller's to make null when it has let go of its own slot's lock
    /// ([`HostHeap::unmake_stale`]).
    fn note_buffer(&self, index: u32, view: Option<&View>, seen: bool) -> Vec<(u32, u64)> {
        if self.sampler {
            return Vec::new();
        }
        use std::sync::atomic::Ordering::Relaxed;
        // Measured for the texture side of the same gap (textures a shader
        // picks by a computed index are neither made, if placed, nor
        // uploaded): slots written with a placed texture view, and with a
        // view of a texture object.
        let texture = match view {
            Some(View::Placed(false, resource, _)) if resource[0] != 1 => {
                PLACED_TEXTURE_SLOTS.fetch_add(1, Relaxed);
                true
            }
            Some(View::Shader(r, _)) if crate::resource::buffer_bytes(*r as crate::object::This).is_none() => {
                OBJECT_TEXTURE_SLOTS.fetch_add(1, Relaxed);
                queue_host_textures() || crate::resource::title_fills(*r as crate::object::This)
            }
            _ => false,
        };
        let kind_slot = self.slot_kinds.get(index as usize);
        let prev_kind = kind_slot.map_or(KIND_TEX | KIND_PLACED, |k| k.load(Relaxed));
        if texture {
            if let Some(k) = kind_slot {
                k.fetch_or(KIND_TEX, Relaxed);
            }
            self.queue_texture(index, true, seen, crate::frame::current());
        } else if prev_kind & KIND_TEX != 0 {
            if let Some(k) = kind_slot {
                k.fetch_and(!KIND_TEX, Relaxed);
            }
            self.queue_texture(index, false, seen, crate::frame::current());
        }
        // The memory a placed texture view describes. Not for a slot
        // tables read (thousands of writes a frame, each read by its
        // draw): no pass looks at it, and the same texture's view in a
        // slot shaders pick by index says what it says.
        let placed_view = match view {
            Some(View::Placed(false, resource, desc))
                if resource[0] != 1 && !self.tabled_lately(index, crate::frame::current()) =>
            {
                // (And the level the view starts at: word 4 of a texture
                // view's description, after format, dimension, mapping
                // and a pad.)
                let at = u64::from(desc[10]) | u64::from(desc[11]) << 32;
                let held = crate::resource::placed_bytes_from(resource, crate::resource::first_mip(desc));
                Some((resource, at, desc[4], held.map_or(u64::MAX, |held| at.saturating_add(held))))
            }
            _ => None,
        };
        let stale = if placed_view.is_some() || prev_kind & KIND_PLACED != 0 {
            let mut placed = self.placed.lock().unwrap_or_else(|e| e.into_inner());
            let span = placed_view.and_then(|(resource, start, first, held)| {
                Some((start, start.saturating_add(placed.bytes(resource)?), first, held))
            });
            match span {
                Some((start, end, first, held)) => {
                    if let Some(k) = kind_slot {
                        k.fetch_or(KIND_PLACED, Relaxed);
                    }
                    SPANNED[0].fetch_min(start, Relaxed);
                    SPANNED[1].fetch_max(end, Relaxed);
                    placed.rule = stale_rule();
                    let stale = placed.note(index, start, end, !seen);
                    placed.shows(index, first, held);
                    // (Under the lock of `placed`: a later write of one of
                    // them comes by here before it makes the slot.)
                    stale.into_iter().map(|slot| (slot, self.made.get(slot).unwrap_or(0))).collect()
                }
                None => {
                    if let Some(k) = kind_slot {
                        k.fetch_and(!KIND_PLACED, Relaxed);
                    }
                    placed.forget(index);
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };
        if !stale.is_empty() {
            STALE[0].fetch_add(stale.len() as u64, Relaxed);
            let mut textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
            for &(slot, _) in &stale {
                textures.remove(slot);
            }
        }
        let (stride, kind) = view.map_or((None, 0), view_stride_and_kind);
        self.write_stride(index, stride.unwrap_or(0) | kind);
        self.write_address(index, view.and_then(view_address).unwrap_or(0));
        let was = if stride.is_some() {
            self.buffers.put(index);
            true
        } else {
            self.buffers.remove(index)
        };
        if was {
            self.changed.put(index);
        }
        stale
    }

    /// Writes `word` (stride | format kind) for view-heap slot `index` into
    /// the host's [`victory_shader::emit::SLOT_STRIDES`] table.
    #[inline]
    fn write_stride(&self, index: u32, word: u32) {
        if let Some(table) = &self.strides
            && index < victory_shader::emit::SLOT_STRIDES_COUNT
        {
            table.write_u32(index, word);
        }
    }

    /// Writes a title view address as two dwords at entry `index + 1` of
    /// [`victory_shader::emit::SLOT_VIEW_ADDRESSES`] (entry 0 holds the slot count).
    #[inline]
    fn write_address(&self, index: u32, addr: u64) {
        if let Some(table) = &self.addresses
            && index < victory_shader::emit::SLOT_STRIDES_COUNT
        {
            table.write_u64(index + 1, addr);
        }
    }

    /// Gives back `n` dynamic slots from `first` (an index [`dynamic`]
    /// returned).
    ///
    /// [`dynamic`]: HostHeap::dynamic
    pub(crate) fn release(&self, first: u32, n: u32) {
        let Some(at) = first.checked_sub(self.count) else {
            return;
        };
        let end = at.saturating_add(n).min(self.dynamic) as usize;
        if (at as usize) >= end {
            return;
        }
        let mut for_title = Vec::new();
        {
            let mut guard = self.next.lock().unwrap_or_else(|e| e.into_inner());
            let given = bitmap_clear(&mut guard.1, at as usize, end - at as usize);
            let kept = self
                .split
                .as_ref()
                .map_or(0, |split| split.keep_released(&mut guard.1, at as usize, end, &mut for_title));
            let net = given.saturating_sub(kept);
            if net > 0 {
                self.free.fetch_add(net, std::sync::atomic::Ordering::Relaxed);
                self.too_long.store(u32::MAX, std::sync::atomic::Ordering::Relaxed);
            }
        }
        if let Some(split) = &self.split
            && !for_title.is_empty()
        {
            SPLIT_STATS[2].fetch_add(for_title.len() as u64, std::sync::atomic::Ordering::Relaxed);
            for (index, handle) in split.take_handles(self.count, &for_title) {
                SPLIT_STATS[4].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                self.mirror(index, handle, false);
            }
        }
    }

    /// Gives back many dynamic slot ranges of this heap under a single lock.
    pub(crate) fn release_many(&self, ranges: &[(usize, u32, u32)]) {
        if ranges.is_empty() {
            return;
        }
        let mut for_title = Vec::new();
        {
            let mut guard = self.next.lock().unwrap_or_else(|e| e.into_inner());
            let mut given = 0u32;
            for &(_, first, n) in ranges {
                let Some(at) = first.checked_sub(self.count) else {
                    continue;
                };
                let end = at.saturating_add(n).min(self.dynamic) as usize;
                if (at as usize) < end {
                    let cleared = bitmap_clear(&mut guard.1, at as usize, end - at as usize);
                    let kept = self
                        .split
                        .as_ref()
                        .map_or(0, |split| split.keep_released(&mut guard.1, at as usize, end, &mut for_title));
                    given += cleared.saturating_sub(kept);
                }
            }
            if given > 0 {
                self.free.fetch_add(given, std::sync::atomic::Ordering::Relaxed);
                self.too_long.store(u32::MAX, std::sync::atomic::Ordering::Relaxed);
            }
        }
        if let Some(split) = &self.split
            && !for_title.is_empty()
        {
            SPLIT_STATS[2].fetch_add(for_title.len() as u64, std::sync::atomic::Ordering::Relaxed);
            for (index, handle) in split.take_handles(self.count, &for_title) {
                SPLIT_STATS[4].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                self.mirror(index, handle, false);
            }
        }
    }

    /// Makes slot `index` (a dynamic one) from `view`; a null view if the
    /// host cannot.
    pub(crate) fn make_at(&self, index: u32, view: &View) {
        if let Some(old) = self.make_at_inner(index, view) {
            crate::host::retire_resource(old);
        }
    }

    /// As [`HostHeap::make_at`], deferring any replaced COM resource retirement
    /// into `batch` so the caller flushes all retirements in one lock.
    pub(crate) fn make_at_into(&self, index: u32, view: &View, batch: &mut TableBatch) {
        if let Some(old) = self.make_at_inner(index, view) {
            batch.retired.push(old);
        }
    }

    fn make_at_inner(&self, index: u32, view: &View) -> Option<ID3D12Resource> {
        let can_reuse = staged(self.sampler, 0).is_some();
        let (kept, twin_same) = match make_twinned_ex(view, self.at(index), self.twin(index), can_reuse) {
            Some(m) => (Some(m.kept), m.twin_same),
            None => (None, false),
        };
        if kept.is_none() {
            null_for(view, self.at(index));
        }
        self.put(index);
        self.twin_made_from(index, kept.is_some() && twinned(view), twin_same);
        self.write_stride(
            index,
            if kept.is_some() {
                view_stride_word(view)
            } else {
                0
            },
        );
        self.write_address(
            index,
            if kept.is_some() {
                view_address(view).unwrap_or(0)
            } else {
                0
            },
        );
        self.replace_kept(index, kept.flatten())
    }

    /// Makes slot `index` (a dynamic one) the view the record `words` names,
    /// from this thread's descriptor of it if the recording `recording` has
    /// made one, else as [`HostHeap::make_at`] does, and keeps that
    /// ([`ListViews`]). What is known of the record in this recording;
    /// `None` (the slot is not made): not a view kept so.
    #[allow(dead_code)]
    pub(crate) fn make_listed(&self, recording: u64, words: [u32; 3], index: u32) -> Option<Listed> {
        let mut batch = TableBatch::default();
        let out = self.make_listed_into(recording, words, index, None, None, false, 0, &mut batch);
        self.flush_table_batch(&mut batch);
        out.map(|(listed, _, _, _)| listed)
    }

    /// As [`HostHeap::make_listed`], queueing descriptor copies and retired
    /// resources into `batch`. Returns `(listed, view, handled, cache_hit)`.
    /// For cached buffer SRVs in `buf_made`, refreshes the cached `Shadow`
    /// directly using `list.buf_epoch()` and updates `listed.ready` in place
    /// without cloning `View`, re-looking up `shadow::find`, or taking a second
    /// `LIST_VIEWS` lookup (`handled == true`). Otherwise clones `View` when
    /// the caller needs to run `readable`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn make_listed_into(
        &self,
        recording: u64,
        words: [u32; 3],
        index: u32,
        list: Option<&crate::host::HostList>,
        used_kind: Option<victory_shader::native::ResourceType>,
        in_selected: bool,
        tested_depth: usize,
        batch: &mut TableBatch,
    ) -> Option<(Listed, Option<View>, bool, bool)> {
        if self.sampler {
            return None;
        }
        LIST_VIEWS.with(|views| {
            let mut views = views.borrow_mut();
            if views.is_none() {
                *views = Some(ListViews::new()?);
            }
            let views = views.as_mut()?;
            let keep = list_views_keep();
            let buf_epoch = BUFFER_VIEW_EPOCH.load(std::sync::atomic::Ordering::Acquire);
            let tex_epoch = TEXTURE_VIEW_EPOCH.load(std::sync::atomic::Ordering::Acquire);
            let cur_frame = crate::frame::current();
            if views.recording != recording {
                views.recording = recording;
                if !keep {
                    views.made.clear();
                    views.made_next = ListViews::BUFFER_SLOTS;
                    views.tex_epoch = tex_epoch;
                    views.tex_frame = cur_frame;
                    views.buf_made.clear();
                    views.buf_next = 0;
                    views.buf_epoch = buf_epoch;
                } else if batch.srcs.is_empty() {
                    let tex_slots = ListViews::SLOTS - ListViews::BUFFER_SLOTS;
                    if views.made_next >= ListViews::BUFFER_SLOTS + tex_slots * 3 / 4
                        || cur_frame.saturating_sub(views.tex_frame) >= 120
                    {
                        views.made.clear();
                        views.made_next = ListViews::BUFFER_SLOTS;
                        views.tex_epoch = tex_epoch;
                        views.tex_frame = cur_frame;
                    }
                    if views.buf_next >= ListViews::BUFFER_SLOTS * 3 / 4 {
                        views.buf_made.clear();
                        views.buf_next = 0;
                        views.buf_epoch = buf_epoch;
                    }
                }
            }
            let mut buf_stale = keep && views.buf_epoch != buf_epoch;
            if buf_stale && batch.srcs.is_empty() {
                views.buf_made.clear();
                views.buf_next = 0;
                views.buf_epoch = buf_epoch;
                buf_stale = false;
            }
            let mut tex_stale = keep && views.tex_epoch != tex_epoch;
            if tex_stale && batch.srcs.is_empty() {
                views.made.clear();
                views.made_next = ListViews::BUFFER_SLOTS;
                views.tex_epoch = tex_epoch;
                views.tex_frame = cur_frame;
                tex_stale = false;
            }
            let twins = self.twins.get(index as usize).is_some();
            let list_epoch = list.map_or(0, crate::host::HostList::epoch);
            let list_buf_epoch = list.map_or(0, crate::host::HostList::buf_epoch);
            let mut emit = |made: &mut ListView,
                            slot_at: u32,
                            step: usize,
                            start: usize,
                            hit: bool|
             -> (Listed, Option<View>, bool, bool) {
                #[cfg(feature = "diagnostics")]
                if let Some(written) = self.written.get(index as usize) {
                    written.store(crate::host::coarse_ms() as u32, std::sync::atomic::Ordering::Relaxed);
                }
                batch.dsts.push(self.cpu(index));
                batch.srcs.push(D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start + slot_at as usize * step });
                if made.twin && twins {
                    #[cfg(feature = "diagnostics")]
                    if let Some(written) = self.written.get((self.raw + index) as usize) {
                        written.store(crate::host::coarse_ms() as u32, std::sync::atomic::Ordering::Relaxed);
                    }
                    let twin_slot = if made.twin_same { slot_at } else { slot_at + 1 };
                    batch.dsts.push(self.cpu(self.raw + index));
                    batch.srcs.push(D3D12_CPU_DESCRIPTOR_HANDLE {
                        ptr: start + twin_slot as usize * step,
                    });
                    self.twins[index as usize].store(true, std::sync::atomic::Ordering::Relaxed);
                } else if twins {
                    self.clear_twin_into(index, batch);
                }
                self.write_stride(index, made.stride_word);
                self.write_address(index, made.address);
                if let Some(old) = self.replace_kept_ref(index, made.kept.as_ref()) {
                    batch.retired.push(old);
                }
                let kind = used_kind.or_else(|| in_selected.then_some(made.listed.kind).flatten());
                let ready_epoch = if made.is_buf { list_buf_epoch } else { list_epoch };
                if let Some(kind) = kind {
                    let is_srv = kind == victory_shader::native::ResourceType::Srv;
                    if is_srv
                        && ready_epoch != 0
                        && made.listed.ready.0 == ready_epoch
                        && (made.is_buf || made.listed.ready.1 == tested_depth)
                    {
                        return (made.listed, None, made.is_buf, hit);
                    }
                    if is_srv
                        && made.is_buf
                        && let Some(list) = list
                    {
                        if let Some((shadow, addr, len)) = &made.buf_copy {
                            shadow.refresh(list, *addr, *len);
                        }
                        made.listed.ready = (ready_epoch, 0, false);
                        return (made.listed, None, true, hit);
                    }
                    return (made.listed, Some(made.view.clone()), false, hit);
                }
                (made.listed, None, made.is_buf, hit)
            };
            let (step, start) = (views.step, views.start);
            if keep
                && !buf_stale
                && let Some(made) = views.buf_made.get_mut(&words)
            {
                if twins && !made.twin_built && twinned(&made.view) {
                    return None;
                }
                if made.listed_recording != recording {
                    made.listed.ready = (0, 0, false);
                    made.listed.tabled = None;
                    made.listed_recording = recording;
                }
                let slot_at = made.at;
                return Some(emit(made, slot_at, step, start, true));
            }
            if !tex_stale {
                let stale_tex = views
                    .made
                    .get(&words)
                    .is_some_and(|m| m.kept_tex.as_ref().is_some_and(|(t, g)| {
                        t.view_gen.load(std::sync::atomic::Ordering::Acquire) != *g
                    }));
                if stale_tex {
                    views.made.remove(&words);
                } else if let Some(made) = views.made.get_mut(&words) {
                    if twins && !made.twin_built && twinned(&made.view) {
                        return None;
                    }
                    if made.listed_recording != recording {
                        made.listed.ready = (0, 0, false);
                        made.listed.tabled = None;
                        made.listed_recording = recording;
                    }
                    let slot_at = made.at;
                    return Some(emit(made, slot_at, step, start, true));
                }
            }
            let view = super::view_at(words[1], words[2])?;
            // (A constant buffer's bytes are copied for each draw.)
            if matches!(view, View::Constant(..)) {
                return None;
            }
            let is_buf = is_buffer_view(&view);
            let persist_buf = keep && is_buf;
            if (persist_buf && buf_stale) || (!persist_buf && tex_stale) {
                // Earlier slots of this same table already reference `views.slot(...)` in `batch.srcs`;
                // fall back to `make_at_into` for this stale half until `flush_table_batch` drains `batch`.
                return None;
            }
            // Only allocate and create raw twins when the target shader heap actually
            // carries a raw-twin half (`!self.twins.is_empty()`): on NVIDIA (`raw_twins=false`),
            // this eliminates ~29,000 wasted raw twin creations/frame and doubles cache capacity.
            let need_twin = twins && twinned(&view);
            let slots_needed = if need_twin { 2u32 } else { 1u32 };
            let at = if persist_buf {
                if views.buf_next + slots_needed > ListViews::BUFFER_SLOTS {
                    return None;
                }
                views.buf_next
            } else {
                if views.made_next + slots_needed > ListViews::SLOTS {
                    return None;
                }
                views.made_next
            };
            let made_view =
                make_twinned_ex(&view, views.slot(at), need_twin.then(|| views.slot(at + 1)), true)?;
            if persist_buf {
                views.buf_next += if need_twin && !made_view.twin_same { 2 } else { 1 };
            } else {
                views.made_next += if need_twin && !made_view.twin_same { 2 } else { 1 };
            }
            let stride_word = view_stride_word(&view);
            let address = view_address(&view).unwrap_or(0);
            let buf_copy = if is_buf {
                made_view.buf.or_else(|| buffer_copy(&view))
            } else {
                None
            };
            let listed = Listed {
                kind: crate::draw::view_kind(&view),
                texture: is_texture_view(&view),
                ready: (0, 0, false),
                tabled: None,
            };
            let mut entry = ListView {
                view,
                at,
                twin: need_twin,
                twin_built: need_twin,
                twin_same: made_view.twin_same,
                is_buf,
                stride_word,
                address,
                buf_copy,
                kept: made_view.kept,
                kept_tex: made_view.tex,
                listed,
                listed_recording: recording,
            };
            let result = emit(&mut entry, at, step, start, false);
            if persist_buf {
                views.buf_made.insert(words, entry);
            } else {
                views.made.insert(words, entry);
            }
            Some(result)
        })
    }

    /// Copies all queued [`ListViews`] descriptors (coalescing contiguous
    /// destination and source runs into multi-descriptor ranges) and stages
    /// replaced COM resources into the thread-local retirement buffer.
    pub(crate) fn flush_table_batch(&self, batch: &mut TableBatch) {
        if !batch.dsts.is_empty() {
            if let Some(host) = host() {
                let n = batch.dsts.len();
                if n == 1 {
                    // SAFETY: valid descriptor handles in our heaps.
                    unsafe {
                        host.device.CopyDescriptorsSimple(
                            1,
                            batch.dsts[0],
                            batch.srcs[0],
                            D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                        );
                    }
                } else {
                    let step = self.step as usize;
                    batch.dst_starts.clear();
                    batch.dst_sizes.clear();
                    batch.src_starts.clear();
                    batch.src_sizes.clear();
                    for &d in &batch.dsts {
                        if let (Some(&last), Some(sz)) = (batch.dst_starts.last(), batch.dst_sizes.last_mut())
                            && d.ptr == last.ptr + (*sz as usize) * step
                        {
                            *sz += 1;
                        } else {
                            batch.dst_starts.push(d);
                            batch.dst_sizes.push(1);
                        }
                    }
                    for &s in &batch.srcs {
                        if let (Some(&last), Some(sz)) = (batch.src_starts.last(), batch.src_sizes.last_mut())
                            && s.ptr == last.ptr + (*sz as usize) * step
                        {
                            *sz += 1;
                        } else {
                            batch.src_starts.push(s);
                            batch.src_sizes.push(1);
                        }
                    }
                    if batch.dst_starts.len() == 1 && batch.src_starts.len() == 1 {
                        // SAFETY: single contiguous source and destination descriptor run of `n` descriptors.
                        unsafe {
                            host.device.CopyDescriptorsSimple(
                                n as u32,
                                batch.dst_starts[0],
                                batch.src_starts[0],
                                D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                            );
                        }
                    } else {
                        // SAFETY: `dst_starts`/`dst_sizes` and `src_starts`/`src_sizes` sum to `n` valid descriptors.
                        unsafe {
                            host.device.CopyDescriptors(
                                batch.dst_starts.len() as u32,
                                batch.dst_starts.as_ptr(),
                                Some(batch.dst_sizes.as_ptr()),
                                batch.src_starts.len() as u32,
                                batch.src_starts.as_ptr(),
                                Some(batch.src_sizes.as_ptr()),
                                D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                            );
                        }
                    }
                }
            }
            batch.dsts.clear();
            batch.srcs.clear();
        }
        batch.cbv_used = 0;
        cbv_stage_next_batch();
        if !batch.retired.is_empty() {
            crate::host::retire_resources_batched(&mut batch.retired);
        }
    }

    /// Makes slot `index` read nothing: a null view, or a plain sampler.
    pub(crate) fn make_null(&self, index: u32) {
        if let Some(old) = self.make_null_inner(index) {
            crate::host::retire_resource(old);
        }
    }

    /// Makes view slot `index` a null buffer SRV (`copy_null_buffer_view`) and
    /// retires its kept resource (#910: avoids writing a null 2D texture SRV
    /// over a stale buffer slot).
    fn make_null_buffer(&self, index: u32) {
        #[cfg(feature = "diagnostics")]
        if let Some(written) = self.written.get(index as usize) {
            written.store(
                crate::host::coarse_ms() as u32,
                std::sync::atomic::Ordering::Relaxed,
            );
        }
        copy_null_buffer_view(self.cpu(index));
        self.note_null_kind(index, NULL_KIND_BUF_SRV);
        self.write_stride(index, 0);
        self.write_address(index, 0);
        self.clear_twin(index);
        if let Some(old) = self.replace_kept(index, None) {
            crate::host::retire_resource(old);
        }
    }

    /// As [`HostHeap::make_null`], batching descriptor copies (coalescing
    /// consecutive null slots across [`NULL_RUN`]) and COM resource retirements
    /// into `batch`.
    pub(crate) fn make_null_into(&self, index: u32, batch: &mut TableBatch) {
        if !self.sampler
            && let Some(nulls) = null_descriptors()
        {
            #[cfg(feature = "diagnostics")]
            if let Some(written) = self.written.get(index as usize) {
                written.store(crate::host::coarse_ms() as u32, std::sync::atomic::Ordering::Relaxed);
            }
            let dst = self.cpu(index);
            let null_base = nulls.view.ptr;
            let null_last = null_base + (NULL_RUN - 1) * nulls.step;
            let src = match (batch.dsts.last(), batch.srcs.last()) {
                (Some(prev_dst), Some(prev_src))
                    if dst.ptr == prev_dst.ptr + self.step as usize
                        && prev_src.ptr >= null_base
                        && prev_src.ptr < null_last =>
                {
                    D3D12_CPU_DESCRIPTOR_HANDLE { ptr: prev_src.ptr + nulls.step }
                }
                _ => nulls.view,
            };
            batch.dsts.push(dst);
            batch.srcs.push(src);
            self.note_null_kind(index, NULL_KIND_DEFAULT_SRV);
            self.write_stride(index, 0);
            self.write_address(index, 0);
            self.clear_twin_into(index, batch);
            if let Some(old) = self.replace_kept(index, None) {
                batch.retired.push(old);
            }
            return;
        }
        if let Some(old) = self.make_null_inner(index) {
            batch.retired.push(old);
        }
    }

    fn make_null_inner(&self, index: u32) -> Option<ID3D12Resource> {
        if self.sampler {
            self.null_sampler(index);
        } else {
            if let (Some(nulls), Some(host)) = (null_descriptors(), host()) {
                #[cfg(feature = "diagnostics")]
                if let Some(written) = self.written.get(index as usize) {
                    written.store(crate::host::coarse_ms() as u32, std::sync::atomic::Ordering::Relaxed);
                }
                // SAFETY: destination is a live view-heap slot; source is our static CPU-only null view.
                unsafe {
                    host.device.CopyDescriptorsSimple(
                        1,
                        self.cpu(index),
                        nulls.view,
                        D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    );
                }
            } else {
                null_view(self.at(index));
                self.put(index);
            }
            self.note_null_kind(index, NULL_KIND_DEFAULT_SRV);
            self.write_stride(index, 0);
            self.write_address(index, 0);
        }
        self.clear_twin(index);
        self.replace_kept(index, None)
    }

    /// Where the raw twin of slot `index` is made.
    fn twin(&self, index: u32) -> Option<D3D12_CPU_DESCRIPTOR_HANDLE> {
        (index < self.twins.len() as u32).then(|| staged(self.sampler, 1).unwrap_or_else(|| self.cpu(self.raw + index)))
    }

    /// The raw twin of slot `index` was made by this thread ([`make_twinned_ex`]),
    /// or is a null view if it was not.
    fn twin_made(&self, index: u32, made: bool) {
        self.twin_made_from(index, made, false);
    }

    /// As [`HostHeap::twin_made`]; when `same` is true, copies the twin from
    /// staging slot 0 (identical to the main descriptor) instead of slot 1.
    fn twin_made_from(&self, index: u32, made: bool, same: bool) {
        if !made {
            return self.clear_twin(index);
        }
        if let Some(shown) = self.twins.get(index as usize) {
            if self.twin(index).is_some() {
                self.copy_to(self.raw + index, u32::from(!same));
            }
            shown.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// The raw twin of slot `index` is a null view again.
    fn clear_twin(&self, index: u32) {
        if let Some(made) = self.twins.get(index as usize)
            && made.swap(false, std::sync::atomic::Ordering::Relaxed)
        {
            if let (Some(nulls), Some(host)) = (null_descriptors(), host()) {
                #[cfg(feature = "diagnostics")]
                if let Some(written) = self.written.get((self.raw + index) as usize) {
                    written.store(crate::host::coarse_ms() as u32, std::sync::atomic::Ordering::Relaxed);
                }
                // SAFETY: destination is a live view-heap slot; source is our static CPU-only null buffer view.
                unsafe {
                    host.device.CopyDescriptorsSimple(
                        1,
                        self.cpu(self.raw + index),
                        nulls.buffer,
                        D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    );
                }
            } else {
                null_buffer_view(self.at(self.raw + index));
                self.put(self.raw + index);
            }
        }
    }

    /// As [`HostHeap::clear_twin`], appending the copy into `batch` when possible.
    fn clear_twin_into(&self, index: u32, batch: &mut TableBatch) {
        if let Some(made) = self.twins.get(index as usize)
            && made.swap(false, std::sync::atomic::Ordering::Relaxed)
        {
            if let Some(nulls) = null_descriptors() {
                #[cfg(feature = "diagnostics")]
                if let Some(written) = self.written.get((self.raw + index) as usize) {
                    written.store(crate::host::coarse_ms() as u32, std::sync::atomic::Ordering::Relaxed);
                }
                batch.dsts.push(self.cpu(self.raw + index));
                batch.srcs.push(nulls.buffer);
            } else {
                null_buffer_view(self.at(self.raw + index));
                self.put(self.raw + index);
            }
        }
    }

    /// Slot `index` now views `resource` (or nothing of the host's).
    fn keep(&self, index: u32, resource: Option<ID3D12Resource>) {
        // A running submission may still read the old resource through
        // this slot.
        if let Some(old) = self.replace_kept(index, resource) {
            crate::host::retire_resource(old);
        }
    }

    /// Whether slot `index` already holds `resource` (or is out of range), seen
    /// without taking its slot mutex ([`HostHeap::kept_raw`]).
    #[inline]
    fn keeps(&self, index: u32, resource: Option<&ID3D12Resource>) -> bool {
        self.kept_raw.get(index as usize).is_none_or(|seen| {
            seen.load(std::sync::atomic::Ordering::Relaxed) == resource.map_or(0, raw_of)
        })
    }

    /// Replaces slot `index`'s retained resource with `resource` and returns
    /// the previously held resource if replaced (without locking when the raw
    /// COM pointer already matches).
    fn replace_kept(&self, index: u32, resource: Option<ID3D12Resource>) -> Option<ID3D12Resource> {
        if self.keeps(index, resource.as_ref()) {
            return None;
        }
        let slot = self.kept.get(index as usize)?;
        let mut slot = slot.lock().unwrap_or_else(|e| e.into_inner());
        // The same again: nothing to retire.
        if slot.as_ref().map(raw_of) == resource.as_ref().map(raw_of) {
            return None;
        }
        self.kept_raw[index as usize].store(
            resource.as_ref().map_or(0, raw_of),
            std::sync::atomic::Ordering::Relaxed,
        );
        std::mem::replace(&mut *slot, resource)
    }

    /// Holds `resource` in slot `index` and returns the previously held
    /// resource if replaced (without locking or cloning when the raw COM
    /// pointer already matches).
    fn replace_kept_ref(&self, index: u32, resource: Option<&ID3D12Resource>) -> Option<ID3D12Resource> {
        if self.keeps(index, resource) {
            return None;
        }
        let slot = self.kept.get(index as usize)?;
        let mut slot = slot.lock().unwrap_or_else(|e| e.into_inner());
        // The same again: nothing to clone or retire.
        if slot.as_ref().map(raw_of) == resource.map(raw_of) {
            return None;
        }
        self.kept_raw[index as usize].store(
            resource.map_or(0, raw_of),
            std::sync::atomic::Ordering::Relaxed,
        );
        std::mem::replace(&mut *slot, resource.cloned())
    }

    /// As [`HostHeap::keep`], borrowing `resource` so a slot that already
    /// holds the same COM object returns without cloning (`AddRef`/`Release`).
    fn keep_ref(&self, index: u32, resource: Option<&ID3D12Resource>) {
        if let Some(old) = self.replace_kept_ref(index, resource) {
            crate::host::retire_resource(old);
        }
    }

    /// As [`HostHeap::keep_ref`], buffering replaced COM references into the
    /// thread-local retirement queue (avoiding global `RETIRED` mutex contention
    /// on hot root SRV/UAV slot writes).
    fn keep_ref_batched(&self, index: u32, resource: Option<&ID3D12Resource>) {
        if let Some(old) = self.replace_kept_ref(index, resource) {
            crate::host::retire_resource_batched(old);
        }
    }

    /// What slot `index` views.
    fn kept_in(&self, index: u32) -> Option<ID3D12Resource> {
        self.kept.get(index as usize)?.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Makes slot `index` (a dynamic one) a raw buffer view of `len` bytes
    /// of `buffer` from byte `offset` (a multiple of 16): a root SRV with a
    /// size, whose reads past it return zeros instead of reaching whatever
    /// the host placed after the buffer.
    pub(crate) fn raw_at(&self, index: u32, buffer: &ID3D12Resource, offset: u64, len: u64) {
        // SAFETY: live buffer borrowed from caller.
        let buffer_gpu = unsafe { buffer.GetGPUVirtualAddress() };
        self.raw_at_inner(index, buffer, buffer_gpu, None, offset, len);
    }

    /// As [`HostHeap::raw_at`], reusing the caller's cached `buffer_gpu` and
    /// `buffer_width` (e.g. `Shadow::base_gpu()` and `Shadow::width()`) to skip
    /// `GetGPUVirtualAddress()` and `GetDesc()` COM calls on the hot draw path.
    pub(crate) fn raw_at_gpu(
        &self,
        index: u32,
        buffer: &ID3D12Resource,
        buffer_gpu: u64,
        buffer_width: u64,
        offset: u64,
        len: u64,
    ) {
        self.raw_at_inner(index, buffer, buffer_gpu, Some(buffer_width), offset, len);
    }

    fn raw_at_inner(
        &self,
        index: u32,
        buffer: &ID3D12Resource,
        buffer_gpu: u64,
        buffer_width: Option<u64>,
        offset: u64,
        len: u64,
    ) {
        let Some(host) = host() else { return };
        let Some(range) = raw_view_range(buffer, buffer_width, offset, len, &RAW_SRV_CUTS) else {
            self.null_raw_at(index);
            return;
        };
        if let Some(src) = raw_view_cached_gpu(host, buffer, buffer_gpu, range.first * 4, range.elements, false) {
            #[cfg(feature = "diagnostics")]
            if let Some(written) = self.written.get(index as usize) {
                written.store(crate::host::coarse_ms() as u32, std::sync::atomic::Ordering::Relaxed);
            }
            // SAFETY: valid CPU descriptor handle in thread-local cache and target slot in `self`.
            unsafe {
                host.device.CopyDescriptorsSimple(
                    1,
                    self.cpu(index),
                    src,
                    D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                );
            }
        } else {
            let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_SRV {
                        FirstElement: range.first,
                        NumElements: range.elements,
                        StructureByteStride: 0,
                        Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                    },
                },
            };
            // A slot of our heap and a live buffer covering the range; by
            // byte offset where the device has it (`crate::byteviews`).
            crate::byteviews::srv(&host.device, buffer, &desc, 4, self.at(index));
            self.put(index);
        }
        // (Bound by its handle, not read by index.)
        self.clear_twin(index);
        self.write_stride(index, 1);
        self.write_address(index, 0);
        self.keep_ref_batched(index, Some(buffer));
    }

    /// Makes slot `index` (a dynamic one) a raw buffer view that reads
    /// zeros.
    pub(crate) fn null_raw_at(&self, index: u32) {
        null_buffer_view(self.at(index));
        self.put(index);
        self.clear_twin(index);
        self.write_stride(index, 0);
        self.write_address(index, 0);
        self.keep_ref_batched(index, None);
    }

    /// Makes slot `index` (a dynamic one) a raw unordered access view of
    /// `len` bytes of `buffer` from byte `offset` (a multiple of 16): a
    /// root UAV with a size, whose accesses past it do nothing instead of
    /// reaching whatever the host placed after the buffer.
    pub(crate) fn raw_uav_at(&self, index: u32, buffer: &ID3D12Resource, offset: u64, len: u64) {
        // SAFETY: live buffer borrowed from caller.
        let buffer_gpu = unsafe { buffer.GetGPUVirtualAddress() };
        self.raw_uav_at_inner(index, buffer, buffer_gpu, None, offset, len);
    }

    /// As [`HostHeap::raw_uav_at`], reusing the caller's cached `buffer_gpu`
    /// and `buffer_width` to skip `GetGPUVirtualAddress()` and `GetDesc()` COM calls.
    pub(crate) fn raw_uav_at_gpu(
        &self,
        index: u32,
        buffer: &ID3D12Resource,
        buffer_gpu: u64,
        buffer_width: u64,
        offset: u64,
        len: u64,
    ) {
        self.raw_uav_at_inner(index, buffer, buffer_gpu, Some(buffer_width), offset, len);
    }

    fn raw_uav_at_inner(
        &self,
        index: u32,
        buffer: &ID3D12Resource,
        buffer_gpu: u64,
        buffer_width: Option<u64>,
        offset: u64,
        len: u64,
    ) {
        let Some(host) = host() else { return };
        let Some(range) = raw_view_range(buffer, buffer_width, offset, len, &RAW_UAV_CUTS) else {
            self.null_raw_uav_at(index);
            return;
        };
        if let Some(src) = raw_view_cached_gpu(host, buffer, buffer_gpu, range.first * 4, range.elements, true) {
            #[cfg(feature = "diagnostics")]
            if let Some(written) = self.written.get(index as usize) {
                written.store(crate::host::coarse_ms() as u32, std::sync::atomic::Ordering::Relaxed);
            }
            // SAFETY: valid CPU descriptor handle in thread-local cache and target slot in `self`.
            unsafe {
                host.device.CopyDescriptorsSimple(
                    1,
                    self.cpu(index),
                    src,
                    D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                );
            }
        } else {
            let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_UAV {
                        FirstElement: range.first,
                        NumElements: range.elements,
                        StructureByteStride: 0,
                        CounterOffsetInBytes: 0,
                        Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                    },
                },
            };
            // SAFETY: a slot of our heap and a live buffer covering the range.
            unsafe {
                host.device.CreateUnorderedAccessView(
                    buffer,
                    None::<&ID3D12Resource>,
                    Some(&desc),
                    self.at(index),
                )
            };
            self.put(index);
        }
        self.clear_twin(index);
        self.write_stride(index, 1);
        self.write_address(index, 0);
        self.keep_ref_batched(index, Some(buffer));
    }

    /// Makes slot `index` (a dynamic one) a raw unordered access view of
    /// nothing: reads give zeros, writes are dropped.
    pub(crate) fn null_raw_uav_at(&self, index: u32) {
        let Some(host) = host() else { return };
        let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_UAV {
                    NumElements: 1,
                    Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                    ..Default::default()
                },
            },
        };
        // SAFETY: a slot of our heap; a null resource is allowed with a desc.
        unsafe {
            host.device.CreateUnorderedAccessView(
                None::<&ID3D12Resource>,
                None::<&ID3D12Resource>,
                Some(&desc),
                self.at(index),
            )
        };
        self.put(index);
        self.clear_twin(index);
        self.write_stride(index, 0);
        self.write_address(index, 0);
        self.keep_ref_batched(index, None);
    }

    /// The shader-visible handle of slot `index`.
    #[inline]
    pub(crate) fn gpu_handle(&self, index: u32) -> D3D12_GPU_DESCRIPTOR_HANDLE {
        D3D12_GPU_DESCRIPTOR_HANDLE {
            ptr: self.gpu + u64::from(index) * u64::from(self.step),
        }
    }

    /// Makes slot `index` (a dynamic one) a constant buffer view of host
    /// memory, `size` bytes at `gpu` of `buffer`, which the slot holds.
    ///
    /// The list holds it too, until it is reset; the slot shows it until it
    /// is made again, and a shader that picks the slot by an index it
    /// computes from wrong data reads it through there. The list's scratch
    /// chunks go back to the pool and are freed past its limit: session n02
    /// lost the device to a page fault in the memory of three freed ones.
    /// `VICTORY_SLOT_HOLDS=0`: only the list holds it, as before.
    pub(crate) fn constant_at(&self, index: u32, buffer: &ID3D12Resource, gpu: u64, size: u32) {
        let Some((host, holds)) = constant_host_and_holds() else { return };
        // SAFETY: a live buffer that holds the range.
        let buffer_gpu = unsafe { buffer.GetGPUVirtualAddress() };
        if let Some(old) = self.write_constant_slot(host, buffer, buffer_gpu, holds.then_some(buffer), index, gpu, size) {
            crate::host::retire_resource(old);
        }
    }

    /// As [`HostHeap::constant_at`], batching descriptor copies (when the heap
    /// has no raw twins) and deferring replaced COM resource retirement into `batch`.
    pub(crate) fn constant_at_into(
        &self,
        index: u32,
        buffer: &ID3D12Resource,
        gpu: u64,
        size: u32,
        batch: &mut TableBatch,
    ) {
        let Some((host, holds)) = constant_host_and_holds() else { return };
        if self.twins.is_empty() && view_copy_on() {
            let aligned = constant_bytes(size);
            let src = match cbv_stage_resolve(host, gpu, aligned, &mut batch.cbv_used) {
                CbvResolve::Ready(h) => Some(h),
                CbvResolve::NeedFlush => {
                    self.flush_table_batch(batch);
                    match cbv_stage_resolve(host, gpu, aligned, &mut batch.cbv_used) {
                        CbvResolve::Ready(h) => Some(h),
                        _ => None,
                    }
                }
                CbvResolve::Unavailable => None,
            };
            if let Some(src) = src {
                #[cfg(feature = "diagnostics")]
                if let Some(written) = self.written.get(index as usize) {
                    written.store(crate::host::coarse_ms() as u32, std::sync::atomic::Ordering::Relaxed);
                }
                batch.dsts.push(self.cpu(index));
                batch.srcs.push(src);
                self.write_stride(index, 0);
                self.write_address(index, 0);
                if let Some(old) = self.replace_kept_ref(index, holds.then_some(buffer)) {
                    batch.retired.push(old);
                }
                return;
            }
        }
        // SAFETY: a live buffer that holds the range.
        let buffer_gpu = unsafe { buffer.GetGPUVirtualAddress() };
        if let Some(old) = self.write_constant_slot(host, buffer, buffer_gpu, holds.then_some(buffer), index, gpu, size) {
            batch.retired.push(old);
        }
    }

    /// Batched [`HostHeap::constant_at`] for multiple `(index, gpu, size)` slots
    /// backed by the same `buffer`: stages up to [`CBV_STAGE_SLOTS`] CBVs into a
    /// thread-local CPU heap and flushes each chunk with a single `CopyDescriptors`
    /// call when the heap has no raw twins, and retires replaced COM references
    /// in one batch lock.
    pub(crate) fn constant_at_batch(&self, buffer: &ID3D12Resource, slots: &[(u32, u64, u32)]) {
        if slots.is_empty() {
            return;
        }
        let Some((host, holds)) = constant_host_and_holds() else { return };
        let keep = holds.then_some(buffer);
        let mut retired = Vec::new();
        if self.twins.is_empty()
            && slots.len() > 1
            && view_copy_on()
            && let Some((stage_start, stage_step)) = cbv_stage_base()
        {
            let src_start = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: stage_start };
            let mut dsts = [D3D12_CPU_DESCRIPTOR_HANDLE::default(); CBV_STAGE_SLOTS as usize];
            for chunk in slots.chunks(CBV_STAGE_SLOTS as usize) {
                for (k, &(index, gpu, size)) in chunk.iter().enumerate() {
                    let src = D3D12_CPU_DESCRIPTOR_HANDLE {
                        ptr: stage_start + k * stage_step,
                    };
                    let desc = D3D12_CONSTANT_BUFFER_VIEW_DESC {
                        BufferLocation: gpu,
                        SizeInBytes: constant_bytes(size),
                    };
                    // SAFETY: thread-local CPU-only staging slot.
                    unsafe { host.device.CreateConstantBufferView(Some(&desc), src) };
                    #[cfg(feature = "diagnostics")]
                    if let Some(written) = self.written.get(index as usize) {
                        written.store(crate::host::coarse_ms() as u32, std::sync::atomic::Ordering::Relaxed);
                    }
                    dsts[k] = self.cpu(index);
                    self.write_stride(index, 0);
                    self.write_address(index, 0);
                    if let Some(old) = self.replace_kept_ref(index, keep) {
                        retired.push(old);
                    }
                }
                let count = chunk.len() as u32;
                // SAFETY: `dsts[..count]` are valid destination slots in `self` and
                // `src_start` holds `count` contiguous descriptors in this thread's staging heap.
                unsafe {
                    host.device.CopyDescriptors(
                        count,
                        dsts.as_ptr(),
                        None,
                        1,
                        &src_start,
                        Some(&count),
                        D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    );
                }
            }
            crate::host::retire_resources(retired);
            return;
        }
        // SAFETY: a live buffer that holds the ranges.
        let buffer_gpu = unsafe { buffer.GetGPUVirtualAddress() };
        for &(index, gpu, size) in slots {
            if let Some(old) = self.write_constant_slot(host, buffer, buffer_gpu, keep, index, gpu, size) {
                retired.push(old);
            }
        }
        crate::host::retire_resources(retired);
    }

    fn write_constant_slot(
        &self,
        host: &crate::host::Host,
        buffer: &ID3D12Resource,
        buffer_gpu: u64,
        keep: Option<&ID3D12Resource>,
        index: u32,
        gpu: u64,
        size: u32,
    ) -> Option<ID3D12Resource> {
        let title = index < self.mirrored();
        let _made = (title && release_stale_slots_on()).then(|| self.made.lock(index));
        if title {
            self.made.set(index, 0);
            if let Some(q) = self.quick.get(index as usize) {
                q.store(0, std::sync::atomic::Ordering::Release);
            }
        }
        let desc = D3D12_CONSTANT_BUFFER_VIEW_DESC {
            BufferLocation: gpu,
            SizeInBytes: constant_bytes(size),
        };
        // SAFETY: a slot of our heap; the memory is the caller's.
        unsafe {
            host.device
                .CreateConstantBufferView(Some(&desc), self.at(index))
        };
        self.put(index);
        // A real CBV, despite `made` staying 0: never a skippable null kind.
        self.note_null_kind(index, NULL_KIND_OTHER);
        // A program that reads it as raw bytes reads its twin.
        if !self.twins.is_empty() {
            let twin = self.twin(index).filter(|_| desc.SizeInBytes > 0);
            if let Some(twin) = twin {
                let first = (gpu - buffer_gpu) / 4;
                let raw = D3D12_SHADER_RESOURCE_VIEW_DESC {
                    Format: DXGI_FORMAT_R32_TYPELESS,
                    ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                    Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                    Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                        Buffer: D3D12_BUFFER_SRV {
                            FirstElement: first,
                            NumElements: desc.SizeInBytes / 4,
                            StructureByteStride: 0,
                            Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                        },
                    },
                };
                // A slot of our heaps; by byte offset where the device has it.
                crate::byteviews::srv(&host.device, buffer, &raw, 4, twin);
            }
            self.twin_made(index, twin.is_some());
        }
        self.write_stride(index, 0);
        self.write_address(index, 0);
        // After the descriptor: what it showed is let go when nothing shows
        // it any more.
        self.replace_kept_ref(index, keep)
    }

    /// Renderer port 5 (`crate::port_cbv`): makes slot `index` (a dynamic
    /// one) show the constant buffer of `size` bytes at `gpu` of `buffer`
    /// (title memory in place) with nothing copied: its raw twin a raw view
    /// of those bytes, which translated shaders read; the slot itself a
    /// constant buffer view of them where that can be (on 256 bytes), else a
    /// null one. Whether the twin was made (`false`: the caller copies the
    /// bytes as before).
    pub(crate) fn constant_raw_at(&self, index: u32, buffer: &ID3D12Resource, gpu: u64, size: u32) -> bool {
        let Some(host) = host() else { return false };
        let Some(twin) = self.twin(index) else { return false };
        // SAFETY: a live buffer.
        let (base, width) = unsafe { (buffer.GetGPUVirtualAddress(), buffer.GetDesc().Width) };
        let Some(offset) = gpu.checked_sub(base).filter(|&o| o < width && crate::port_cbv::raw_ok(o)) else {
            return false;
        };
        let bytes = u64::from(constant_bytes(size)).min(width - offset) & !3;
        if bytes == 0 {
            return false;
        }
        let raw = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_SRV {
                    FirstElement: offset / 4,
                    NumElements: (bytes / 4) as u32,
                    StructureByteStride: 0,
                    Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                },
            },
        };
        let cbv = D3D12_CONSTANT_BUFFER_VIEW_DESC {
            BufferLocation: if gpu.is_multiple_of(256) { gpu } else { 0 },
            SizeInBytes: if gpu.is_multiple_of(256) { constant_bytes(size).min(((width - offset) & !255) as u32) } else { 0 },
        };
        let cbv = if cbv.SizeInBytes == 0 { D3D12_CONSTANT_BUFFER_VIEW_DESC::default() } else { cbv };
        // SAFETY: slots of our heaps; the ranges lie in the live buffer (a
        // zero location makes a null constant buffer view).
        unsafe {
            host.device.CreateConstantBufferView(Some(&cbv), self.at(index));
            self.put(index);
        }
        crate::byteviews::srv(&host.device, buffer, &raw, 4, twin);
        self.twin_made(index, true);
        self.keep(index, Some(buffer.clone()));
        true
    }

    /// Where a descriptor for slot `index` is made, then [`HostHeap::put`]:
    /// a slot of this thread's in a heap the card does not see
    /// ([`staged`]), or the slot itself.
    fn at(&self, index: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        staged(self.sampler, 0).unwrap_or_else(|| self.cpu(index))
    }

    /// The descriptor this thread made last ([`HostHeap::at`]) goes to slot
    /// `index`.
    fn put(&self, index: u32) {
        self.copy_to(index, 0);
    }

    fn copy_to(&self, to: u32, which: u32) {
        #[cfg(feature = "diagnostics")]
        if let Some(written) = self.written.get(to as usize) {
            written.store(crate::host::coarse_ms() as u32, std::sync::atomic::Ordering::Relaxed);
        }
        let (Some(from), Some(host)) = (staged(self.sampler, which), host()) else {
            return; // made in place
        };
        let kind = if self.sampler {
            D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER
        } else {
            D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV
        };
        // SAFETY: a slot of our heap, and one of this thread's heap slots.
        unsafe { host.device.CopyDescriptorsSimple(1, self.cpu(to), from, kind) };
    }

    fn cpu(&self, index: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: self.cpu + index as usize * self.step as usize,
        }
    }

    /// The records last seen of the title's heap, `step` bytes each, held for
    /// threads that compare what they read of its changed pages beside one
    /// another ([`Copied::changes`]; `super::sync_heaps`: the title copies
    /// records into its heap as bytes).
    ///
    /// The page says only that something on it was written, and `mirror`
    /// by itself would take every buffer or placed-texture record on it for
    /// newly written each time (it leaves such a slot unmade until a draw
    /// or a pass uses it): the texture queue's entry for the slot would
    /// start again, and the buffer pass would look at 2,048 slots for one
    /// that changed.
    pub(crate) fn copied_begin(&self, step: usize) -> Copied<'_> {
        let mut copied = self.copied.lock().unwrap_or_else(|e| e.into_inner());
        if copied.is_empty() {
            // Nothing there: a slot never looked at that holds nothing is
            // as it was.
            let room = if self.split.is_some() {
                self.count + self.dynamic
            } else {
                self.count
            };
            copied.resize(room as usize * step, 0);
        }
        let (at, len) = (copied.as_mut_ptr(), copied.len());
        Copied { at, len, step, _held: copied }
    }

    /// Whether new records of draws' tables are left to the draws
    /// (`VICTORY_HEAP_SYNC=all`: every new record is mirrored at once, as
    /// it first was).
    ///
    /// The title builds each draw's tables in its heap by copying records
    /// there as bytes: 60,000 to 210,000 a frame in its world (session
    /// play-1125-0127), 0.9 microseconds each on the submitting thread and
    /// 1.4 more in the buffer pass they were all handed to, 120 to 600 ms
    /// of every frame, and the draws make what they read of them anyway.
    pub(crate) fn copied_waits(&self) -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("VICTORY_HEAP_SYNC").is_none_or(|v| v != "all"))
    }

    /// Whether a draw read title slot `index` through a table within the
    /// last few frames before `frame` ([`HostHeap::tabled`]): what it holds
    /// is such a draw's to make.
    pub(crate) fn copied_tabled(&self, index: u32, frame: u64) -> bool {
        if !self.copied_waits() {
            return false;
        }
        let stamp = self.tabled_stamp(index) & !TABLED_READ;
        let now = (frame as u32).wrapping_add(1) & !TABLED_READ;
        stamp != 0 && now.wrapping_sub(stamp) & !TABLED_READ <= COPIED_FRAMES
    }

    /// New records the title copied into slots `slots` in `frame` wait for
    /// the draw that may read them through a table.
    pub(crate) fn copied_wait(&self, frame: u64, slots: Vec<u32>) {
        self.waiting.lock().unwrap_or_else(|e| e.into_inner()).push_back((frame, slots));
    }

    /// The slots that have waited long enough at `frame`
    /// ([`HostHeap::copied_wait`]), each once.
    pub(crate) fn copied_before(&self, frame: u64) -> Vec<u32> {
        let mut waiting = self.waiting.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        while waiting.front().is_some_and(|(written, _)| written + COPIED_GRACE <= frame) {
            out.extend(waiting.pop_front().into_iter().flat_map(|(_, slots)| slots));
        }
        drop(waiting);
        out.sort_unstable();
        out.dedup();
        out
    }

    /// Makes host slot `index` from the record the title has at `handle` again
    /// even if its normalized key matches what was previously mirrored (e.g., a
    /// placed texture re-aliased at the same GPU address and shape).
    pub(crate) fn remake(&self, index: u32, handle: u64) {
        let _ = self.mirror_inner(index, handle, false, true);
    }

    /// Makes host slot `index` from the record the title has at `handle`
    /// if it changed since, and returns the view recorded there. Buffer
    /// views are made only for draws (`for_draw`), which also copy their
    /// data: a host copy of a buffer is made on first use.
    pub(crate) fn mirror(&self, index: u32, handle: u64, for_draw: bool) -> Option<View> {
        self.mirror_inner(index, handle, for_draw, false)
    }

    fn mirror_inner(&self, index: u32, handle: u64, for_draw: bool, force: bool) -> Option<View> {
        if self.split.is_some() && index >= self.count {
            self.title_reaches(index);
            if let Some(split) = &self.split
                && split.defer((index - self.count) as usize, index, handle)
            {
                SPLIT_STATS[3].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return None;
            }
        }
        if index >= self.mirrored() {
            // Diagnostic (NVIDIA heap cap): the highest title slot past the
            // host heap seen so far.
            static HIGHEST: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            if HIGHEST.fetch_max(index, std::sync::atomic::Ordering::Relaxed) < index {
                tracing::warn!(
                    index,
                    count = self.count,
                    for_draw,
                    "title slot past the host heap"
                );
            }
            return None;
        }
        // SAFETY: the handle is a descriptor slot in title memory.
        let [tag, i, generation] = unsafe { (handle as *const [u32; 3]).read_unaligned() };
        // Generations start at 1, so a made slot's key is never 0.
        let key = u64::from(generation) << 32 | u64::from(i);
        // Made from this record, and nothing has changed it: most of the
        // asks, from five recording threads, behind one lock while another
        // held it to make a descriptor (15 % of a recording thread's time in
        // the opening, profile cpu-1).
        if !force
            && tag == VIEW_TAG
            && quick_mirror()
            && self.quick.get(index as usize).is_some_and(|k| k.load(std::sync::atomic::Ordering::Acquire) == key)
            && let Some(view) = view_at(i, generation)
        {
            return Some(view);
        }
        let held = self.made.lock(index);
        let shown = self.made.get(index).unwrap_or(0);
        let view = (tag == VIEW_TAG).then(|| view_at(i, generation)).flatten();
        let Some(view) = view else {
            // Not a view of ours (never written, or of a resource the
            // title released): nothing to read.
            if shown != 0 {
                self.quick_is(index, 0);
                self.made.set(index, 0);
                self.make_null(index);
                let _ = self.note_buffer(index, None, false);
            } else if for_draw {
                // Left for later and stale since: out of the sets and the stride table.
                let _ = self.note_buffer(index, None, false);
            }
            return None;
        };
        if force || shown != key {
            // Views of other textures in the memory this one describes
            // are stale: their host slots read nothing from here on, and
            // let go of the host copies they held.
            // (When this slot's lock is let go: a lock at a time.)
            let stale = self.note_buffer(index, Some(&view), for_draw);
            // A view of a texture object that has no host copy yet waits
            // for it, as buffer views wait for a draw: the slot is made
            // when the texture is first used (`super::make_waiting`), or
            // here when a draw reads the slot through a table.
            let waiting = if for_draw { None } else { view.waiting_texture() };
            if let Some(texture) = waiting {
                super::wait_for(texture, handle);
            }
            let later = !for_draw && (view.is_buffer() || waiting.is_some());
            // Another view of the placed texture the slot shows already (a
            // title that streams a texture in writes its view again with
            // more mips each time some arrive): the slot goes on showing
            // the old view until a draw or the texture pass makes the new
            // one and uploads what it shows. Made null here, the texture
            // read as nothing for as long as it waited in the queue, every
            // time it got sharper.
            if later
                && keep_views()
                && let Some(old) = view_at(shown as u32, (shown >> 32) as u32)
            {
                let kin = kin(&old, &view);
                if kin == Kin::Same {
                    KEPT_VIEWS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    drop(held);
                    self.unmake_stale(index, stale);
                    return Some(view);
                }
                // And of another texture that can stand for it
                // ([`keep_shown`]): black, then grey for a frame or two is
                // what popped.
                if is_texture_view(&old) {
                    let kept = kin.kept(keep_shown());
                    rewritten(kin, kept);
                    if kept {
                        drop(held);
                        self.unmake_stale(index, stale);
                        return Some(view);
                    }
                }
            }
            // A texture made while lists sent before it may still run: those
            // read this slot by index, and must not find it ([`show_new_later`]).
            if !later
                && !self.sampler
                && show_new_later()
                && is_texture_view(&view)
                && let Some(after) = begun_before(&view)
            {
                let own = (std::ptr::from_ref(self) as usize, index, key);
                if !NEW_PENDING.lock().unwrap_or_else(|e| e.into_inner()).insert(own) {
                    drop(held);
                    self.unmake_stale(index, stale);
                    return Some(view);
                }
                let old = view_at(shown as u32, (shown >> 32) as u32);
                let kept = old.is_some_and(|old| match kin(&old, &view) {
                    Kin::Same => true,
                    kin => kin.kept(keep_shown()),
                });
                if shown == 0 || !kept {
                    #[cfg(feature = "diagnostics")]
                    note_before(index, shown, "neutral, new texture");
                    self.quick_is(index, 0);
                    self.made.set(index, 0);
                    let kept = neutral_for(&view, self.at(index));
                    self.put(index);
                    self.note_null_kind(index, NULL_KIND_OTHER);
                    self.clear_twin(index);
                    self.keep(index, kept);
                }
                let late = Some(crate::frame::current());
                let flip = Flip { after, heap: std::ptr::from_ref(self) as usize, index, handle, key, late };
                FLIPS.lock().unwrap_or_else(|e| e.into_inner()).push(flip);
                NEW_LATER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                drop(held);
                self.unmake_stale(index, stale);
                return Some(view);
            }
            #[cfg(feature = "diagnostics")]
            if !self.sampler && is_texture_view(&view) {
                note_before(index, shown, if later { "null, waits" } else { "at once" });
            }
            self.quick_is(index, 0);
            self.made.set(index, if later { 0 } else { key });
            let can_reuse = staged(self.sampler, 0).is_some();
            let (made_view, twin_same) = if later {
                (None, false)
            } else {
                match make_twinned_ex(&view, self.at(index), self.twin(index), can_reuse) {
                    Some(m) => (Some(m.kept), m.twin_same),
                    None => (None, false),
                }
            };
            let has_view = made_view.is_some();
            let mut skip_put = false;
            let kept = match made_view {
                Some(kept) => {
                    self.note_null_kind(index, NULL_KIND_OTHER);
                    kept
                }
                None if self.sampler => None,
                None if waiting.is_some() => {
                    self.note_null_kind(index, NULL_KIND_OTHER);
                    streaming_fallback(&view, self.at(index), NO_OBJECT)
                }
                None => {
                    let wanted = null_kind_for(&view);
                    let kind = self.null_kind.get(index as usize).map(|k| k.load(std::sync::atomic::Ordering::Relaxed));
                    if !force && null_mirror_skip(view_mirror(), index < self.count, shown, wanted, kind) {
                        // The slot holds this very null already: neither the
                        // driver call nor the staging copy is made again.
                        skip_put = true;
                        NULL_MIRROR_SKIPPED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    } else {
                        null_for(&view, self.at(index));
                        self.note_null_kind(index, wanted);
                    }
                    None
                }
            };
            if (has_view || !self.sampler) && !skip_put {
                self.put(index);
            }
            self.twin_made_from(index, has_view && twinned(&view), twin_same);
            self.keep(index, kept);
            self.quick_is(index, if later { 0 } else { key });
            drop(held);
            self.unmake_stale(index, stale);
        }
        Some(view)
    }

    /// Whether slot `index` was made from no record: what [`HostHeap::mirror`]
    /// would find before it did nothing for one that holds no view.
    pub(crate) fn shows_none(&self, index: u32) -> bool {
        self.made.get(index).unwrap_or(0) == 0
    }

    /// Slot `index` is made from record `key` and stays so (0: not). Under
    /// the lock of `made`.
    fn quick_is(&self, index: u32, key: u64) {
        if let Some(quick) = self.quick.get(index as usize) {
            quick.store(key, std::sync::atomic::Ordering::Release);
        }
    }

    /// Slot `index` now holds a descriptor of null kind `kind` (a non-null
    /// or texture-specific one: [`NULL_KIND_OTHER`]). Under the caller's
    /// `made` lock; relaxed, as every reader of the kind takes the same
    /// lock. Out of range (a sampler heap, a slot past the books): nothing.
    fn note_null_kind(&self, index: u32, kind: u8) {
        if let Some(k) = self.null_kind.get(index as usize) {
            k.store(kind, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// Whether slot `index` is backed by a made host descriptor (tests).
    #[cfg(test)]
    pub(crate) fn made(&self, index: u32) -> bool {
        self.made.get(index).is_some_and(|key| key != 0)
    }

    /// Whether host slot `index` shows `buffer`; `None` if it shows no
    /// resource (diagnostics: a buffer view's slot must show the host copy
    /// that is brought up to date for it).
    #[cfg(feature = "diagnostics")]
    pub(crate) fn shows(&self, index: u32, buffer: &ID3D12Resource) -> Option<bool> {
        let shown = self.kept_in(index)?;
        Some(windows::core::Interface::as_raw(&shown) == windows::core::Interface::as_raw(buffer))
    }

    /// What the queue of textures picked by index knows of title slot
    /// `index` at `frame`, in a few words (diagnostics).
    #[cfg(feature = "diagnostics")]
    pub(crate) fn texture_slot_state(&self, index: u32, frame: u64) -> String {
        let textures = self.textures.lock().unwrap_or_else(|e| e.into_inner());
        match textures.entry(index) {
            None => "not queued".into(),
            Some(e) => format!(
                "queued due={} written@{} looks={} part_mapped={} recheck={}",
                if e.due <= frame { "now".to_string() } else { format!("@{}", e.due) },
                e.written,
                e.looks,
                textures.mapped(index),
                e.flags & FLAG_CHECKED != 0
            ),
        }
    }

    /// The view host slot `index` was made from, in a few words, with the
    /// title and host addresses of a buffer view (diagnostics). "null" for
    /// a slot never made or left null.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn describe_slot(&self, index: u32) -> Option<String> {
        let key = self.made.get(index)?;
        if key == 0 {
            return Some("null".into());
        }
        let view = view_at(key as u32, (key >> 32) as u32)?;
        let mut text: String = format!("{view:?}").chars().take(120).collect();
        if let Some((address, len)) = buffer_range(&view) {
            let host = crate::shadow::find(address, len.max(1)).map(|s| s.gpu(address));
            text.push_str(&format!(" title {address:#x}+{len:#x} host {host:#x?}"));
        }
        Some(text)
    }
}

/// Slots of this thread's own in heaps the card does not see, two of views
/// and two of samplers (`which` 0 or 1): descriptors are made there and
/// copied whole into the heaps it does see. Made in place they are seen half
/// written: an RX 7900 XTX saw a texture of no size in 4 % of its reads of
/// slots whose views a thread made over and over (the driver clears the
/// descriptor and fills it step by step), and none in 8,500 million with the
/// same descriptors copied, three times as fast
/// (`indirect::tests::descriptors_written_under_readers`). Title threads and
/// our passes rewrite slots while submissions run whose shaders pick them;
/// three device losses of 2026-11-25 (play-1125-0203, n02, n03) were reads of
/// memory no view names. `VICTORY_VIEW_COPY=0`: made in place, as before.
fn view_copy_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_VIEW_COPY").is_none_or(|v| v != "0"))
}

const CBV_STAGE_SLOTS: u32 = 256;
const CBV_CACHE_SLOTS: usize = 512;

struct CbvStage {
    _heap: ID3D12DescriptorHeap,
    start: usize,
    step: usize,
    batch_gen: u64,
    cache: Box<[(u64, u32, u64); CBV_CACHE_SLOTS]>,
}

thread_local! {
    static CBV_STAGE: std::cell::RefCell<Option<Option<CbvStage>>> = const { std::cell::RefCell::new(None) };
}

fn with_cbv_stage<R>(f: impl FnOnce(&mut CbvStage) -> R) -> Option<R> {
    CBV_STAGE
        .try_with(|cell| {
            let mut slot = cell.borrow_mut();
            let entry = slot.get_or_insert_with(|| {
                let host = host()?;
                // SAFETY: plain CPU-only descriptor heap creation.
                unsafe {
                    let heap: ID3D12DescriptorHeap = host
                        .device
                        .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                            Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                            NumDescriptors: CBV_STAGE_SLOTS + CBV_CACHE_SLOTS as u32,
                            ..Default::default()
                        })
                        .ok()?;
                    let step = host
                        .device
                        .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
                        as usize;
                    let start = heap.GetCPUDescriptorHandleForHeapStart().ptr;
                    Some(CbvStage {
                        _heap: heap,
                        start,
                        step,
                        batch_gen: 1,
                        cache: Box::new([(0, 0, 0); CBV_CACHE_SLOTS]),
                    })
                }
            });
            entry.as_mut().map(f)
        })
        .ok()
        .flatten()
}

/// Thread-local CPU-only CBV staging heap linear base `[0..CBV_STAGE_SLOTS)`
/// for `HostHeap::constant_at_batch` (`card_steps`).
fn cbv_stage_base() -> Option<(usize, usize)> {
    with_cbv_stage(|s| (s.start, s.step))
}

enum CbvResolve {
    Ready(D3D12_CPU_DESCRIPTOR_HANDLE),
    NeedFlush,
    Unavailable,
}

/// Resolves a CPU descriptor for CBV `(gpu, aligned_bytes)` in the thread-local
/// 512-slot direct-mapped cache `[CBV_STAGE_SLOTS..CBV_STAGE_SLOTS+512)`,
/// skipping `CreateConstantBufferView` on hits and falling back to the linear
/// staging half `[0..CBV_STAGE_SLOTS)` only on same-batch hash collisions.
fn cbv_stage_resolve(
    host: &crate::host::Host,
    gpu: u64,
    aligned_bytes: u32,
    cbv_used: &mut u32,
) -> CbvResolve {
    with_cbv_stage(|stage| {
        let slot = (((gpu >> 8) ^ (gpu >> 20) ^ u64::from(aligned_bytes >> 8)) as usize)
            & (CBV_CACHE_SLOTS - 1);
        let entry = &mut stage.cache[slot];
        if entry.0 == gpu && entry.1 == aligned_bytes && entry.2 != 0 {
            entry.2 = stage.batch_gen;
            return CbvResolve::Ready(D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: stage.start + (CBV_STAGE_SLOTS as usize + slot) * stage.step,
            });
        }
        if entry.2 != stage.batch_gen {
            let handle = D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: stage.start + (CBV_STAGE_SLOTS as usize + slot) * stage.step,
            };
            let desc = D3D12_CONSTANT_BUFFER_VIEW_DESC {
                BufferLocation: gpu,
                SizeInBytes: aligned_bytes,
            };
            // SAFETY: thread-local CPU-only cache slot not referenced by the current batch.
            unsafe { host.device.CreateConstantBufferView(Some(&desc), handle) };
            *entry = (gpu, aligned_bytes, stage.batch_gen);
            return CbvResolve::Ready(handle);
        }
        if *cbv_used >= CBV_STAGE_SLOTS {
            return CbvResolve::NeedFlush;
        }
        let handle = D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: stage.start + (*cbv_used as usize) * stage.step,
        };
        *cbv_used += 1;
        let desc = D3D12_CONSTANT_BUFFER_VIEW_DESC {
            BufferLocation: gpu,
            SizeInBytes: aligned_bytes,
        };
        // SAFETY: thread-local CPU-only linear staging slot for same-batch cache collision.
        unsafe { host.device.CreateConstantBufferView(Some(&desc), handle) };
        CbvResolve::Ready(handle)
    })
    .unwrap_or(CbvResolve::Unavailable)
}

/// Advances the thread-local CBV cache batch generation once `flush_table_batch`
/// has finished copying queued descriptors out of `CbvStage`.
fn cbv_stage_next_batch() {
    let _ = CBV_STAGE.try_with(|cell| {
        if let Ok(mut slot) = cell.try_borrow_mut()
            && let Some(Some(stage)) = slot.as_mut()
        {
            stage.batch_gen = stage.batch_gen.wrapping_add(1).max(1);
        }
    });
}

const RAW_CACHE_SLOTS: usize = 256;

#[derive(Default)]
struct RawEntry {
    /// Holds the COM resource backing this cached CPU descriptor so the COM
    /// pointer cannot be freed/reused while cached (required for D3D12 debug
    /// layer descriptor tracking); cleared whenever `BUFFER_VIEW_EPOCH` bumps.
    res: Option<ID3D12Resource>,
    buffer_gpu: u64,
    offset: u64,
    elements: u32,
    is_uav: bool,
}

struct RawStage {
    _heap: ID3D12DescriptorHeap,
    start: usize,
    step: usize,
    epoch: u64,
    entries: Box<[RawEntry]>,
}

thread_local! {
    static RAW_STAGE: std::cell::RefCell<Option<Option<RawStage>>> =
        const { std::cell::RefCell::new(None) };
}

/// Resolves a cached CPU descriptor for a root raw SRV or UAV on `buffer`
/// `(offset, elements, is_uav)` in a thread-local 256-slot direct-mapped
/// CPU-only heap, skipping `CreateShaderResourceView` /
/// `CreateUnorderedAccessView` on repeated root bindings across draws/lists.
#[cfg(test)]
fn raw_view_cached(
    host: &crate::host::Host,
    buffer: &ID3D12Resource,
    offset: u64,
    elements: u32,
    is_uav: bool,
) -> Option<D3D12_CPU_DESCRIPTOR_HANDLE> {
    // SAFETY: live buffer borrowed from caller.
    let buffer_gpu = unsafe { buffer.GetGPUVirtualAddress() };
    raw_view_cached_gpu(host, buffer, buffer_gpu, offset, elements, is_uav)
}

fn raw_view_cached_gpu(
    host: &crate::host::Host,
    buffer: &ID3D12Resource,
    buffer_gpu: u64,
    offset: u64,
    elements: u32,
    is_uav: bool,
) -> Option<D3D12_CPU_DESCRIPTOR_HANDLE> {
    use windows::core::Interface;
    let raw_ptr = buffer.as_raw() as usize;
    let epoch = BUFFER_VIEW_EPOCH.load(std::sync::atomic::Ordering::Acquire);
    RAW_STAGE
        .try_with(|cell| {
            let mut slot = cell.try_borrow_mut().ok()?;
            let entry = slot.get_or_insert_with(|| {
                let desc = D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: RAW_CACHE_SLOTS as u32,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
                    NodeMask: 0,
                };
                // SAFETY: valid CPU-only descriptor heap description.
                unsafe {
                    let heap: ID3D12DescriptorHeap =
                        host.device.CreateDescriptorHeap(&desc).ok()?;
                    let step = host
                        .device
                        .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
                        as usize;
                    let start = heap.GetCPUDescriptorHandleForHeapStart().ptr;
                    let mut entries = Vec::with_capacity(RAW_CACHE_SLOTS);
                    entries.resize_with(RAW_CACHE_SLOTS, RawEntry::default);
                    Some(RawStage {
                        _heap: heap,
                        start,
                        step,
                        epoch,
                        entries: entries.into_boxed_slice(),
                    })
                }
            });
            let stage = entry.as_mut()?;
            if stage.epoch != epoch {
                for e in &mut stage.entries {
                    e.res = None;
                }
                stage.epoch = epoch;
            }
            let h = (buffer_gpu >> 4)
                ^ (offset >> 4).rotate_left(13)
                ^ u64::from(elements).rotate_left(29)
                ^ u64::from(is_uav);
            let idx = ((h ^ (h >> 16) ^ (h >> 32)) as usize) & (RAW_CACHE_SLOTS - 1);
            let handle = D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: stage.start + idx * stage.step,
            };
            let cached = &mut stage.entries[idx];
            if cached.res.as_ref().is_some_and(|r| r.as_raw() as usize == raw_ptr)
                && cached.buffer_gpu == buffer_gpu
                && cached.offset == offset
                && cached.elements == elements
                && cached.is_uav == is_uav
            {
                return Some(handle);
            }
            if is_uav {
                let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                    Format: DXGI_FORMAT_R32_TYPELESS,
                    ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                    Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                        Buffer: D3D12_BUFFER_UAV {
                            FirstElement: offset / 4,
                            NumElements: elements,
                            StructureByteStride: 0,
                            CounterOffsetInBytes: 0,
                            Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                        },
                    },
                };
                // SAFETY: thread-local CPU-only slot and live buffer covering the range.
                unsafe {
                    host.device.CreateUnorderedAccessView(
                        buffer,
                        None::<&ID3D12Resource>,
                        Some(&desc),
                        handle,
                    );
                }
            } else {
                let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                    Format: DXGI_FORMAT_R32_TYPELESS,
                    ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                    Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                    Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                        Buffer: D3D12_BUFFER_SRV {
                            FirstElement: offset / 4,
                            NumElements: elements,
                            StructureByteStride: 0,
                            Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                        },
                    },
                };
                // Thread-local CPU-only slot and live buffer covering the
                // range; by byte offset where the device has it.
                crate::byteviews::srv(&host.device, buffer, &desc, 4, handle);
            }
            *cached = RawEntry {
                res: Some(buffer.clone()),
                buffer_gpu,
                offset,
                elements,
                is_uav,
            };
            Some(handle)
        })
        .ok()
        .flatten()
}

fn staged(sampler: bool, which: u32) -> Option<D3D12_CPU_DESCRIPTOR_HANDLE> {
    /// Threads at a time that have slots; more make views in place.
    const THREADS: u32 = 4096;
    struct Stage {
        starts: [usize; 2],
        steps: [usize; 2],
        _heaps: [ID3D12DescriptorHeap; 2],
    }
    // SAFETY: descriptor heaps are free-threaded; each thread has slots of
    // its own.
    unsafe impl Send for Stage {}
    // SAFETY: as above.
    unsafe impl Sync for Stage {}
    static STAGE: std::sync::OnceLock<Option<Stage>> = std::sync::OnceLock::new();
    /// Places given back, and how many were ever given out.
    static PLACES: Mutex<(Vec<u32>, u32)> = Mutex::new((Vec::new(), 0));
    struct Place(Option<u32>);
    impl Drop for Place {
        fn drop(&mut self) {
            if let Some(place) = self.0 {
                PLACES.lock().unwrap_or_else(|e| e.into_inner()).0.push(place);
            }
        }
    }
    thread_local! {
        static PLACE: Place = {
            let mut places = PLACES.lock().unwrap_or_else(|e| e.into_inner());
            Place(places.0.pop().or_else(|| {
                (places.1 < THREADS).then(|| {
                    places.1 += 1;
                    places.1 - 1
                })
            }))
        };
    }
    let stage = STAGE
        .get_or_init(|| {
            if !view_copy_on() {
                return None;
            }
            let host = host()?;
            // Windows 10 inbox WARP (`d3d10warp.dll` 10.0.19041) stores a
            // self-pointer (`slot + 0x30`) inside a CBV descriptor and
            // `CopyDescriptorsSimple` copies it verbatim without rebasing:
            // reusing a thread-local CPU staging slot overwrites the address
            // of every previously copied CBV. Create views in place on software
            // adapters unless `VICTORY_VIEW_COPY=1` was explicitly forced.
            if host.is_software() && std::env::var_os("VICTORY_VIEW_COPY").as_deref() != Some(std::ffi::OsStr::new("1")) {
                return None;
            }
            let make = |kind: D3D12_DESCRIPTOR_HEAP_TYPE| -> Option<ID3D12DescriptorHeap> {
                // SAFETY: plain heap creation.
                unsafe {
                    host.device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: kind,
                        NumDescriptors: 2 * THREADS,
                        ..Default::default()
                    })
                }
                .inspect_err(|e| tracing::warn!(error = %e, "no heap to make views in: they are made in place"))
                .ok()
            };
            let kinds = [D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER];
            let heaps = [make(kinds[0])?, make(kinds[1])?];
            // SAFETY: live heaps, plain queries.
            let (starts, steps) = unsafe {
                (
                    [0, 1].map(|i: usize| heaps[i].GetCPUDescriptorHandleForHeapStart().ptr),
                    kinds.map(|kind| host.device.GetDescriptorHandleIncrementSize(kind) as usize),
                )
            };
            Some(Stage { starts, steps, _heaps: heaps })
        })
        .as_ref()?;
    // (A thread that is ending has none any more.)
    let place = PLACE.try_with(|p| p.0).ok().flatten()?;
    let kind = usize::from(sampler);
    Some(D3D12_CPU_DESCRIPTOR_HANDLE {
        ptr: stage.starts[kind] + (2 * place + which) as usize * stage.steps[kind],
    })
}

/// Logs `what` the first time it happens.
macro_rules! once {
    ($($arg:tt)*) => {{
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!($($arg)*));
    }};
}

/// A view description from its words, with the format as the host has it.
fn srv_desc(words: &[u32; 10]) -> D3D12_SHADER_RESOURCE_VIEW_DESC {
    let mut words = *words;
    words[0] = crate::resource::pc_format(words[0]);
    // SAFETY: 40 bytes in the host's layout.
    unsafe {
        std::ptr::from_ref(&words)
            .cast::<D3D12_SHADER_RESOURCE_VIEW_DESC>()
            .read_unaligned()
    }
}

fn uav_desc(words: &[u32; 10]) -> D3D12_UNORDERED_ACCESS_VIEW_DESC {
    let mut words = *words;
    words[0] = crate::resource::pc_format(words[0]);
    // SAFETY: 40 bytes in the host's layout.
    unsafe {
        std::ptr::from_ref(&words)
            .cast::<D3D12_UNORDERED_ACCESS_VIEW_DESC>()
            .read_unaligned()
    }
}

/// A buffer view of title memory at `address` on its host copy: the first
/// element moves by the copy's offset.
/// Bytes per element of a buffer view.
fn element_size(desc: &D3D12_SHADER_RESOURCE_VIEW_DESC) -> u64 {
    // SAFETY: a buffer view's union member.
    let buffer = unsafe { desc.Anonymous.Buffer };
    if buffer.StructureByteStride > 0 {
        u64::from(buffer.StructureByteStride)
    } else if buffer.Flags.0 & D3D12_BUFFER_SRV_FLAG_RAW.0 != 0 {
        4
    } else {
        crate::resource::element(desc.Format.0 as u32).map_or(0, |(bytes, _)| bytes)
    }
}

/// The title memory a buffer shader or unordered access view reads: its
/// address and length.
pub(crate) fn buffer_range(view: &View) -> Option<(u64, u64)> {
    let (base, words): (u64, &[u32; 10]) = match view {
        View::Shader(r, Some(desc)) => (
            crate::resource::buffer_bytes(*r as crate::object::This)?.0 as u64,
            desc,
        ),
        View::Placed(false, resource, desc) if resource[0] == 1 => (
            u64::from(desc[10]) | u64::from(desc[11]) << 32,
            desc[..10].try_into().ok()?,
        ),
        View::Unordered(r, _, Some(desc)) => {
            let base = crate::resource::buffer_bytes(*r as crate::object::This)?.0 as u64;
            return unordered_range(base, desc);
        }
        View::Placed(true, resource, desc) if resource[0] == 1 => {
            let base = u64::from(desc[10]) | u64::from(desc[11]) << 32;
            return unordered_range(base, desc[..10].try_into().ok()?);
        }
        _ => return None,
    };
    let desc = srv_desc(words);
    let element = element_size(&desc);
    // SAFETY: a buffer view's union member.
    let buffer = unsafe { desc.Anonymous.Buffer };
    Some((
        base + buffer.FirstElement * element,
        u64::from(buffer.NumElements) * element,
    ))
}

/// The address a shader finds in a descriptor of title memory: where a
/// buffer view starts, or the ray-tracing structure of a structure's view
/// (no resource: the view's description holds the address, and the shader
/// walks the structure from there itself).
pub(crate) fn view_address(view: &View) -> Option<u64> {
    const STRUCTURE: u32 = D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE.0 as u32;
    match view {
        View::Shader(_, Some(desc)) if desc[1] == STRUCTURE => {
            Some(u64::from(desc[4]) | u64::from(desc[5]) << 32)
        }
        _ => buffer_range(view).map(|range| range.0),
    }
}

/// The title memory the host slot of buffer view `view` is made on
/// (address, bytes): the whole buffer the view is of, which is what
/// [`make`] finds the host copy by. [`buffer_range`] is the part of it the
/// view reads.
pub(crate) fn buffer_extent(view: &View) -> Option<(u64, u64)> {
    match view {
        View::Shader(r, Some(_)) | View::Unordered(r, _, Some(_)) => {
            let (data, len) = crate::resource::buffer_bytes(*r as crate::object::This)?;
            Some((data as u64, len))
        }
        View::Placed(_, resource, desc) if resource[0] == 1 => Some((
            u64::from(desc[10]) | u64::from(desc[11]) << 32,
            u64::from(resource[4]) | u64::from(resource[5]) << 32,
        )),
        _ => None,
    }
}

/// Whether a buffer view is brought up to date in the host copy its slot
/// shows ([`buffer_copy`]). On by default; `VICTORY_VIEW_EXTENT=0` looks the
/// copy up by the view's range alone, as before.
fn view_extent() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_VIEW_EXTENT").is_none_or(|v| v != "0"))
}

/// The host copy buffer view `view` reads, and the title range (address,
/// bytes) it reads there; `None` for other views and empty ranges.
///
/// The copy is the one the view's slot shows: [`make`] finds it by the
/// whole buffer the view is of ([`buffer_extent`]). Looked up by the range
/// the view reads, as it was, the copy is another one wherever the two
/// lookups differ: for memory outside buffer objects, a view of a part of a
/// buffer that crosses a window line (the buffer's window is two cells, the
/// part's one), and for buffer objects, a part that also lies in a smaller
/// buffer object. The slot then showed a copy nothing brought up to date,
/// and what shaders wrote through it was looked for in the other copy.
pub(crate) fn buffer_copy(view: &View) -> Option<(std::sync::Arc<crate::shadow::Shadow>, u64, u64)> {
    let (address, len) = buffer_range(view)?;
    if len == 0 {
        return None;
    }
    if view_extent()
        && let Some((base, width)) = buffer_extent(view)
        // (The console is lax: a view may begin past its buffer's end.)
        && address >= base
        && address - base < width.max(1)
        && let Some(shadow) = crate::shadow::find(base, width)
    {
        return Some((view_home(shadow, address, len, view_elements(view)?), address, len));
    }
    let shadow = crate::shadow::find(address, len)?;
    Some((view_home(shadow, address, len, view_elements(view)?), address, len))
}

/// [`buffer_range`] of an unordered access view of memory at `base`.
fn unordered_range(base: u64, words: &[u32; 10]) -> Option<(u64, u64)> {
    let desc = uav_desc(words);
    // SAFETY: a buffer view's union member.
    let buffer = unsafe { desc.Anonymous.Buffer };
    let element = if buffer.StructureByteStride > 0 {
        u64::from(buffer.StructureByteStride)
    } else if buffer.Flags.0 & D3D12_BUFFER_UAV_FLAG_RAW.0 != 0 {
        4
    } else {
        crate::resource::element(desc.Format.0 as u32)?.0
    };
    Some((
        base + buffer.FirstElement * element,
        u64::from(buffer.NumElements) * element,
    ))
}

/// The host resource a slot made by [`make`] views, if any.
type Kept = Option<ID3D12Resource>;

/// A structured buffer view (`first`, `count` elements of `stride` bytes,
/// `offset` bytes into its host copy) as a raw view of the same bytes:
/// its first dword and its dwords. Translated shaders read untyped buffers
/// as raw bytes at `element * stride + offset` (the stride from the
/// used-resource entry, or from the table by heap slot for a buffer picked
/// by index), and a raw read through a structured view gives zeros on
/// NVIDIA (reported upstream with PR #193; structured reads through raw
/// views were right there). So the host's view is raw whenever it can be:
/// the bytes must start on 16 (the host's raw view alignment) and be whole
/// dwords. A view that cannot stays structured.
fn raw_window(offset: u64, first: u64, count: u32, stride: u32) -> Option<(u64, u32)> {
    if stride == 0 {
        return None;
    }
    let start = first.checked_mul(u64::from(stride))?.checked_add(offset)?;
    let bytes = u64::from(count) * u64::from(stride);
    (start % 16 == 0 && bytes % 4 == 0)
        .then(|| u32::try_from(bytes / 4).ok().map(|dwords| (start / 4, dwords)))
        .flatten()
}

/// Whether the host accepts a buffer view with these fields of a buffer of
/// `width` bytes. It removes the device for one it does not (view creation
/// returns nothing), and the console is laxer: the title's heap holds
/// views past their memory's end, of no elements, of typeless formats
/// without the raw flag, with strides the host has no structured buffers
/// for. Since every buffer view of the heap is made for shaders that pick
/// them by index, one such view ended the run (2026-11-24, run 10).
fn buffer_view_ok(format: DXGI_FORMAT, first: u64, count: u32, stride: u32, raw: bool, width: u64) -> bool {
    use crate::resource::family;
    let f = format.0 as u32;
    let element = if raw {
        // raw: R32 typeless, counted in dwords, starting on 16 bytes
        if format != DXGI_FORMAT_R32_TYPELESS || stride != 0 || !first.is_multiple_of(4) {
            return false;
        }
        4
    } else if stride > 0 {
        // structured: no format, a stride the host takes
        if format != DXGI_FORMAT_UNKNOWN || stride > 2048 || !stride.is_multiple_of(4) {
            return false;
        }
        u64::from(stride)
    } else {
        // typed: a format with a size that is not typeless
        let typeless = family(f) == f && family(f + 1) == f;
        match crate::resource::element(f) {
            Some((bytes, 1)) if f != 0 && !typeless && bytes > 0 => bytes,
            _ => return false,
        }
    };
    count > 0
        && first
            .checked_add(u64::from(count))
            .and_then(|end| end.checked_mul(element))
            .is_some_and(|end| end <= width)
}

/// Raw twins ([`raw_twins`]) made since the last frame line, and those of them that
/// do not begin on 16 bytes, as a raw view must ([`move_raw`]), and those of
/// these that could not be moved there (null).
pub(crate) static TWINS: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// Moves the raw view at `at`, a slot of our heaps the card does not see,
/// which shows `bytes` from `start` on (GPU address), `by` bytes on: for a
/// twin whose view begins between two multiples of 16, where the host makes
/// no raw view. An AMD descriptor of a raw buffer is its address (48 bits),
/// its bytes and flags; only one that says just that is changed, and only
/// where what the handle points at is the descriptor. False: not moved.
pub(crate) fn move_raw(at: D3D12_CPU_DESCRIPTOR_HANDLE, start: u64, bytes: u32, by: u32) -> bool {
    // (Off dwords too, as the typed view it stands for begins there: a view
    // of 16 bit values at an odd one.)
    if by >= bytes {
        return false;
    }
    let mut words = [0u8; 16];
    if !crate::host::read_into(at.ptr as *const u8, &mut words) {
        return false;
    }
    let word = |i: usize| u32::from_le_bytes([words[4 * i], words[4 * i + 1], words[4 * i + 2], words[4 * i + 3]]);
    let address = u64::from(word(0)) | u64::from(word(1)) << 32;
    if address != start || word(2) != bytes || start >> 48 != 0 {
        return false;
    }
    let moved = start + u64::from(by);
    // SAFETY: this thread's own slot (it has slots of its own: the caller
    // asks only for those), read just now.
    unsafe {
        let words = at.ptr as *mut u32;
        words.write(moved as u32);
        words.add(1).write((moved >> 32) as u32);
        words.add(2).write(bytes - by);
    }
    true
}

/// The bytes a buffer view the host takes ([`buffer_view_ok`]) shows as a raw
/// view (first dword, dwords, and the bytes past that dword it begins: a raw
/// view begins on 16 bytes); of a buffer of `width` bytes.
fn twin_window(format: DXGI_FORMAT, first: u64, count: u32, stride: u32, raw: bool, width: u64) -> Option<(u64, u32, u32)> {
    use std::sync::atomic::Ordering::Relaxed;
    TWINS[0].fetch_add(1, Relaxed);
    let element = if raw {
        4
    } else if stride > 0 {
        u64::from(stride)
    } else {
        crate::resource::element(format.0 as u32).map_or(0, |(bytes, _)| bytes)
    };
    let (start, end) = (first * element, ((first + u64::from(count)) * element).next_multiple_of(4));
    let end = end.min(width & !3);
    let from = start & !15;
    if end <= start {
        return None;
    }
    let dwords = u32::try_from((end - from) / 4).ok()?;
    if from != start {
        TWINS[1].fetch_add(1, Relaxed);
    }
    Some((from / 4, dwords, (start - from) as u32))
}

/// Whether `at` is a slot of this thread's own CPU-only heaps where [`move_raw`]
/// may read and adjust an unaligned raw twin: the staged twin slot (`staged`)
/// or a slot of this thread's [`ListViews`].
fn beside(at: D3D12_CPU_DESCRIPTOR_HANDLE) -> bool {
    staged(false, 1).is_some_and(|s| s.ptr == at.ptr)
        || LIST_VIEW_SLOTS.with(|range| {
            let (start, end) = range.get();
            (start..end).contains(&at.ptr)
        })
}

/// [`beside`], honoring `VICTORY_LIST_TWINS` (`all`/`uav`/`srv`/`none`) and
/// `VICTORY_LIST_TWINS_ODD=1` for list views' unaligned raw twins.
fn beside_for(at: D3D12_CPU_DESCRIPTOR_HANDLE, by: u32, uav: bool) -> bool {
    static ODD: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    static WHICH: std::sync::OnceLock<(bool, bool)> = std::sync::OnceLock::new();
    let odd = *ODD.get_or_init(|| std::env::var_os("VICTORY_LIST_TWINS_ODD").is_some_and(|v| v == "1"));
    let (srvs, uavs) = *WHICH.get_or_init(|| {
        let which = std::env::var("VICTORY_LIST_TWINS").unwrap_or_default().to_ascii_lowercase();
        let which = match which.trim() {
            "uav" => (false, true),
            "srv" => (true, false),
            "none" | "0" => (false, false),
            _ => (true, true),
        };
        tracing::info!(srvs = which.0, uavs = which.1, "VICTORY_LIST_TWINS: list views' unaligned twins moved");
        which
    });
    if staged(false, 1).is_some_and(|s| s.ptr == at.ptr) {
        return true;
    }
    (if uav { uavs } else { srvs }) && (odd || by.is_multiple_of(4)) && beside(at)
}

/// `VICTORY_LIST_TWINS_SRV`: which SRV kinds (`raw`, `structured`, `typed`,
/// `all`) and byte shifts (`4`, `8`, `12`) have their list-view raw twins moved
/// (default: `typed`, any shift).
fn srv_twin_kind(structured: bool, raw: bool, by: u32) -> bool {
    static WHICH: std::sync::OnceLock<([bool; 3], [bool; 3])> = std::sync::OnceLock::new();
    let (kinds, bys) = *WHICH.get_or_init(|| {
        let text = std::env::var("VICTORY_LIST_TWINS_SRV").unwrap_or_default().to_ascii_lowercase();
        let has = |w: &str| text.split([',', ' ', ';']).any(|t| t.trim() == w);
        let any_kind = ["raw", "structured", "typed"].iter().any(|k| has(k));
        let any_by = ["4", "8", "12"].iter().any(|k| has(k));
        let all = has("all");
        let kinds = if any_kind {
            [has("raw"), has("structured"), has("typed")]
        } else {
            [all, all, true]
        };
        let bys = [!any_by || has("4"), !any_by || has("8"), !any_by || has("12")];
        tracing::info!(?kinds, ?bys, "VICTORY_LIST_TWINS_SRV: raw, structured, typed; moved by 4, 8, 12");
        (kinds, bys)
    });
    let kind = if structured { 1 } else if raw { 0 } else { 2 };
    let by_ok = match by {
        4 => bys[0],
        8 => bys[1],
        12 => bys[2],
        _ => true,
    };
    kinds[kind] && by_ok
}

struct MadeView {
    kept: Kept,
    twin_same: bool,
    tex: Option<(std::sync::Arc<crate::resource::HostTexture>, u32)>,
    buf: Option<(std::sync::Arc<crate::shadow::Shadow>, u64, u64)>,
}

fn buffer_srv(
    address: u64,
    len: u64,
    mut desc: D3D12_SHADER_RESOURCE_VIEW_DESC,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
    twin: Option<D3D12_CPU_DESCRIPTOR_HANDLE>,
    can_reuse_at: bool,
) -> Option<MadeView> {
    let mut shadow = crate::shadow::find(address, len)?;
    let mut offset = shadow.offset(address);
    let unit = element_size(&desc);
    // SAFETY: a buffer view's union member.
    let own = unsafe { &mut desc.Anonymous.Buffer };
    let start = address + own.FirstElement * unit;
    let view_len = u64::from(own.NumElements) * unit;
    let kind = (own.StructureByteStride, own.Flags.0 & D3D12_BUFFER_SRV_FLAG_RAW.0 != 0, desc.Format.0 as u32);
    let home = view_home(shadow.clone(), start, view_len, kind);
    if !std::sync::Arc::ptr_eq(&home, &shadow) {
        // Its own bytes: it begins where they do.
        (shadow, offset) = (home, 0);
        own.FirstElement = 0;
    }
    // A structured view as a raw view of the same bytes (see `raw_window`).
    // SAFETY: a buffer view's union member.
    let structured = unsafe { desc.Anonymous.Buffer };
    let window = (desc.Format == DXGI_FORMAT_UNKNOWN)
        .then(|| raw_window(offset, structured.FirstElement, structured.NumElements, structured.StructureByteStride))
        .flatten();
    if let Some((first, count)) = window {
        desc.Format = DXGI_FORMAT_R32_TYPELESS;
        desc.Anonymous.Buffer = D3D12_BUFFER_SRV {
            FirstElement: first,
            NumElements: count,
            StructureByteStride: 0,
            Flags: D3D12_BUFFER_SRV_FLAG_RAW,
        };
    }
    // What the view was before it was made a raw one ([`beside_for`]).
    let was_structured = window.is_some();
    let element = element_size(&desc);
    // SAFETY: a buffer view's union member.
    let buffer = unsafe { &mut desc.Anonymous.Buffer };
    if window.is_none() {
        if element == 0 || offset % element != 0 {
            once!(
                offset,
                element,
                "buffer view not on an element of its host copy"
            );
            return None;
        }
        buffer.FirstElement += offset / element;
    }
    let (first, count, stride) = (buffer.FirstElement, buffer.NumElements, buffer.StructureByteStride);
    let raw = buffer.Flags.0 & D3D12_BUFFER_SRV_FLAG_RAW.0 != 0;
    let width = shadow.width();
    if !buffer_view_ok(desc.Format, first, count, stride, raw, width) {
        REFUSED_VIEWS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        once!(
            format = desc.Format.0,
            first,
            count,
            stride,
            raw,
            width,
            "buffer view the host would refuse left null"
        );
        return None;
    }
    // The console has no component mapping; one the host does not know is the default's.
    if desc.Shader4ComponentMapping != D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING {
        desc.Shader4ComponentMapping = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;
    }
    let host = host()?;
    // A live buffer and a slot of our heap; by byte offset where the device
    // has it (`crate::byteviews`), else by element as before.
    crate::byteviews::srv(&host.device, &shadow.buffer, &desc, element, at);
    let mut twin_same = false;
    if let Some(twin) = twin {
        let window = twin_window(desc.Format, first, count, stride, raw, width);
        if let Some((t_first, t_count, by)) = window {
            if can_reuse_at
                && by == 0
                && raw
                && desc.Format == DXGI_FORMAT_R32_TYPELESS
                && t_first == first
                && t_count == count
            {
                // `at` already holds the identical raw SRV descriptor.
                twin_same = true;
            } else {
                desc.Format = DXGI_FORMAT_R32_TYPELESS;
                desc.Anonymous.Buffer = D3D12_BUFFER_SRV {
                    FirstElement: t_first,
                    NumElements: t_count,
                    StructureByteStride: 0,
                    Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                };
                // A live buffer and a slot of our heap; the twin is a raw
                // view (4-byte elements), by byte offset where it can be.
                crate::byteviews::srv(&host.device, &shadow.buffer, &desc, 4, twin);
                let start = shadow.base_gpu() + t_first * 4;
                if by > 0
                    && !(beside_for(twin, by, false)
                        && (staged(false, 1).is_some_and(|s| s.ptr == twin.ptr)
                            || srv_twin_kind(was_structured, raw, by))
                        && move_raw(twin, start, t_count.saturating_mul(4), by))
                {
                    TWINS[2].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    copy_null_buffer_view(twin);
                }
            }
        } else {
            copy_null_buffer_view(twin);
        }
    }
    let buf = (view_len > 0 && view_extent() && start >= address && start - address < len.max(1))
        .then(|| (shadow.clone(), start, view_len));
    Some(MadeView {
        kept: Some(shadow.buffer.clone()),
        twin_same,
        tex: None,
        buf,
    })
}

/// An unordered access view of title buffer memory at `address` (`len`
/// bytes) on its host copy, as [`buffer_srv`]; false if the copy cannot be
/// written by shaders (upload memory).
/// shortcut: what shaders write stays in the host copy; title memory (and
/// so the CPU, and copies run on the CPU) does not see it.
fn buffer_uav(
    address: u64,
    len: u64,
    mut desc: D3D12_UNORDERED_ACCESS_VIEW_DESC,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
    twin: Option<D3D12_CPU_DESCRIPTOR_HANDLE>,
    can_reuse_at: bool,
) -> Option<MadeView> {
    let base_address = address;
    let mut shadow = crate::shadow::find(address, len)?;
    let unit = {
        // SAFETY: a buffer view's union member.
        let b = unsafe { desc.Anonymous.Buffer };
        if b.StructureByteStride > 0 {
            u64::from(b.StructureByteStride)
        } else if b.Flags.0 & D3D12_BUFFER_UAV_FLAG_RAW.0 != 0 {
            4
        } else {
            crate::resource::element(desc.Format.0 as u32).map_or(0, |(bytes, _)| bytes)
        }
    };
    // SAFETY: a buffer view's union member.
    let own = unsafe { &mut desc.Anonymous.Buffer };
    let start = address + own.FirstElement * unit;
    let view_len = u64::from(own.NumElements) * unit;
    let kind = (own.StructureByteStride, own.Flags.0 & D3D12_BUFFER_UAV_FLAG_RAW.0 != 0, desc.Format.0 as u32);
    let home = view_home(shadow.clone(), start, view_len, kind);
    let mut address = address;
    if !std::sync::Arc::ptr_eq(&home, &shadow) {
        // Its own bytes: it begins where they do.
        (shadow, address) = (home, start);
        own.FirstElement = 0;
    }
    if !shadow.uav_allowed() {
        once!("unordered access to a buffer whose host copy shaders cannot write");
        return None;
    }
    // SAFETY: a buffer view's union member.
    let buffer = unsafe { &mut desc.Anonymous.Buffer };
    let element = if buffer.StructureByteStride > 0 {
        u64::from(buffer.StructureByteStride)
    } else if buffer.Flags.0 & D3D12_BUFFER_UAV_FLAG_RAW.0 != 0 {
        4
    } else {
        crate::resource::element(desc.Format.0 as u32).map_or(0, |(bytes, _)| bytes)
    };
    let offset = shadow.offset(address);
    // A structured view as a raw view of the same bytes (see `raw_window`).
    let window = (desc.Format == DXGI_FORMAT_UNKNOWN)
        .then(|| raw_window(offset, buffer.FirstElement, buffer.NumElements, buffer.StructureByteStride))
        .flatten();
    if let Some((first, count)) = window {
        buffer.FirstElement = first;
        buffer.NumElements = count;
        buffer.StructureByteStride = 0;
        buffer.Flags = D3D12_BUFFER_UAV_FLAG_RAW;
    } else {
        if element == 0 || offset % element != 0 {
            once!(offset, element, "unordered buffer view not on an element of its host copy");
            return None;
        }
        buffer.FirstElement += offset / element;
    }
    buffer.CounterOffsetInBytes = 0;
    let (first, count, stride) = (buffer.FirstElement, buffer.NumElements, buffer.StructureByteStride);
    let raw = buffer.Flags.0 & D3D12_BUFFER_UAV_FLAG_RAW.0 != 0;
    if window.is_some() {
        // (Left out at first: every structured unordered access view was then
        // refused by `buffer_view_ok` and left null, runs 15 and 16.)
        desc.Format = DXGI_FORMAT_R32_TYPELESS;
    }
    let width = shadow.width();
    if !buffer_view_ok(desc.Format, first, count, stride, raw, width) {
        REFUSED_VIEWS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        once!(
            format = desc.Format.0,
            first,
            count,
            stride,
            raw,
            width,
            "unordered buffer view the host would refuse left null"
        );
        return None;
    }
    let host = host()?;
    // SAFETY: a live buffer and a slot of our heap.
    unsafe {
        host.device
            .CreateUnorderedAccessView(&shadow.buffer, None::<&ID3D12Resource>, Some(&desc), at)
    };
    let mut twin_same = false;
    if let Some(twin) = twin {
        let window = twin_window(desc.Format, first, count, stride, raw, width);
        if let Some((t_first, t_count, by)) = window {
            if can_reuse_at
                && by == 0
                && raw
                && desc.Format == DXGI_FORMAT_R32_TYPELESS
                && t_first == first
                && t_count == count
            {
                // `at` already holds the identical raw UAV descriptor.
                twin_same = true;
            } else {
                desc.Format = DXGI_FORMAT_R32_TYPELESS;
                desc.Anonymous.Buffer = D3D12_BUFFER_UAV {
                    FirstElement: t_first,
                    NumElements: t_count,
                    StructureByteStride: 0,
                    CounterOffsetInBytes: 0,
                    Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                };
                // SAFETY: a live buffer and a slot of our heap.
                unsafe {
                    host.device
                        .CreateUnorderedAccessView(&shadow.buffer, None::<&ID3D12Resource>, Some(&desc), twin);
                };
                let start = shadow.base_gpu() + t_first * 4;
                if by > 0 && !(beside_for(twin, by, true) && move_raw(twin, start, t_count.saturating_mul(4), by)) {
                    TWINS[2].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    copy_null_buffer_view(twin);
                }
            }
        } else {
            copy_null_buffer_view(twin);
        }
    }
    let buf = (view_len > 0 && view_extent() && start >= base_address && start - base_address < len.max(1))
        .then(|| (shadow.clone(), start, view_len));
    Some(MadeView {
        kept: Some(shadow.buffer.clone()),
        twin_same,
        tex: None,
        buf,
    })
}

/// Whether the host can make a shader (or unordered access) view of
/// `texture` in `format` (none: the texture's own). The console allows any
/// view; the host refuses (and removes the device for) views without the
/// resource's permission, of typed depth, and in another format than a
/// typed resource's. A view of a typed texture in another format of its
/// family takes the texture's format.
/// shortcut: such a view (sRGB of UNORM, say) reads without its
/// conversion; cast with castable formats if colors come out wrong.
fn fits(texture: &ID3D12Resource, mut format: Option<&mut DXGI_FORMAT>, unordered: bool) -> bool {
    use crate::resource::{DEPTH_FORMATS, family};
    // SAFETY: a live resource.
    let d = unsafe { texture.GetDesc() };
    let allowed = if unordered {
        d.Flags.0 & D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS.0 != 0
    } else {
        d.Flags.0 & D3D12_RESOURCE_FLAG_DENY_SHADER_RESOURCE.0 == 0
    };
    let own = d.Format.0 as u32;
    if !allowed || DEPTH_FORMATS.iter().any(|&(typed, _)| typed == own) {
        if unordered {
            crate::resource::DEPTH_UNORDERED[3].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        once!(
            unordered,
            format = own,
            flags = d.Flags.0,
            "view the host does not allow"
        );
        return false;
    }
    // Every family has more than one format, its typeless one first.
    let typeless = family(own) == own && family(own + 1) == own;
    if let Some(format) = format.as_deref_mut()
        && unordered
        && let Some(&(_, linear)) = crate::resource::SRGB
            .iter()
            .find(|&&(s, _)| s == format.0 as u32)
    {
        format.0 = linear as i32;
    }
    let view = format.as_ref().map_or(0, |f| f.0 as u32);
    // A typed unordered view in a format the host cannot store to
    // (B5G5R5A1_UNORM on NVIDIA) removes the device when made, in the
    // texture's own format too: the slot stays null, its writes dropped.
    // The format checked is the one the view is made in: a typed
    // texture's own unless the requested one is castable (below).
    let typed = if view == 0 || !typeless { own } else { view };
    if unordered && !(view == 0 && typeless) && !typed_store(typed) {
        once!(view = typed, own, "an unordered view in a format the host cannot store");
        return false;
    }
    if view == 0 {
        return !typeless;
    }
    // A view of a target whose format the host refuses, in the title's
    // format: in the stand-in the host copy has.
    if view != own && crate::resource::target_format(view) == own {
        if let Some(format) = format {
            *format = d.Format;
        }
        return true;
    }
    if family(view) != family(own) {
        once!(view, own, "view format of another family");
        return false;
    }
    if let Some(format) = format
        && !typeless
    {
        *format = d.Format;
    }
    true
}

/// Whether the host stores to typed unordered views of `format`.
fn typed_store(format: u32) -> bool {
    static KNOWN: Mutex<Vec<(u32, bool)>> = Mutex::new(Vec::new());
    let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&(_, ok)) = known.iter().find(|(f, _)| *f == format) {
        return ok;
    }
    let mut support = D3D12_FEATURE_DATA_FORMAT_SUPPORT {
        Format: DXGI_FORMAT(format as i32),
        ..Default::default()
    };
    let ok = host().is_some_and(|h| {
        // SAFETY: a plain query into a struct of its size.
        unsafe {
            h.device.CheckFeatureSupport(
                D3D12_FEATURE_FORMAT_SUPPORT,
                (&raw mut support).cast(),
                size_of_val(&support) as u32,
            )
        }
        .is_ok()
            && support.Support1.0 & D3D12_FORMAT_SUPPORT1_TYPED_UNORDERED_ACCESS_VIEW.0 != 0
    });
    known.push((format, ok));
    ok
}

/// The title's unordered access view of a depth texture, as a view of the
/// texture's colour twin `twin` ([`crate::resource::Twin`]): the same mip
/// and slices, in the colour format of the twin's family for a depth or
/// typeless format (R16_UNORM for 16-bit depth, R32_FLOAT for 32-bit; the
/// bits are the same). Without a description: mip 0 of every slice.
/// The twin of a stencil plane (R8) stands for the views of that plane
/// only, which become R8_UINT views of its one plane; `None` for a view of
/// the depth plane, which the twin does not stand for. The depth plane has
/// a twin of its own, viewed as a depth texture's without stencil: a view
/// in the format of the depth plane of a depth-stencil format (21, 46)
/// takes the twin's colour format too.
fn twin_uav(
    twin: &ID3D12Resource,
    desc: Option<&D3D12_UNORDERED_ACCESS_VIEW_DESC>,
) -> Option<D3D12_UNORDERED_ACCESS_VIEW_DESC> {
    // SAFETY: a live resource.
    let d = unsafe { twin.GetDesc() };
    let mut desc = desc.cloned().unwrap_or_else(|| {
        let mut all = D3D12_UNORDERED_ACCESS_VIEW_DESC {
            ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        if d.DepthOrArraySize > 1 {
            all.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE2DARRAY;
            all.Anonymous.Texture2DArray = D3D12_TEX2D_ARRAY_UAV {
                ArraySize: u32::from(d.DepthOrArraySize),
                ..Default::default()
            };
        }
        all
    });
    // A stencil plane's twin (R8 typeless, 60): the title's view is of the
    // stencil plane if it names plane 1 or a stencil view format (22, 47).
    if d.Format.0 == 60 {
        let mut plane = 0;
        match desc.ViewDimension {
            D3D12_UAV_DIMENSION_TEXTURE2D => {
                // SAFETY: the member the dimension names.
                let mut view = unsafe { desc.Anonymous.Texture2D };
                plane = std::mem::take(&mut view.PlaneSlice);
                desc.Anonymous.Texture2D = view;
            }
            D3D12_UAV_DIMENSION_TEXTURE2DARRAY => {
                // SAFETY: the member the dimension names.
                let mut view = unsafe { desc.Anonymous.Texture2DArray };
                plane = std::mem::take(&mut view.PlaneSlice);
                desc.Anonymous.Texture2DArray = view;
            }
            _ => {}
        }
        if plane != 1 && !matches!(desc.Format.0, 22 | 47) {
            return None;
        }
        desc.Format.0 = 62;
        return Some(desc);
    }
    // None, typeless and depth formats (R16: 0, 53, 55; R32: 0, 39, 40),
    // and those of a depth-stencil format's depth plane (19 to 21, 44 to
    // 46), for the twin of such a plane.
    desc.Format.0 = match (desc.Format.0, d.Format.0) {
        (0 | 53 | 55 | 19..=21 | 44..=46, 53) => 56,
        (0 | 39 | 40 | 19..=21 | 44..=46, 39) => 41,
        (other, _) => other,
    };
    Some(desc)
}

/// The bytes of the host's constant buffer view for a title's of `size`:
/// whole 256s, and at most the 64 KiB a shader can index. The host removes
/// the device for a larger view, and the title's heap holds such sizes in
/// slots it does not use.
fn constant_bytes(size: u32) -> u32 {
    const LARGEST: u32 = 64 << 10;
    size.min(LARGEST).next_multiple_of(256)
}

/// Renderer port 5 ([`crate::port_cbv`]): the constant buffer of `size` bytes
/// at `gpu` of `buffer` as a constant buffer view at `at` where it can be (on
/// 256 bytes; else a null one) and a raw view of its bytes at `twin`, which
/// translated shaders read. `false` (nothing made): not on 16 bytes.
fn constant_twinned(
    buffer: &ID3D12Resource,
    gpu: u64,
    size: u32,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
    twin: Option<D3D12_CPU_DESCRIPTOR_HANDLE>,
) -> bool {
    let Some(host) = host() else { return false };
    // SAFETY: a live buffer.
    let (base, width) = unsafe { (buffer.GetGPUVirtualAddress(), buffer.GetDesc().Width) };
    let Some(offset) = gpu.checked_sub(base).filter(|&o| o < width && crate::port_cbv::raw_ok(o)) else {
        return false;
    };
    let room = width - offset;
    let cbv = if gpu.is_multiple_of(256) && room >= 256 {
        D3D12_CONSTANT_BUFFER_VIEW_DESC {
            BufferLocation: gpu,
            SizeInBytes: constant_bytes(size).min((room & !255) as u32),
        }
    } else {
        D3D12_CONSTANT_BUFFER_VIEW_DESC::default()
    };
    let bytes = u64::from(constant_bytes(size)).min(room) & !3;
    // SAFETY: slots of our heaps; the ranges lie in the live buffer.
    unsafe {
        host.device.CreateConstantBufferView(Some(&cbv), at);
        if let Some(twin) = twin {
            let raw = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_SRV {
                        FirstElement: offset / 4,
                        NumElements: (bytes / 4) as u32,
                        StructureByteStride: 0,
                        Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                    },
                },
            };
            if bytes == 0 {
                null_buffer_view(twin);
            } else {
                crate::byteviews::srv(&host.device, buffer, &raw, 4, twin);
            }
            crate::port_cbv::twinned();
        }
    }
    true
}

/// Makes the host descriptor for `view` at `at`: the host resource it
/// views, or `None` if it cannot.
fn make(view: &View, at: D3D12_CPU_DESCRIPTOR_HANDLE) -> Option<Kept> {
    make_twinned_ex(view, at, None, false).map(|m| m.kept)
}

/// [`make`]; `twin`: where the raw twin of a buffer view goes
/// ([`raw_twins`]; a constant buffer's is the same view again, other views
/// have none). When `can_reuse_at` is true (`at` lies in a CPU-only heap) and
/// the raw twin would be bit-for-bit identical to `at`, skips creating the
/// duplicate descriptor at `twin` and returns `twin_same = true`.
fn make_twinned_ex(
    view: &View,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
    twin: Option<D3D12_CPU_DESCRIPTOR_HANDLE>,
    can_reuse_at: bool,
) -> Option<MadeView> {
    let host = host()?;
    let device = &host.device;
    match view {
        &View::Constant(address, size) => {
            let shadow = crate::shadow::find(address, u64::from(size))?;
            let gpu = shadow.gpu(address);
            if crate::port_cbv::on() {
                // Renderer port 5: shaders read constant buffers as raw bytes
                // through the twin; a constant buffer view there would be read
                // raw, with no end on AMD.
                return constant_twinned(&shadow.buffer, gpu, size, at, twin).then(|| MadeView {
                    kept: Some(shadow.buffer.clone()),
                    twin_same: false,
                    tex: None,
                    buf: None,
                });
            }
            if gpu % 256 != 0 {
                once!(
                    address = format_args!("{address:#x}"),
                    "constant buffer not 256-byte aligned on the host"
                );
                return None;
            }
            let desc = D3D12_CONSTANT_BUFFER_VIEW_DESC {
                BufferLocation: gpu,
                SizeInBytes: constant_bytes(size),
            };
            // SAFETY: slots of our heap; the range lies in the host copy.
            unsafe {
                device.CreateConstantBufferView(Some(&desc), at);
                if let Some(twin) = twin
                    && !can_reuse_at
                {
                    device.CreateConstantBufferView(Some(&desc), twin);
                }
            }
            Some(MadeView {
                kept: Some(shadow.buffer.clone()),
                twin_same: can_reuse_at && twin.is_some(),
                tex: None,
                buf: None,
            })
        }
        View::Shader(resource, desc) => {
            let resource = *resource as crate::object::This;
            // `VICTORY_ALIAS_VIEW=1`: a view placed in another format over a
            // texture the host writes (R9G9B9E5 over R32_UINT) views that
            // texture's own host copy directly when the host supports
            // castable formats.
            if let Some(words) = desc
                && let Some(source) = crate::resource::alias_view(resource, words[0])
            {
                let view_gen = source.view_gen.load(std::sync::atomic::Ordering::Acquire);
                let mut view = srv_desc(words);
                view.Format = DXGI_FORMAT_R9G9B9E5_SHAREDEXP;
                // SAFETY: a live texture and a slot of our heap.
                unsafe { device.CreateShaderResourceView(&source.texture, Some(&view), at) };
                let kept = Some(source.texture.clone());
                return Some(MadeView {
                    kept,
                    twin_same: false,
                    tex: Some((source, view_gen)),
                    buf: None,
                });
            }
            if let Some(copy) = crate::resource::host_copy(resource) {
                let view_gen = copy.view_gen.load(std::sync::atomic::Ordering::Acquire);
                let texture = &copy.texture;
                // The title's views of textures with a stencil plane, as it
                // describes them (format, dimension, component mapping, a
                // pad, then first level, levels, plane): each distinct one
                // once. They say how its shaders read the stencil plane
                // (the lighting takes each pixel's material class and its
                // "inside a room" bit from it).
                #[cfg(feature = "diagnostics")]
                {
                    // SAFETY: a live resource.
                    let own = unsafe { texture.GetDesc() }.Format.0;
                    if matches!(own, 19..=22 | 44..=47) {
                        static SEEN: Mutex<Vec<(i32, Option<[u32; 10]>)>> = Mutex::new(Vec::new());
                        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
                        if seen.len() < 64 && !seen.contains(&(own, *desc)) {
                            seen.push((own, *desc));
                            tracing::info!(
                                ?resource,
                                texture_format = own,
                                view = ?desc,
                                "shader view of a depth-stencil texture"
                            );
                        }
                    }
                }
                let mut desc = desc.as_ref().map(srv_desc);
                if !fits(texture, desc.as_mut().map(|d| &mut d.Format), false) {
                    return None;
                }
                // Levels on demand (`crate::tiles`): a texture made level by
                // level is shown from the first level that is the title's
                // and has memory, if the title's view starts before it (a
                // level without memory reads zeros: a black texture). The
                // title's own view mostly starts there already.
                if let Some(first) = crate::resource::first_shown(resource)
                    && first > 0
                {
                    // SAFETY: a live resource.
                    let own = unsafe { texture.GetDesc() };
                    // The texture's own view (the title gave none): all of it.
                    let whole = D3D12_SHADER_RESOURCE_VIEW_DESC {
                        Format: own.Format,
                        ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
                        Shader4ComponentMapping: 5768,
                        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                            Texture2D: D3D12_TEX2D_SRV {
                                MostDetailedMip: 0,
                                MipLevels: u32::MAX,
                                PlaneSlice: 0,
                                ResourceMinLODClamp: 0.0,
                            },
                        },
                    };
                    crate::tiles::show_from(desc.get_or_insert(whole), first, u32::from(own.MipLevels));
                }
                if copy.base > 0
                    && let Some(desc) = &mut desc
                {
                    from_base(desc, copy.base);
                    // SAFETY: a live texture.
                    clamp_view_mips(desc, u32::from(unsafe { texture.GetDesc() }.MipLevels));
                }
                // SAFETY: a live texture and a slot of our heap.
                unsafe {
                    device.CreateShaderResourceView(
                        texture,
                        desc.as_ref().map(std::ptr::from_ref),
                        at,
                    )
                };
                let kept = Some(texture.clone());
                Some(MadeView {
                    kept,
                    twin_same: false,
                    tex: Some((copy, view_gen)),
                    buf: None,
                })
            } else if let (Some((data, len)), Some(desc)) =
                (crate::resource::buffer_bytes(resource), desc)
            {
                buffer_srv(data as u64, len, srv_desc(desc), at, twin, can_reuse_at)
            } else {
                None
            }
        }
        View::Unordered(resource, _counter, desc) => {
            let resource = *resource as crate::object::This;
            let Some(copy) = crate::resource::host_copy(resource) else {
                return match (crate::resource::buffer_bytes(resource), desc) {
                    (Some((data, len)), Some(desc)) => {
                        buffer_uav(data as u64, len, uav_desc(desc), at, twin, can_reuse_at)
                    }
                    _ => None,
                };
            };
            let view_gen = copy.view_gen.load(std::sync::atomic::Ordering::Acquire);
            let texture = &copy.texture;
            // The first such views of depth textures are logged as the
            // title describes them (format, dimension, then mip, slices and
            // plane): they say which planes shaders write, and as what.
            if crate::resource::depth_and_unordered(resource) {
                static LOGGED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                if LOGGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 512 {
                    tracing::info!(
                        ?resource,
                        view = ?desc,
                        "unordered access view of a depth texture"
                    );
                }
            }
            let mut desc = desc.as_ref().map(uav_desc);
            // A depth texture's unordered access is its colour twin's: the
            // host gives a depth texture none.
            let twin = crate::resource::twin_resource(resource)
                .and_then(|twin| Some((twin, twin_uav(twin, desc.as_ref())?)))
                // A view of the depth plane of a texture with a stencil
                // plane: of that plane's own twin.
                .or_else(|| {
                    let twin = crate::resource::twin_plane_resource(resource)?;
                    Some((twin, twin_uav(twin, desc.as_ref())?))
                });
            let texture = match twin {
                Some((twin, view)) => {
                    desc = Some(view);
                    twin
                }
                None => texture,
            };
            if !fits(texture, desc.as_mut().map(|d| &mut d.Format), true) {
                return None;
            }
            // SAFETY: a live texture and a slot of our heap.
            unsafe {
                device.CreateUnorderedAccessView(
                    texture,
                    None::<&ID3D12Resource>,
                    desc.as_ref().map(std::ptr::from_ref),
                    at,
                )
            };
            let kept = Some(texture.clone());
            Some(MadeView {
                kept,
                twin_same: false,
                tex: Some((copy, view_gen)),
                buf: None,
            })
        }
        View::Sampler(words) => {
            // SAFETY: 13 words in the host's layout.
            let desc = crate::mip_bias::adjust(unsafe {
                std::ptr::from_ref(words)
                    .cast::<D3D12_SAMPLER_DESC>()
                    .read_unaligned()
            });
            // SAFETY: a slot of our sampler heap.
            unsafe { device.CreateSampler(&desc, at) };
            Some(MadeView {
                kept: None,
                twin_same: false,
                tex: None,
                buf: None,
            })
        }
        View::ConsoleSampler(words) => {
            let desc = crate::mip_bias::adjust_console(words);
            // SAFETY: a slot of our sampler heap.
            unsafe { device.CreateSampler(&desc, at) };
            Some(MadeView {
                kept: None,
                twin_same: false,
                tex: None,
                buf: None,
            })
        }
        View::Placed(unordered, resource, desc) => {
            if let Some(view) = placed_texture(view) {
                return make_twinned_ex(&view, at, None, false);
            }
            const BUFFER: u32 = 1;
            if resource[0] != BUFFER {
                let at = u64::from(desc[10]) | u64::from(desc[11]) << 32;
                if *unordered || at != 0 {
                    // shortcut: unordered access to a texture the title placed
                    // itself is not mirrored; give it a resource as shader
                    // views of such textures get when a dispatch writes one.
                    // Each texture is said once (the first 64), with how many times
                    // such a view was asked for so far: what shaders write through
                    // them is lost.
                    static SAID: Mutex<std::collections::BTreeSet<u64>> = Mutex::new(std::collections::BTreeSet::new());
                    static TIMES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                    let times = TIMES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
                    if (said.len() < 64 && said.insert(at)) || times.is_power_of_two() {
                        tracing::warn!(
                            address = format_args!("{at:#x}"),
                            unordered = *unordered,
                            times,
                            "placed texture view not mirrored (null): resource {resource:?}, view {:?}",
                            &desc[..10]
                        );
                    }
                }
                return None;
            }
            // The resource description's width, after the alignment.
            let len = u64::from(resource[4]) | u64::from(resource[5]) << 32;
            let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
            let words: &[u32; 10] = desc[..10].try_into().unwrap_or(&[0; 10]);
            // An empty title buffer: nothing to view, and no host copy to
            // look for (#70: such views were in flight at device removals).
            if len == 0 {
                return None;
            }
            if *unordered {
                buffer_uav(address, len, uav_desc(words), at, twin, can_reuse_at)
            } else {
                buffer_srv(address, len, srv_desc(words), at, twin, can_reuse_at)
            }
        }
    }
}

/// The view `desc` of a texture, of a host copy of its levels from `base`
/// on (`crate::resource::held_only`). What it shows of larger ones, if any,
/// is left out.
fn from_base(desc: &mut D3D12_SHADER_RESOURCE_VIEW_DESC, base: u32) {
    if desc.ViewDimension != D3D12_SRV_DIMENSION_TEXTURE2D {
        return;
    }
    // SAFETY: the member its dimension says.
    let t = unsafe { &mut desc.Anonymous.Texture2D };
    let lost = base.saturating_sub(t.MostDetailedMip);
    t.MostDetailedMip = t.MostDetailedMip.saturating_sub(base);
    if t.MipLevels != u32::MAX {
        t.MipLevels = t.MipLevels.saturating_sub(lost).max(1);
    }
    t.ResourceMinLODClamp = (t.ResourceMinLODClamp - base as f32).max(0.0);
}

/// Keep a shortened texture's explicit SRV mip range within its host copy.
fn clamp_view_mips(desc: &mut D3D12_SHADER_RESOURCE_VIEW_DESC, levels: u32) {
    fn clamp(first: &mut u32, count: &mut u32, levels: u32) {
        let levels = levels.max(1);
        *first = (*first).min(levels - 1);
        if *count != u32::MAX {
            *count = (*count).clamp(1, levels - *first);
        }
    }
    // SAFETY: each arm accesses the union member named by the dimension.
    unsafe {
        match desc.ViewDimension {
            D3D12_SRV_DIMENSION_TEXTURE2D => {
                let t = &mut desc.Anonymous.Texture2D;
                clamp(&mut t.MostDetailedMip, &mut t.MipLevels, levels);
            }
            D3D12_SRV_DIMENSION_TEXTURE2DARRAY => {
                let t = &mut desc.Anonymous.Texture2DArray;
                clamp(&mut t.MostDetailedMip, &mut t.MipLevels, levels);
            }
            D3D12_SRV_DIMENSION_TEXTURECUBE => {
                let t = &mut desc.Anonymous.TextureCube;
                clamp(&mut t.MostDetailedMip, &mut t.MipLevels, levels);
            }
            D3D12_SRV_DIMENSION_TEXTURECUBEARRAY => {
                let t = &mut desc.Anonymous.TextureCubeArray;
                clamp(&mut t.MostDetailedMip, &mut t.MipLevels, levels);
            }
            _ => {}
        }
    }
}

/// Writes of a slot with another view of the placed texture it showed,
/// since the start: the slot kept showing the old view.
pub(crate) static KEPT_VIEWS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Whether a slot written with another view of the placed texture it
/// shows keeps showing the old one until the new is made;
/// `VICTORY_KEEP_VIEWS=0` makes it null at once, as before.
fn keep_views() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_KEEP_VIEWS").is_none_or(|v| v != "0"))
}

/// What the texture view a slot is written with has to do with the one it
/// shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kin {
    /// A view of the same placed texture ([`same_placed_texture`]).
    Same,
    /// A texture of the same description placed elsewhere (moved, or one of
    /// its kind).
    Moved,
    /// One of the same format and shape in another size: the same texture
    /// with more or fewer levels, as a title streams it.
    Sized,
    /// A view of the same dimension, of another texture.
    Other,
    /// A view no shader that reads the one can read.
    None,
}

impl Kin {
    /// Whether the slot goes on showing what it shows, by [`keep_shown`].
    fn kept(self, keep: u8) -> bool {
        match self {
            Kin::Same => true,
            Kin::Moved | Kin::Sized => keep >= 1,
            Kin::Other => keep >= 2,
            Kin::None => false,
        }
    }
}

/// [`Kin`] of the view `old`, which a slot shows, and `new`.
fn kin(old: &View, new: &View) -> Kin {
    if same_placed_texture(old, new) {
        return Kin::Same;
    }
    if let (View::Placed(false, a, from), View::Placed(false, b, to)) = (old, new) {
        if a[0] == 1 || b[0] == 1 || from[1] != to[1] {
            return Kin::None;
        }
        // (Width, 64 bits, height, depth and levels, format: words 4 to 8.)
        if a[0] == b[0] && a[2..13] == b[2..13] {
            return Kin::Moved;
        }
        let (wide, high) = ([a[4], b[4]].map(u64::from), [a[6], b[6]].map(u64::from));
        return if from[0] == to[0] && a[0] == b[0] && wide[0] * high[1] == wide[1] * high[0] {
            Kin::Sized
        } else {
            Kin::Other
        };
    }
    let dimension = |view: &View| match view {
        View::Placed(false, resource, desc) if resource[0] != 1 => desc[1],
        View::Shader(r, Some(desc)) if crate::resource::buffer_bytes(*r as crate::object::This).is_none() => desc[1],
        _ => 0,
    };
    match (dimension(old), dimension(new)) {
        (0, _) | (_, 0) => Kin::None,
        (a, b) if a == b => Kin::Other,
        _ => Kin::None,
    }
}

/// Whether a slot that is written with a view of another texture goes on
/// showing the one it shows until the new one is made and its upload has run
/// (`VICTORY_KEEP_SHOWN`): 0: never, it reads as zeros, then as the neutral
/// texture; 1: one of the same kind in another place or size; 2: any of the
/// same dimension.
fn keep_shown() -> u8 {
    #[cfg(feature = "diagnostics")]
    if let Some(on) = crate::ab::pick("VICTORY_KEEP_SHOWN") {
        return if on { 2 } else { 0 };
    }
    static KEEP: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *KEEP.get_or_init(|| std::env::var("VICTORY_KEEP_SHOWN").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(1))
}

/// Slots that showed a texture and were written with a view of another,
/// since the start, by [`Kin`] (moved, sized, other, none), and those of
/// them that kept what they showed.
static REWRITTEN: [std::sync::atomic::AtomicU64; 5] = [const { std::sync::atomic::AtomicU64::new(0) }; 5];

fn rewritten(kin: Kin, kept: bool) {
    use std::sync::atomic::Ordering::Relaxed;
    let class = match kin {
        Kin::Moved | Kin::Same => 0,
        Kin::Sized => 1,
        Kin::Other => 2,
        Kin::None => 3,
    };
    REWRITTEN[class].fetch_add(1, Relaxed);
    REWRITTEN[4].fetch_add(u64::from(kept), Relaxed);
    let n: u64 = REWRITTEN[..4].iter().map(|n| n.load(Relaxed)).sum();
    if n.is_multiple_of(5000) {
        tracing::info!(
            "slots that showed a texture and were written with another, since the start: {} of the same kind elsewhere, {} of another size, {} others, {} of another dimension; {} of them kept what they showed meanwhile (VICTORY_KEEP_SHOWN)",
            REWRITTEN[0].load(Relaxed),
            REWRITTEN[1].load(Relaxed),
            REWRITTEN[2].load(Relaxed),
            REWRITTEN[3].load(Relaxed),
            REWRITTEN[4].load(Relaxed)
        );
    }
}

/// Diagnostics: whether a texture that a slot showed until its new one came
/// holds the new one's bytes (the title moved it), by the bytes their host
/// copies were filled from: equal, different, not known.
#[cfg(feature = "diagnostics")]
fn same_bytes(old: u64, new: u64) {
    use std::sync::atomic::Ordering::Relaxed;
    static SEEN: [std::sync::atomic::AtomicU64; 6] = [const { std::sync::atomic::AtomicU64::new(0) }; 6];
    let view = |key: u64| view_at(key as u32, (key >> 32) as u32);
    let (Some(old), Some(new)) = (view(old), view(new)) else {
        return;
    };
    let held = |view: &View| {
        let View::Placed(false, resource, desc) = view else {
            return None;
        };
        let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
        crate::resource::texture_held(crate::resource::texture_at_made(address, resource)?)
    };
    let class = match kin(&old, &new) {
        Kin::Moved => 0,
        Kin::Same | Kin::None => return,
        _ => 3,
    };
    let which = match (held(&old), held(&new)) {
        (Some(a), Some(b)) if a == b => 0,
        (Some(a), Some(b)) if a.0 == b.0 => 1,
        _ => 2,
    };
    SEEN[class + which].fetch_add(1, Relaxed);
    let n: u64 = SEEN.iter().map(|n| n.load(Relaxed)).sum();
    if n.is_multiple_of(1000) {
        let seen: Vec<u64> = SEEN.iter().map(|n| n.load(Relaxed)).collect();
        tracing::info!(
            "slots that went on showing another texture until the new one came, since the start: of one of the same kind elsewhere {} had the new one's bytes, {} others, {} not known; of others {}, {}, {}",
            seen[0], seen[1], seen[2], seen[3], seen[4], seen[5]
        );
    }
}

/// For `crate::popwatch`, since the start: slots made null as they were
/// written with another texture, such that kept the old one, slots given the
/// neutral texture, slots made null as their memory was another's.
#[cfg(feature = "diagnostics")]
pub(crate) fn pop_causes() -> [u64; 4] {
    use std::sync::atomic::Ordering::Relaxed;
    let all: u64 = REWRITTEN[..4].iter().map(|n| n.load(Relaxed)).sum();
    let kept = REWRITTEN[4].load(Relaxed);
    [all.saturating_sub(kept), kept, LATE[3].load(Relaxed), STALE[0].load(Relaxed)]
}

/// Whether a slot already made from its record is told so without the lock
/// (`VICTORY_QUICK_MIRROR=0`: with it, as before).
fn quick_mirror() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_QUICK_MIRROR").is_none_or(|v| v != "0"))
}

/// Whether repeated writes of the same kind of null view skip the driver
/// call that would make it again (`VICTORY_OPT_VIEW_MIRROR=0`: every write
/// makes it, as before). On by default, as larp's `LARP_OPT_VIEW_MIRROR`;
/// the skip is [`HostHeap::mirror`]'s alone, over [`HostHeap::null_kind`].
fn view_mirror() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_OPT_VIEW_MIRROR").is_none_or(|v| v != "0"))
}

/// Since the start: null views [`view_mirror`] left as they were instead of
/// making them again (the win of the mirror is measured by this counter and
/// the title-write metrics, not by `mk_lmiss`, which buckets the table path).
pub(crate) static NULL_MIRROR_SKIPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// `VICTORY_DESCRIPTOR_STRIPES=0|1|2` (default 0, restart to change): how
/// [`Made`] maps a slot to its lock. 0: the original 512 unpadded locks,
/// `index % 512`. 1/2: the slot hashed into at most 1024/16384 cache-line
/// padded locks, which spreads the regular strides the modulo collides on
/// (the benchmark `tools/descriptor_locks.rs` measures exactly these
/// mappings). Read once: the mapping is fixed for every heap's life.
fn stripes_mode() -> u8 {
    static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| {
        std::env::var("VICTORY_DESCRIPTOR_STRIPES")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .filter(|&m| m == 1 || m == 2)
            .unwrap_or(0)
    })
}

/// The records last seen of a heap, held ([`HostHeap::copied_begin`]).
pub(crate) struct Copied<'a> {
    at: *mut u8,
    len: usize,
    step: usize,
    _held: std::sync::MutexGuard<'a, Vec<u8>>,
}

// SAFETY: the bytes are reached through `changes` alone, whose callers take
// parts apart from one another; the guard stays with the thread that has it.
unsafe impl Sync for Copied<'_> {}

impl Copied<'_> {
    /// The slots of `records` (as the title has them now, from slot `first`
    /// on) that are not the ones last seen, which they are from here on.
    /// (`records`: as the caller read them, through the kernel, which fails on
    /// a page the title unmapped meanwhile where a read in place would fault:
    /// the title unmaps heap pages too.)
    ///
    /// # Safety
    /// No other call beside this one has any of these slots.
    pub(crate) unsafe fn changes(&self, first: u32, records: &[u8], out: &mut Vec<u32>) {
        let at = first as usize * self.step;
        let end = (at + records.len()).min(self.len);
        if at >= end {
            return;
        }
        // SAFETY: within the records held; the caller's slots alone.
        let last = unsafe { std::slice::from_raw_parts_mut(self.at.add(at), end - at) };
        changed_records(last, &records[..end - at], self.step, first, out);
    }

    /// As [`Copied::changes`], reading 32-byte records directly from `title`
    /// via AVX2 `safecopy::changed` without copying the page through the kernel.
    ///
    /// # Safety
    /// As [`Copied::changes`]; `title` is title memory (read via fault-recovering
    /// `safecopy::changed`).
    pub(crate) unsafe fn changes_in_place(
        &self,
        first: u32,
        title: *const u8,
        count: usize,
        bits: &mut Vec<u64>,
        out: &mut Vec<u32>,
    ) -> bool {
        let at = first as usize * self.step;
        let count = count.min(self.len.saturating_sub(at) / 32);
        if self.step != 32 || count == 0 {
            return true;
        }
        bits.clear();
        bits.resize(count.div_ceil(64), 0);
        // SAFETY: within the records held; the caller's slots alone.
        let whole = unsafe { crate::safecopy::changed(title, self.at.add(at), count, bits) };
        for (n, &word) in bits.iter().enumerate() {
            let mut word = word;
            while word != 0 {
                out.push(first + (n * 64) as u32 + word.trailing_zeros());
                word &= word - 1;
            }
        }
        whole
    }

    /// The `count` records last seen from slot `first` on (fewer where the
    /// heap ends).
    ///
    /// # Safety
    /// As [`Copied::changes`]: no other call beside this one has any of
    /// these slots.
    pub(crate) unsafe fn seen(&self, first: u32, count: usize) -> &[u8] {
        let at = (first as usize * self.step).min(self.len);
        let len = (count * self.step).min(self.len - at);
        // SAFETY: within the records held; the caller's slots alone.
        unsafe { std::slice::from_raw_parts(self.at.add(at), len) }
    }
}

/// The records (`step` bytes each, the first is slot `first`) that differ
/// between `last` and `records` (of one length) go into `out` and `last`.
/// Most of a changed page is as it was: it is looked at sixteen records at a
/// time.
fn changed_records(last: &mut [u8], records: &[u8], step: usize, first: u32, out: &mut Vec<u32>) {
    const AT_A_TIME: usize = 16;
    let block = AT_A_TIME * step;
    for (b, (old, new)) in last.chunks_mut(block).zip(records.chunks(block)).enumerate() {
        if old == new {
            continue;
        }
        for (n, (old, new)) in old.chunks_exact_mut(step).zip(new.chunks_exact(step)).enumerate() {
            if old != new {
                old.copy_from_slice(new);
                out.push(first + (b * AT_A_TIME + n) as u32);
            }
        }
    }
}

#[cfg(test)]
mod changed_records_tests {
    use super::changed_records;

    #[test]
    fn changed_records_are_those_that_differ_one_by_one() {
        for (step, count) in [(32usize, 128usize), (32, 2048), (16, 77), (32, 5), (32, 17)] {
            let mut seed = 7u64;
            let mut random = move || {
                seed = seed.wrapping_mul(0x5851_F42D_4C95_7F2D).wrapping_add(0x1405_7B7E_F767_814F);
                (seed >> 33) as usize
            };
            let mut last: Vec<u8> = (0..step * count).map(|_| random() as u8).collect();
            let mut now = last.clone();
            let mut differ = Vec::new();
            for slot in 0..count {
                if random() % 9 == 0 {
                    now[slot * step + random() % step] ^= 1 + (random() % 255) as u8;
                    differ.push(1000 + slot as u32);
                }
            }
            let mut out = Vec::new();
            changed_records(&mut last, &now, step, 1000, &mut out);
            assert_eq!(out, differ);
            assert_eq!(last, now);
            out.clear();
            changed_records(&mut last, &now, step, 1000, &mut out);
            assert!(out.is_empty());
        }
    }
}

/// Whether both are shader views of one texture the title placed in
/// memory: the same address and the same resource description, whatever
/// part of it each shows.
fn same_placed_texture(a: &View, b: &View) -> bool {
    match (a, b) {
        (View::Placed(false, resource, desc), View::Placed(false, other, other_desc)) => {
            // (Words 1 and 13 are the filler of the description's layout, not
            // part of what a texture is: `crate::resource::texture_at`.)
            let same = |from: usize, to: usize| resource[from..to] == other[from..to];
            resource[0] != 1 && resource[0] == other[0] && same(2, 13) && desc[10..12] == other_desc[10..12]
        }
        _ => false,
    }
}

/// A shader or unordered access view of a texture the title placed in
/// memory itself, as a view of the resource made for that memory (on first
/// use).
pub(crate) fn placed_texture(view: &View) -> Option<View> {
    const BUFFER: u32 = 1;
    const TARGET_DEPTH_UNORDERED: u32 = 0x7;
    let &View::Placed(unordered, mut resource, ref desc) = view else {
        return None;
    };
    if resource[0] == BUFFER {
        return None;
    }
    let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
    let words = desc[..10].try_into().ok();
    if unordered {
        let texture = crate::resource::uav_texture_at(address, &resource, desc[0])?;
        Some(View::Unordered(texture as usize, 0, words))
    } else {
        // Shader views placed in memory take their texels either from title
        // memory or from `TARGETS_AT` (`resource::alias_of`): clear target
        // flags the title left on the resource description so this view
        // never replaces that target in `TARGETS_AT`.
        resource[12] &= !TARGET_DEPTH_UNORDERED;
        let texture = crate::resource::texture_at(address, &resource)?;
        crate::resource::want_level(texture, crate::resource::first_mip(desc));
        Some(View::Shader(texture as usize, words))
    }
}

/// Compact tag for the null descriptor kind currently resident in a title
/// slot ([`HostHeap::null_kind`]): `0` = non-null or texture-specific null
/// (never skipped), `1` = null CBV, `2` = null raw buffer SRV, `3` = null
/// typed buffer UAV, `4` = default null 2D SRV.
///
/// Five kinds, not larp's seven: our buffer UAV null is always the one typed
/// `R32_UINT` BUFFER ([`null_for`]), where larp's `null_uav_buffer_desc`
/// distinguishes raw, float and unsigned nulls.
const NULL_KIND_OTHER: u8 = 0;
const NULL_KIND_CBV: u8 = 1;
const NULL_KIND_BUF_SRV: u8 = 2;
const NULL_KIND_BUF_UAV: u8 = 3;
const NULL_KIND_DEFAULT_SRV: u8 = 4;

/// The kind of null descriptor [`null_for`] makes for `view`: an exact
/// mirror of its match arms (the buffer predicates are its own, not
/// `View::is_buffer`, which does not cover every arm). Texture-specific
/// nulls ([`null_like`], [`null_uav_desc`]) are [`NULL_KIND_OTHER`]: each
/// keeps the title's dimension, so no two are interchangeable.
fn null_kind_for(view: &View) -> u8 {
    let is_buffer = |r: &usize| crate::resource::buffer_bytes(*r as crate::object::This).is_some();
    match view {
        View::Constant(..) => NULL_KIND_CBV,
        View::Unordered(r, _, desc) if is_buffer(r) || desc.is_some_and(|d| d[1] == 1) => NULL_KIND_BUF_UAV,
        View::Placed(true, resource, _) if resource[0] == 1 => NULL_KIND_BUF_UAV,
        View::Shader(r, desc) if is_buffer(r) || desc.is_some_and(|d| d[1] == 1) => NULL_KIND_BUF_SRV,
        View::Placed(false, resource, _) if resource[0] == 1 => NULL_KIND_BUF_SRV,
        View::Unordered(..) | View::Placed(true, ..) => NULL_KIND_OTHER,
        // `null_like` makes a texture null for dimensions 2..=10 and falls
        // back to `null_view` for anything else.
        View::Shader(_, Some(desc)) if (2..=10).contains(&desc[1]) => NULL_KIND_OTHER,
        View::Placed(false, _, desc) if (2..=10).contains(&desc[1]) => NULL_KIND_OTHER,
        _ => NULL_KIND_DEFAULT_SRV,
    }
}

/// Whether [`HostHeap::mirror`] may leave the slot's null descriptor as it
/// is: the flag on, the slot in the title's own share (a slot the adaptive
/// split promoted from the dynamic region may hold a descriptor written by
/// a path that notes no kind), nothing made from it since (`shown == 0`),
/// and the resident kind exactly the non-texture kind about to be made
/// again. The skip covers the staging copy too ([`HostHeap::put`]): the
/// staging slot holds whatever this thread made last, not this null.
fn null_mirror_skip(on: bool, own: bool, shown: u64, wanted: u8, kind: Option<u8>) -> bool {
    on && own && shown == 0 && wanted != NULL_KIND_OTHER && kind == Some(wanted)
}

/// A null view of the kind `view` is, for a slot whose view the host
/// cannot make: unordered access (to a buffer or a 2D texture) or a shader
/// view. Writes to it are dropped, reads give zeros.
fn null_for(view: &View, at: D3D12_CPU_DESCRIPTOR_HANDLE) {
    let Some(host) = host() else { return };
    let is_buffer = |r: &usize| crate::resource::buffer_bytes(*r as crate::object::This).is_some();
    // Unordered views: whether a buffer, and the title's view dimension.
    let (buffer, dimension) = match view {
        View::Unordered(r, _, desc) => (
            is_buffer(r) || desc.is_some_and(|d| d[1] == 1),
            desc.map(|d| d[1]),
        ),
        View::Placed(true, resource, desc) => (resource[0] == 1, Some(desc[1])),
        // Shader views of buffers read nothing through a null buffer view:
        // a null 2D view where the shader expects a buffer is a mismatch
        // the hardware does not survive in general (GPU-based validation
        // reports it).
        View::Shader(r, desc) if is_buffer(r) || desc.is_some_and(|d| d[1] == 1) => {
            return null_buffer_view(at);
        }
        View::Placed(false, resource, _) if resource[0] == 1 => return null_buffer_view(at),
        // Textures: a null view of the title's dimension (1D, arrays, 3D,
        // cubes), not always 2D.
        View::Shader(_, Some(desc)) => return null_like(desc, at),
        View::Placed(false, _, desc) => {
            return null_like(desc[..10].try_into().unwrap_or(&[0; 10]), at);
        }
        View::Constant(..) => {
            let desc = D3D12_CONSTANT_BUFFER_VIEW_DESC::default();
            // SAFETY: a slot of our heap; a zero location makes a null view.
            return unsafe { host.device.CreateConstantBufferView(Some(&desc), at) };
        }
        _ => return null_view(at),
    };
    let desc = if buffer {
        D3D12_UNORDERED_ACCESS_VIEW_DESC {
            Format: DXGI_FORMAT_R32_UINT,
            ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
            ..Default::default()
        }
    } else {
        null_uav_desc(dimension)
    };
    // SAFETY: a slot of our heap; a null resource is allowed with a desc.
    unsafe {
        host.device.CreateUnorderedAccessView(
            None::<&ID3D12Resource>,
            None::<&ID3D12Resource>,
            Some(&desc),
            at,
        )
    };
}

/// A null texture UAV of the title's view dimension (1D, 1D or 2D arrays,
/// 3D), 2D if it names none: a 2D null view where the shader writes a 3D
/// texture is a mismatch GPU-based validation reports (the world's wind
/// field, CS_CopyWindFieldBeforeUpdateWithSmooth, 2026-11-24).
fn null_uav_desc(dimension: Option<u32>) -> D3D12_UNORDERED_ACCESS_VIEW_DESC {
    let mut desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
        Format: DXGI_FORMAT_R32_UINT,
        ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
        ..Default::default()
    };
    match dimension.map(|d| D3D12_UAV_DIMENSION(d as i32)) {
        Some(D3D12_UAV_DIMENSION_TEXTURE1D) => {
            desc.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE1D;
        }
        Some(D3D12_UAV_DIMENSION_TEXTURE1DARRAY) => {
            desc.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE1DARRAY;
            desc.Anonymous.Texture1DArray = D3D12_TEX1D_ARRAY_UAV {
                ArraySize: 1,
                ..Default::default()
            };
        }
        Some(D3D12_UAV_DIMENSION_TEXTURE2DARRAY) => {
            desc.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE2DARRAY;
            desc.Anonymous.Texture2DArray = D3D12_TEX2D_ARRAY_UAV {
                ArraySize: 1,
                ..Default::default()
            };
        }
        Some(D3D12_UAV_DIMENSION_TEXTURE3D) => {
            desc.ViewDimension = D3D12_UAV_DIMENSION_TEXTURE3D;
            desc.Anonymous.Texture3D = D3D12_TEX3D_UAV {
                WSize: u32::MAX,
                ..Default::default()
            };
        }
        _ => {}
    }
    desc
}

/// A buffer view that reads zeros (raw, as translated shaders mostly read
/// buffers).
fn null_buffer_view(at: D3D12_CPU_DESCRIPTOR_HANDLE) {
    let Some(host) = host() else { return };
    let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R32_TYPELESS,
        ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Buffer: D3D12_BUFFER_SRV {
                NumElements: 1,
                Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                ..Default::default()
            },
        },
    };
    // SAFETY: a slot of our heap; a null resource is allowed with a desc.
    unsafe {
        host.device
            .CreateShaderResourceView(None::<&ID3D12Resource>, Some(&desc), at)
    };
}

/// A texture view that reads zeros with the dimension (and mip and array
/// counts) of the title's description `words`; 2D if it names none.
fn null_like(words: &[u32; 10], at: D3D12_CPU_DESCRIPTOR_HANDLE) {
    const TEXTURES: std::ops::RangeInclusive<u32> = 2..=10;
    if !TEXTURES.contains(&words[1]) {
        return null_view(at);
    }
    let Some(host) = host() else { return };
    // One mip, one slice or cube, plane 0: fields a null view still checks.
    let mut w = [0u32; 10];
    w[1] = words[1];
    match words[1] {
        6 => {}
        7 => w[5] = 1,
        3 | 5 | 10 => (w[5], w[7]) = (1, 1),
        _ => w[5] = 1,
    }
    let mut desc = srv_desc(&w);
    desc.Format = DXGI_FORMAT_R8G8B8A8_UNORM;
    desc.Shader4ComponentMapping = D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING;
    // SAFETY: a slot of our heap; a null resource is allowed with a desc.
    unsafe {
        host.device
            .CreateShaderResourceView(None::<&ID3D12Resource>, Some(&desc), at)
    };
}

/// A view that reads zeros, for slots whose view the host cannot make.
/// shortcut: slots with no view at all (kind unknown) get this null 2D
/// view; null buffer views there did not stop the world's low-address
/// page faults (2026-11-24, run w10), so they are not the cause.
fn null_view(at: D3D12_CPU_DESCRIPTOR_HANDLE) {
    let Some(host) = host() else { return };
    let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D12_TEX2D_SRV {
                MipLevels: 1,
                ..Default::default()
            },
        },
    };
    // SAFETY: a slot of our heap; a null resource is allowed with a desc.
    unsafe {
        host.device
            .CreateShaderResourceView(None::<&ID3D12Resource>, Some(&desc), at)
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A view of a host copy that begins at a later level shows the same
    /// levels of it.
    #[test]
    fn views_count_from_the_first_level_of_the_host_copy() {
        let view = |first, levels, clamp| {
            let mut desc = srv_desc(&[98, 4, 5768, 0, first, levels, 0, 0, 0, 0]);
            desc.Anonymous.Texture2D.ResourceMinLODClamp = clamp;
            from_base(&mut desc, 3);
            // SAFETY: the member its dimension says.
            let t = unsafe { desc.Anonymous.Texture2D };
            (t.MostDetailedMip, t.MipLevels, t.ResourceMinLODClamp)
        };
        assert_eq!(view(3, 4, 0.0), (0, 4, 0.0));
        assert_eq!(view(5, u32::MAX, 5.5), (2, u32::MAX, 2.5));
        // (Two levels the copy has not.)
        assert_eq!(view(1, 4, 0.0), (0, 2, 0.0));
    }

    /// 2D textures and arrays have a neutral stand-in, others a null view.
    #[test]
    fn a_texture_not_there_yet_has_a_neutral_stand_in() {
        let Some(host) = host() else { return };
        // SAFETY: plain heap creation and queries.
        unsafe {
            let heap: ID3D12DescriptorHeap = host
                .device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: 1,
                    ..Default::default()
                })
                .unwrap();
            let at = heap.GetCPUDescriptorHandleForHeapStart();
            let view = |dimension| View::Shader(0, Some([98, dimension, 5768, 0, 0, 1, 0, 1, 0, 0]));
            assert!(neutral_for(&view(4), at).is_some());
            assert!(neutral_for(&view(5), at).is_some());
            // 1D, 3D and cube views: a stand-in of their kind
            // (`VICTORY_NEUTRAL_ALL_KINDS`), else a null view.
            for dimension in [2, 3, 8, 9, 10] {
                assert_eq!(
                    neutral_for(&view(dimension), at).is_some(),
                    neutral_all_kinds(),
                    "dimension {dimension}"
                );
            }
            // Multisampled views never.
            assert!(neutral_for(&view(6), at).is_none());
            assert!(host.device.GetDeviceRemovedReason().is_ok());
        }
    }

    /// Memory past the levels a slot's view shows is not its texture's.
    #[test]
    fn a_view_of_smaller_levels_is_not_told_of_memory_past_them() {
        let mut spans = Spans::default();
        spans.note(1, 0x10000, 0x50000, true);
        spans.shows(1, 3, 0x12000);
        spans.note(2, 0x10000, 0x50000, true);
        spans.shows(2, 0, 0x50000);
        assert_eq!(spans.slots_holding(0x11000, 0x11800), vec![1, 2]);
        assert_eq!(spans.slots_holding(0x20000, 0x21000), vec![2]);
        assert_eq!(spans.slots_in(0x20000, 0x21000), vec![2]);
        spans.forget(2);
        assert!(spans.slots_in(0x20000, 0x21000).is_empty());
        assert_eq!(spans.slots_in(0x0, 0x10001), vec![1]);
    }

    /// A texture filled with less than was mapped is looked at again, but
    /// not for ever: memory that is shown and cannot be read ends it, and a
    /// filling that got everything starts the count anew.
    #[test]
    fn a_short_filling_is_looked_at_again_a_few_times() {
        // An address no other test names.
        let start = 0x7fee_1234_0000u64;
        let pending = || super::SHORT.lock().unwrap().0.remove(&start);
        for _ in 0..super::SHORT_IN_A_ROW {
            super::read_short(start);
            assert!(pending());
        }
        super::read_short(start);
        assert!(!pending());
        super::read_all(start);
        super::read_short(start);
        assert!(pending());
        super::read_all(start);
    }

    /// A null texture UAV keeps the title's dimension (3D for the world's
    /// wind field), and is 2D when the title names none.
    #[test]
    fn null_uavs_keep_the_titles_dimension() {
        let d = null_uav_desc(Some(8));
        assert_eq!(d.ViewDimension, D3D12_UAV_DIMENSION_TEXTURE3D);
        // SAFETY: the member the dimension names.
        assert_eq!(unsafe { d.Anonymous.Texture3D.WSize }, u32::MAX);
        let d = null_uav_desc(Some(5));
        assert_eq!(d.ViewDimension, D3D12_UAV_DIMENSION_TEXTURE2DARRAY);
        // SAFETY: the member the dimension names.
        assert_eq!(unsafe { d.Anonymous.Texture2DArray.ArraySize }, 1);
        let dimension = |d| null_uav_desc(d).ViewDimension;
        assert_eq!(dimension(Some(2)), D3D12_UAV_DIMENSION_TEXTURE1D);
        assert_eq!(dimension(Some(4)), D3D12_UAV_DIMENSION_TEXTURE2D);
        assert_eq!(dimension(None), D3D12_UAV_DIMENSION_TEXTURE2D);
        // Multisampled UAVs need a cap; they stay 2D.
        assert_eq!(dimension(Some(6)), D3D12_UAV_DIMENSION_TEXTURE2D);
    }

    /// What the texture code asks of the spans (levels on demand): where
    /// the next texture starts inside a span, the lowest level a view of a
    /// texture shows, and a texture's slots.
    #[test]
    fn spans_say_the_next_start_and_the_lowest_level_viewed() {
        let mut spans = Spans::default();
        // A 512x512 texture of 0x56000 bytes viewed from levels 3 and 1,
        // and the next one 0x6000 after it (run 188).
        spans.note(1, 0x1_0000, 0x1_0000 + 0x5_6000, true);
        spans.shows(1, 3, u64::MAX);
        spans.note(2, 0x1_0000, 0x1_0000 + 0x5_6000, true);
        spans.shows(2, 1, u64::MAX);
        spans.note(3, 0x1_6000, 0x1_6000 + 0x5_6000, true);
        assert_eq!(spans.next_start(0x1_0000, 0x1_0000 + 0x5_6000), Some(0x1_6000));
        assert_eq!(spans.next_start(0x1_6000, 0x1_6000 + 0x5_6000), None);
        assert_eq!(spans.first_viewed(0x1_0000), Some(1));
        assert_eq!(spans.first_viewed(0x1_6000), None);
        assert_eq!(spans.slots_at(0x1_0000), vec![1, 2]);
        // The view from level 1 goes: the texture is viewed from level 3.
        spans.forget(2);
        assert_eq!(spans.first_viewed(0x1_0000), Some(3));
    }

    /// Views of one placed texture are told from views of others by the
    /// address and the resource description, not by what they show.
    #[test]
    fn views_of_one_placed_texture_are_told_by_address_and_description() {
        let texture = [3, 0, 0, 0, 512, 0, 512, 0x8_0001, 98, 1, 0, 0x105, 0, 0];
        let view = |resource: [u32; 14], first_mip: u32, address: u32| {
            let mut desc = [0u32; 16];
            (desc[0], desc[1], desc[4], desc[5], desc[10], desc[11]) = (98, 4, first_mip, 8 - first_mip, address, 0xb);
            View::Placed(false, resource, desc)
        };
        let low = view(texture, 3, 0x1000_0000);
        // more mips of the same texture
        assert!(same_placed_texture(&low, &view(texture, 0, 0x1000_0000)));
        // another address, another description, a buffer, an unordered view
        assert!(!same_placed_texture(&low, &view(texture, 3, 0x2000_0000)));
        let mut wider = texture;
        wider[4] = 1024;
        assert!(!same_placed_texture(&low, &view(wider, 3, 0x1000_0000)));
        let mut buffer = texture;
        buffer[0] = 1;
        assert!(!same_placed_texture(&view(buffer, 3, 0x1000_0000), &view(buffer, 3, 0x1000_0000)));
        let View::Placed(_, resource, desc) = low.clone() else { unreachable!() };
        assert!(!same_placed_texture(&low, &View::Placed(true, resource, desc)));
        assert!(!same_placed_texture(&low, &View::Shader(0, None)));
    }

    #[test]
    fn ranges_that_touch_are_one() {
        let mut ranges = vec![(40, 50), (30, 40), (35, 40), (10, 20), (45, 60), (60, 61), (1, 1)];
        join(&mut ranges);
        assert_eq!(ranges, [(1, 1), (10, 20), (30, 61)]);
        join(&mut ranges);
        assert_eq!(ranges.len(), 3);
    }

    /// Typed buffer views of integer formats are marked in the table of
    /// strides; float, normalized, raw and structured ones are not.
    #[test]
    fn integer_typed_buffer_views_are_marked_in_the_table_of_strides() {
        use victory_shader::emit::{VIEW_INTEGER, VIEW_SIGNED};
        // Format, dimension (buffer), first element, count, stride, counter, flags.
        let uav = |format, stride, flags| View::Unordered(0, 0, Some([format, 1, 0, 0, 64, stride, 0, 0, flags, 0]));
        assert_eq!(view_kind(&uav(12, 0, 0)), VIEW_INTEGER, "R16G16B16A16_UINT");
        assert_eq!(view_kind(&uav(59, 0, 0)), VIEW_INTEGER | VIEW_SIGNED, "R16_SINT");
        assert_eq!(view_kind(&uav(10, 0, 0)), 0, "R16G16B16A16_FLOAT");
        assert_eq!(view_kind(&uav(58, 0, 0)), 0, "R16_SNORM");
        assert_eq!(view_kind(&uav(39, 0, 1)), 0, "raw");
        assert_eq!(view_kind(&uav(0, 16, 0)), 0, "structured");
        assert_eq!(view_stride(&uav(12, 0, 0)), Some(8));
    }

    /// What may stand for a texture that is not there yet: one of its kind in
    /// another place or size; another one only if asked; nothing a shader
    /// cannot read in its place.
    #[test]
    fn a_slot_shows_on_what_can_stand_for_its_new_texture() {
        let texture = [3, 0, 0, 0, 512, 0, 256, 0x8_0001, 98, 1, 0, 0x105, 0, 0];
        let view = |resource: [u32; 14], format: u32, dimension: u32, address: u32| {
            let mut desc = [0u32; 16];
            (desc[0], desc[1], desc[10], desc[11]) = (format, dimension, address, 0xb);
            View::Placed(false, resource, desc)
        };
        let old = view(texture, 98, 4, 0x1000_0000);
        let mut twice = texture;
        (twice[4], twice[6], twice[7]) = (1024, 512, 0x9_0001);
        let mut square = texture;
        square[6] = 512;
        let mut buffer = texture;
        buffer[0] = 1;
        assert_eq!(kin(&old, &view(texture, 98, 4, 0x1000_0000)), Kin::Same);
        assert_eq!(kin(&old, &view(texture, 98, 4, 0x2000_0000)), Kin::Moved);
        assert_eq!(kin(&old, &view(twice, 98, 4, 0x2000_0000)), Kin::Sized);
        assert_eq!(kin(&old, &view(square, 98, 4, 0x2000_0000)), Kin::Other);
        assert_eq!(kin(&old, &view(twice, 83, 4, 0x2000_0000)), Kin::Other);
        assert_eq!(kin(&old, &view(texture, 98, 9, 0x2000_0000)), Kin::None);
        assert_eq!(kin(&old, &view(buffer, 98, 1, 0x2000_0000)), Kin::None);
        for (kin, kept) in [(Kin::Same, [true; 3]), (Kin::Moved, [false, true, true]), (Kin::Sized, [false, true, true]), (Kin::Other, [false, false, true]), (Kin::None, [false; 3])] {
            assert_eq!([0, 1, 2].map(|keep| kin.kept(keep)), kept, "{kin:?}");
        }
    }

    /// A constant buffer view larger than the host takes is cut to what it
    /// takes: the device, which such a view removes, stays.
    #[test]
    fn an_oversized_constant_buffer_view_leaves_the_device_alive() {
        let Some(host) = host() else {
            return; // no host GPU
        };
        let Some(heap) = HostHeap::new(false, 4) else {
            return;
        };
        // SAFETY: a plain device query.
        let alive = || unsafe { host.device.GetDeviceRemovedReason() }.is_ok();
        // Made first: an allocation that fails on a removed device must not
        // end the test early.
        let (buffer, _) = host.upload_buffer(1 << 20).expect("an upload buffer");
        let memory = vec![0u8; 2 << 20];
        let at = (memory.as_ptr() as u64).next_multiple_of(64 << 10);
        for size in [969_472u32, 896_256] {
            assert!(make(&View::Constant(at, size), heap.cpu(0)).is_some());
            assert!(alive(), "a view of {size} bytes");
        }
        // SAFETY: a live upload buffer.
        heap.constant_at(1, &buffer, unsafe { buffer.GetGPUVirtualAddress() }, 969_472);
        assert!(alive(), "a view of the list's own memory");
        assert_eq!(constant_bytes(480), 512);
        assert_eq!(constant_bytes(64 << 10), 64 << 10);
        assert_eq!(constant_bytes(u32::MAX), 64 << 10);
    }

    /// A null 3D UAV made on the real device leaves it alive.
    #[test]
    fn null_3d_uav_is_accepted_by_the_device() {
        let Some(host) = host() else {
            return; // no host GPU
        };
        let Some(heap) = HostHeap::new(false, 4) else {
            return;
        };
        let view = View::Unordered(0, 0, Some([28, 8, 0, 0, 0, 0, 0, 0, 0, 0]));
        null_for(&view, heap.cpu(0));
        // SAFETY: a plain device query.
        assert!(unsafe { host.device.GetDeviceRemovedReason() }.is_ok());
    }

    /// Dynamic slots stay taken until given back, and runs do not wrap.
    #[test]
    fn a_structured_view_made_raw_passes_the_host_check() {
        // 100 elements of 20 bytes from element 8, in a copy that starts 32
        // bytes before the view's memory: bytes 192..2192.
        let (first, count) = raw_window(32, 8, 100, 20).unwrap();
        assert_eq!((first, count), (48, 500));
        assert!(buffer_view_ok(DXGI_FORMAT_R32_TYPELESS, first, count, 0, true, 4096));
        // the format a raw view must name; the structured one's is refused
        assert!(!buffer_view_ok(DXGI_FORMAT_UNKNOWN, first, count, 0, true, 4096));
        // past the buffer, not on 16 bytes, no elements
        assert!(!buffer_view_ok(DXGI_FORMAT_R32_TYPELESS, first, count, 0, true, 2000));
        assert!(raw_window(4, 0, 100, 20).is_none());
        assert!(!buffer_view_ok(DXGI_FORMAT_R32_TYPELESS, 0, 0, 0, true, 4096));
        // a structured view the host takes as it is
        assert!(buffer_view_ok(DXGI_FORMAT_UNKNOWN, 1, 10, 12, false, 4096));
    }

    /// The raw twin of a view shows the same bytes: typed and structured ones
    /// that begin on 16 bytes, whole dwords, none past the buffer.
    #[test]
    fn raw_twins_show_the_views_bytes() {
        let (u16s, u32s, none) = (DXGI_FORMAT(57), DXGI_FORMAT(42), DXGI_FORMAT_UNKNOWN);
        assert_eq!(twin_window(u32s, 4, 10, 0, false, 4096), Some((4, 10, 0)));
        assert_eq!(twin_window(u16s, 8, 7, 0, false, 4096), Some((4, 4, 0)));
        // the last dword would reach past the buffer
        assert_eq!(twin_window(u16s, 8, 7, 0, false, 30), Some((4, 3, 0)));
        assert_eq!(twin_window(none, 2, 3, 24, false, 4096), Some((12, 18, 0)));
        assert_eq!(twin_window(DXGI_FORMAT_R32_TYPELESS, 8, 5, 0, true, 4096), Some((8, 5, 0)));
        // where no raw view begins: from the 16 bytes below
        assert_eq!(twin_window(none, 1, 3, 24, false, 4096), Some((4, 20, 8)));
        assert_eq!(twin_window(u32s, 1, 10, 0, false, 4096), Some((0, 11, 4)));
        assert_eq!(twin_window(u32s, 1, 10, 0, false, 4), None);
    }

    /// What a slot is made as is made beside the heap and copied in whole: the
    /// slot's descriptor is the one the view has, and each thread makes its
    /// own.
    #[test]
    fn views_are_made_beside_the_heap_and_copied_in() {
        let Some(host) = host() else {
            return; // no host GPU here
        };
        let Some(heap) = HostHeap::new(false, 4) else {
            return;
        };
        let (Some(a), Some(b)) = (staged(false, 0), staged(false, 1)) else {
            return;
        };
        assert_ne!(a.ptr, b.ptr);
        assert_ne!(Some(a.ptr), std::thread::spawn(|| staged(false, 0).map(|h| h.ptr)).join().unwrap());
        let (buffer, _) = host.shared_buffer(1 << 16).unwrap();
        let index = heap.dynamic(1).unwrap();
        let bytes = |at: D3D12_CPU_DESCRIPTOR_HANDLE| {
            let mut bytes = [0u8; 32];
            crate::host::read_into(at.ptr as *const u8, &mut bytes).then_some(bytes)
        };
        heap.raw_at(index, &buffer, 64, 1024);
        let beside = raw_view_cached(host, &buffer, 64, 256, false)
            .or_else(|| staged(false, 0))
            .unwrap();
        let (slot, beside) = (bytes(heap.cpu(index)), bytes(beside));
        assert_eq!(slot, beside, "copied as it was made");
        heap.null_raw_at(index);
        assert_eq!(
            bytes(heap.cpu(index)),
            bytes(staged(false, 0).unwrap()),
            "null view copied from staged slot 0"
        );
        assert_ne!(bytes(heap.cpu(index)), slot, "another view since");
        // SAFETY: a plain query.
        assert!(unsafe { host.device.GetDeviceRemovedReason() }.is_ok());
    }

    /// A raw view moved on by some dwords says so in its descriptor, on a
    /// card whose descriptors are what we take them for; on another nothing
    /// is changed.
    #[test]
    fn a_raw_view_is_moved_only_where_its_descriptor_says_where_it_is() {
        let (Some(host), Some(at)) = (host(), staged(false, 1)) else {
            return; // no host GPU here
        };
        let (buffer, _) = host.shared_buffer(1 << 16).unwrap();
        let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_SRV {
                    FirstElement: 8,
                    NumElements: 100,
                    StructureByteStride: 0,
                    Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                },
            },
        };
        // SAFETY: this thread's slot, a live buffer.
        let start = unsafe {
            host.device.CreateShaderResourceView(&buffer, Some(&desc), at);
            buffer.GetGPUVirtualAddress() + 32
        };
        let words = || {
            let mut bytes = [0u8; 32];
            assert!(crate::host::read_into(at.ptr as *const u8, &mut bytes));
            bytes
        };
        let before = words();
        assert!(!move_raw(at, start + 16, 400, 8), "another address");
        assert!(!move_raw(at, start, 404, 8), "another size");
        assert!(!move_raw(at, start, 400, 400), "nothing left");
        assert_eq!(words(), before);
        if move_raw(at, start, 400, 8) {
            let moved = words();
            assert_eq!(moved[..8], (start + 8).to_le_bytes());
            assert_eq!(moved[8..12], 392u32.to_le_bytes());
            assert_eq!(moved[12..], before[12..]);
        } else {
            assert_eq!(words(), before);
        }
    }

    /// Views that begin where no host view can: raw ones off 16 bytes,
    /// structured ones off their elements (and off 16 bytes, where they are
    /// made raw), typed ones off theirs.
    #[test]
    fn views_off_their_elements_are_told() {
        // the colour table bakes' parameter block: raw, 8 bytes into its window
        assert!(off_elements(8, 0, true, 4));
        assert!(!off_elements(0, 0, true, 4));
        assert!(!off_elements(48, 0, true, 4));
        // 456-byte elements: at one of them, on 16 bytes, at neither
        assert!(!off_elements(456, 456, false, 0));
        assert!(!off_elements(32, 456, false, 0));
        assert!(off_elements(100, 456, false, 0));
        // A typed view of 12-byte elements on 16 bytes and not on an element.
        assert!(off_elements(23_702_896, 0, false, 12));
        assert!(!off_elements(48, 0, false, 12));
        assert!(!off_elements(12, 0, false, 4));
        assert!(off_elements(12, 0, false, 8));
    }

    /// Such a view is made on a copy of its own bytes, and that copy is the one
    /// brought up to date for it; another's is its buffer's.
    #[test]
    fn views_off_their_elements_get_a_copy_of_their_bytes() {
        let Some(host) = host() else {
            return; // no host GPU here
        };
        let memory = vec![0u64; 1 << 13];
        let start = (memory.as_ptr() as u64).next_multiple_of(4096);
        // SAFETY: a plain CPU-side heap of one view.
        let cpu: ID3D12DescriptorHeap = unsafe {
            host.device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 1,
                ..Default::default()
            })
        }
        .unwrap();
        // SAFETY: a live heap.
        let at = unsafe { cpu.GetCPUDescriptorHandleForHeapStart() };
        // Memory placed at `address`, seen as the title passes it: raw, 32
        // dwords, or four 456-byte elements.
        let view = |address: u64, raw: bool| {
            let resource: [u32; 14] = [1, 0, 0, 0, 4 * 456, 0, 1, 1 | 1 << 16, 0, 1, 0, 1, 0, 0];
            let mut desc = [0u32; 16];
            let words = if raw {
                [39, 1, 5768, 0, 0, 0, 32, 0, 1, 0]
            } else {
                [0, 1, 5768, 0, 0, 0, 4, 456, 0, 0]
            };
            desc[..10].copy_from_slice(&words);
            (desc[10], desc[11]) = (address as u32, (address >> 32) as u32);
            View::Placed(false, resource, desc)
        };
        let width = |v: &View| {
            let made = make(v, at).expect("a view").expect("a buffer");
            // SAFETY: a live buffer.
            unsafe { made.GetDesc() }.Width
        };
        for (off, raw, len) in [(8, true, 128u64), (8, false, 4 * 456)] {
            let v = view(start + off, raw);
            assert_eq!(width(&v), len.next_multiple_of(1 << 16));
            let (copy, address, bytes) = buffer_copy(&v).unwrap();
            assert_eq!((copy.span(), address, bytes), ((start + off, len), start + off, len));
        }
        for (off, raw) in [(16, true), (32, false)] {
            let v = view(start + off, raw);
            let (copy, ..) = buffer_copy(&v).unwrap();
            assert_ne!(copy.span().0, start + off, "its buffer's copy");
            // SAFETY: a live buffer.
            assert_eq!(width(&v), unsafe { copy.buffer.GetDesc() }.Width);
        }
    }

    /// The queue of textures picked by index serves the slots looked at
    /// before first, then the newest write and the oldest in turns; a
    /// slot whose memory is not there is looked at again after
    /// 1, 2, 4 frames up to the limit; and what the pass reports about a
    /// slot written again meanwhile is dropped.
    #[test]
    fn the_texture_queue_serves_the_newest_writes_first() {
        let mut q = TextureQueue::default();
        // Slots 10..18 written in frames 1..9, slot 5 last.
        for i in 0..8u32 {
            q.written(10 + i, u64::from(i) + 1, 0, false);
        }
        q.written(5, 9, 0, false);
        let order: Vec<u32> = q.due(9, 100).into_iter().map(|d| d.0).collect();
        // newest, oldest, newest, oldest, and so on
        assert_eq!(order, [5, 10, 17, 11, 16, 12, 15, 13, 14]);
        assert_eq!(q.due(9, 2).len(), 2);
        assert_eq!(q.census(9), [9, 9, 0, 0, 8]);
        // Slot 17's memory is not mapped: again next frame, then in 2, 4, 4.
        let write = |q: &TextureQueue, index: u32| q.due(u64::MAX, 100).iter().find(|d| d.0 == index).unwrap().1;
        let w17 = write(&q, 17);
        let mut frame = 9;
        for wait in [1, 2, 4, 4] {
            q.later(17, w17, frame, 4);
            assert!(!q.due(frame + wait - 1, 100).iter().any(|d| d.0 == 17));
            frame += wait;
            // Due again, and ahead of every slot never looked at.
            assert_eq!(q.due(frame, 100)[0].0, 17);
        }
        assert_eq!(q.census(9)[2], 1);
        q.done(17, w17);
        assert!(!q.due(u64::MAX, 100).iter().any(|d| d.0 == 17));
        // Uploaded with part of its memory there: kept, with what was there.
        let w16 = write(&q, 16);
        q.partly(16, w16, 12, 4096);
        assert_eq!(q.mapped(16), 4096);
        assert_eq!(q.due(12, 100)[0].0, 16);
        // The title writes slot 16 again while the pass works on it: what
        // the pass then says about the old write changes nothing.
        q.written(16, 13, 0, false);
        q.done(16, w16);
        q.later(16, w16, 13, 4);
        assert_eq!(q.mapped(16), 0);
        assert_eq!(q.due(13, 100)[0].0, 16);
        // A draw that makes the host slot (`seen`) keeps what the queue knows,
        let w15 = write(&q, 15);
        q.partly(15, w15, 20, 8192);
        q.written(15, 14, 0, true);
        assert_eq!(q.mapped(15), 8192);
        // and queues a slot the queue did not hold.
        q.written(99, 14, 0, true);
        assert!(q.due(14, 100).iter().any(|d| d.0 == 99));
        // A write due later (a table's slot) is not handed out before.
        q.written(98, 14, 16, false);
        assert!(!q.due(15, 100).iter().any(|d| d.0 == 98));
        assert!(q.due(16, 100).iter().any(|d| d.0 == 98));
    }

    #[test]
    fn a_descriptor_rewrite_clears_periodic_texture_rechecks() {
        let mut queue = TextureQueue::default();
        queue.written(1, 1, 1, false);
        let write = queue.due(1, 1)[0].1;
        let checked = TextureRecheck {
            address: 0x10000,
            bytes: 0x2000,
            fingerprint: 1,
            unchanged_looks: 4,
            uploaded: 1,
            changed_in_place: true,
        };
        queue.recheck(1, write, 401, checked);
        assert!(queue.due(400, 1).is_empty());
        assert_eq!(queue.due(401, 1), [(1, write)]);
        assert_eq!(queue.checked(1, write), Some(checked));

        queue.written(1, 402, 402, false);
        let new_write = queue.due(402, 1)[0].1;
        queue.recheck(1, write, 801, checked);
        assert_eq!(queue.due(402, 1), [(1, new_write)]);
        assert_eq!(queue.checked(1, new_write), None);
    }

    /// Slots held back for lack of room on the card are not handed out
    /// until their frame, keep their place, are not counted as waiting
    /// for their memory, and all come back at once when the card has room;
    /// a slot written again meanwhile is the title's new write.
    #[test]
    fn slots_held_for_lack_of_room_come_back_when_there_is_room() {
        let mut q = TextureQueue::default();
        for i in 0..4u32 {
            q.written(20 + i, 1, 0, false);
        }
        let due = q.due(1, 100);
        assert_eq!(due.len(), 4);
        // The card is full: slots 20 and 21 are held back until frame 101.
        for &(index, write) in due.iter().filter(|d| d.0 < 22) {
            q.hold(index, write, 101);
        }
        let now: Vec<u32> = q.due(2, 100).into_iter().map(|d| d.0).collect();
        assert!(!now.contains(&20) && !now.contains(&21));
        assert!(now.contains(&22) && now.contains(&23));
        assert_eq!(q.census(2)[2], 0, "held slots do not wait for their memory");
        // Due again at their frame, in the order they had.
        assert_eq!(q.due(101, 100), due);
        // Slot 21 is written again while held: due as written.
        q.written(21, 3, 0, false);
        assert!(q.due(3, 100).iter().any(|d| d.0 == 21));
        // Room again at frame 5: slot 20 is due at once, and only it was
        // still held as it was.
        assert_eq!(q.room(5), 1);
        assert!(q.due(5, 100).iter().any(|d| d.0 == 20));
        assert_eq!(q.room(6), 0);
    }

    #[test]
    fn room_only_wakes_textures_still_waiting_for_card_space() {
        let mut q = TextureQueue::default();
        for slot in 1..=3 {
            q.written(slot, 0, 0, false);
        }
        let due = q.due(0, 3);
        for &(slot, write) in &due {
            q.hold(slot, write, 4);
        }
        assert!(q.due(3, 3).is_empty());
        assert_eq!(q.due(4, 3), due);
        for (slot, write) in due {
            match slot {
                1 => q.recheck(slot, write, 10, TextureRecheck { address: 16, bytes: 8, fingerprint: 1, unchanged_looks: 0, uploaded: 4, changed_in_place: false }),
                2 => q.partly(slot, write, 8, 4),
                _ => q.hold(slot, write, 12),
            }
        }
        // One is still waiting for space. The other two now have uploads
        // of their own to check at the frames set by the pass.
        assert_eq!(q.room(5), 1);
        let slots = |frame| q.due(frame, 3).into_iter().map(|(slot, _)| slot).collect::<Vec<_>>();
        assert_eq!(slots(5), [3]);
        assert_eq!(slots(8), [2, 3]);
        assert_eq!(slots(10), [2, 1, 3]);
    }

    /// Textures of which only the smallest levels are held, packed into
    /// one another's address range (the three of run 188: 0x2c000 bytes
    /// each at full size, their starts 0x2000 and 0x4000 apart): writing
    /// any of them, in any order and again, leaves the others.
    #[test]
    fn packed_neighbours_stay() {
        let mut spans = Spans::default();
        assert_eq!(spans.rule, Rule::Start);
        let at = 0xb_86bf_8000u64;
        let (a, b, c) = (at, at + 0x2000, at + 0x6000);
        assert!(spans.note(105_998, a, a + 0x2c000, true).is_empty());
        assert!(spans.note(106_004, b, b + 0x2c000, true).is_empty());
        assert!(spans.note(108_521, c, c + 0x2c000, true).is_empty());
        // The first written again (as a title does when levels arrive),
        // from another slot too: its span reaches over the other two.
        assert!(spans.note(7, a, a + 0x2c000, true).is_empty());
        assert!(spans.note(106_004, b, b + 0x2c000, true).is_empty());
        let mut all = spans.slots_in(0, u64::MAX);
        all.sort_unstable();
        assert_eq!(all, [7, 105_998, 106_004, 108_521]);
        // A draw makes a slot of the second texture: it is one of them.
        assert!(spans.note(9, b, b + 0x2c000, false).is_empty());
        assert_eq!(spans.by_slot.get(&9), Some(&b));
    }

    /// A texture written where another starts replaces it: at the same
    /// address with another length, or inside the block of its smallest
    /// levels. The packed neighbours of the one replaced stay.
    #[test]
    fn a_texture_written_at_the_start_of_another_replaces_it() {
        let mut spans = Spans::default();
        let at = 0x7_0000_0000u64;
        assert!(spans.note(1, at, at + 0x2c000, true).is_empty());
        assert!(spans.note(2, at + 0x2000, at + 0x2e000, true).is_empty());
        // Another length from the same start: slot 1 is stale, slot 2 not.
        assert_eq!(spans.note(3, at, at + 0xb000, true), [1]);
        // A start inside the first 4 KiB of slot 3's texture: stale too.
        assert_eq!(spans.note(4, at + 0x800, at + 0x1800, true), [3]);
        // And the other way: a texture that starts just before one.
        assert_eq!(spans.note(5, at + 0x1800, at + 0x4800, true), [2]);
        let mut left = spans.slots_in(0, u64::MAX);
        left.sort_unstable();
        assert_eq!(left, [4, 5]);
        // Exactly 4 KiB apart: both there.
        assert!(spans.note(6, at + 0x2800, at + 0x3800, true).is_empty());
        // A draw's view that clashes is left out, and nothing is stale.
        assert!(spans.note(8, at + 0x900, at + 0x2900, false).is_empty());
        assert_eq!(spans.by_slot.get(&8), None);
        assert_eq!(spans.by_slot.len(), 3);
    }

    /// A slot written with another texture leaves its old span; the same
    /// view written again changes nothing.
    #[test]
    fn a_slot_rewritten_moves_to_its_new_span() {
        let mut spans = Spans::default();
        assert!(spans.note(1, 0x10000, 0x3c000, true).is_empty());
        assert!(spans.note(2, 0x12000, 0x3e000, true).is_empty());
        assert!(spans.note(1, 0x10000, 0x3c000, true).is_empty());
        assert_eq!(spans.slots_in(0x10000, 0x10001), [1]);
        // Slot 1 now views a texture far away.
        assert!(spans.note(1, 0x90000, 0x91000, true).is_empty());
        assert_eq!(spans.slots_in(0x10000, 0x10001), [] as [u32; 0]);
        assert_eq!(spans.slots_in(0x12000, 0x12001), [2]);
        assert_eq!(spans.slots_in(0x90000, 0x90001), [1]);
        spans.forget(1);
        spans.forget(2);
        assert!(spans.by_start.is_empty() && spans.by_slot.is_empty());
    }

    /// Memory the runtime maps, unmaps or writes names the textures that
    /// are there: among packed neighbours the one whose held levels the
    /// range lies in (it ends where the next one starts), and the ones
    /// that start inside the range.
    #[test]
    fn memory_changed_under_packed_neighbours_names_the_ones_there() {
        let mut spans = Spans::default();
        let at = 0x7_0000_0000u64;
        assert!(spans.note(1, at, at + 0x2c000, true).is_empty());
        assert!(spans.note(2, at + 0x2000, at + 0x2e000, true).is_empty());
        assert!(spans.note(3, at + 0x6000, at + 0x32000, true).is_empty());
        // Inside the first one's held levels.
        assert_eq!(spans.slots_in(at + 0x1000, at + 0x2000), [1]);
        // Inside the second's: not the first, which ends where it starts.
        assert_eq!(spans.slots_in(at + 0x3000, at + 0x4000), [2]);
        // Past the last start: the last one.
        assert_eq!(spans.slots_in(at + 0x20000, at + 0x21000), [3]);
        // A range over all of them.
        assert_eq!(spans.slots_in(at, at + 0x8000), [1, 2, 3]);
        // Past the end of all: none.
        assert_eq!(spans.slots_in(at + 0x32000, at + 0x33000), [] as [u32; 0]);
    }

    /// A write names the textures that hold its bytes: the one that
    /// starts where the write starts, not the neighbour before it, whose
    /// held levels end there.
    #[test]
    fn a_write_at_the_start_of_a_packed_texture_names_it_alone() {
        let mut spans = Spans::default();
        let at = 0x7_0000_0000u64;
        assert!(spans.note(1, at, at + 0x2c000, true).is_empty());
        assert!(spans.note(2, at + 0x2000, at + 0x2e000, true).is_empty());
        assert!(spans.note(3, at + 0x6000, at + 0x32000, true).is_empty());
        // A request that fills the second texture's held levels.
        assert_eq!(spans.slots_in(at + 0x2000, at + 0x6000), [1, 2]);
        assert_eq!(spans.slots_holding(at + 0x2000, at + 0x6000), [2]);
        // From inside the first one's held levels on: both.
        assert_eq!(spans.slots_holding(at + 0x1000, at + 0x3000), [1, 2]);
        // A whole 64 KiB page: every texture that starts in it.
        assert_eq!(spans.slots_holding(at, at + 0x10000), [1, 2, 3]);
        // Past the last start, the last one; past all, or no bytes, none.
        assert_eq!(spans.slots_holding(at + 0x20000, at + 0x21000), [3]);
        assert_eq!(spans.slots_holding(at + 0x32000, at + 0x33000), [] as [u32; 0]);
        assert_eq!(spans.slots_holding(at + 0x2000, at + 0x2000), [] as [u32; 0]);
    }

    /// A write behind the guards' back under a placed texture: a slot
    /// waiting for its first upload is left alone, one uploaded before is
    /// counted, and made due two frames on when that is asked for. (The
    /// ranges are handed over here, not through the list all heaps share.)
    #[test]
    fn a_page_write_makes_an_uploaded_texture_slot_due_when_asked() {
        let Some(heap) = HostHeap::new(false, 8) else {
            return; // no host GPU
        };
        let slots = |at: u64| -> Vec<u32> { heap.texture_slots_due(at, 8).0.into_iter().map(|d| d.0).collect() };
        // 64x64 BC7, one mip, at an address no test and no title uses.
        let at = 0x7fed_0000_0000u64;
        let mut desc = [0u32; 16];
        (desc[10], desc[11]) = (at as u32, (at >> 32) as u32);
        let view = View::Placed(false, [3, 0, 0, 0, 64, 0, 64, 0x1_0001, 98, 1, 0, 0x105, 0, 0], desc);
        assert!(heap.note_buffer(1, Some(&view), false).is_empty());
        let written = [(at, at + 0x1000)];
        // Waiting for its first upload: held, not uploaded, nothing done.
        assert_eq!(heap.slots_written_under(&written, 50, true), [1, 0, 0]);
        let (queued, write) = heap.texture_slots_due(u64::MAX, 8).0[0];
        assert_eq!(queued, 1);
        heap.texture_slot_done(1, write, None);
        assert_eq!(slots(u64::MAX), []);
        // Uploaded and out of the queue. Memory elsewhere: nothing.
        assert_eq!(heap.slots_written_under(&[(at + 0x10_0000, at + 0x10_1000)], 60, true), [0, 0, 0]);
        // Under it, counted only: it stays out of the queue.
        assert_eq!(heap.slots_written_under(&written, 60, false), [1, 1, 0]);
        assert_eq!(slots(u64::MAX), []);
        // Under it, asked for: due two frames on, not before.
        assert_eq!(heap.slots_written_under(&written, 60, true), [1, 1, 1]);
        assert_eq!(slots(61), []);
        assert_eq!(slots(62), [1]);
    }

    /// `VICTORY_STALE_TEXTURES=0`: nothing is ever stale, and a view that
    /// overlaps others is left out of the spans, as before.
    #[test]
    fn never_stale_leaves_overlapping_views_out() {
        let mut spans = Spans { rule: Rule::Never, ..Default::default() };
        assert!(spans.note(1, 0x1000, 0x3000, true).is_empty());
        assert!(spans.note(2, 0x2000, 0x4000, true).is_empty());
        assert!(spans.note(3, 0x1000, 0x2000, true).is_empty());
        assert_eq!(spans.slots_in(0, u64::MAX), [1]);
    }

    /// The rule until run 188 (`VICTORY_STALE_TEXTURES=overlap`): a view
    /// written over memory that older views describe otherwise makes
    /// those stale; views of the same span are one texture's.
    #[test]
    fn a_newer_view_of_other_memory_makes_the_older_stale() {
        let mut spans = Spans { rule: Rule::Overlap, ..Default::default() };
        // Three textures side by side, the first in two slots.
        assert!(spans.note(1, 0x1000, 0x3000, true).is_empty());
        assert!(spans.note(2, 0x1000, 0x3000, true).is_empty());
        assert!(spans.note(3, 0x3000, 0x4000, true).is_empty());
        assert!(spans.note(4, 0x8000, 0x9000, true).is_empty());
        // The same slot written with the same span again: nothing changes.
        assert!(spans.note(2, 0x1000, 0x3000, true).is_empty());
        assert_eq!(spans.slots_in(0x2000, 0x3800), [1, 2, 3]);
        assert_eq!(spans.slots_in(0x4000, 0x8000), [] as [u32; 0]);
        // A draw makes a slot whose view overlaps them: left out, nothing stale.
        assert!(spans.note(9, 0x2000, 0x3800, false).is_empty());
        assert_eq!(spans.slots_in(0x2000, 0x3800), [1, 2, 3]);
        // The title writes a texture over the end of the first and all of
        // the second: their three slots are stale.
        let mut stale = spans.note(5, 0x2000, 0x4000, true);
        stale.sort_unstable();
        assert_eq!(stale, [1, 2, 3]);
        assert_eq!(spans.slots_in(0, u64::MAX), [5, 4]);
        // Another start in the same memory: stale in turn. Another length
        // from the same start too.
        assert_eq!(spans.note(6, 0x2800, 0x3000, true), [5]);
        assert_eq!(spans.note(7, 0x2800, 0x2c00, true), [6]);
        // A slot that moves to another texture leaves its span behind.
        assert!(spans.note(7, 0x8000, 0x9000, true).is_empty());
        assert_eq!(spans.slots_in(0x2800, 0x2c00), [] as [u32; 0]);
        assert_eq!(spans.slots_in(0x8000, 0x8001), [4, 7]);
        spans.forget(4);
        spans.forget(7);
        assert!(spans.by_start.is_empty() && spans.by_slot.is_empty());
    }

    /// Memory the runtime maps under a slot's texture makes the slot due
    /// again from the next frame; a stale slot leaves the queue.
    #[test]
    fn remapped_memory_makes_its_texture_slots_due() {
        let Some(heap) = HostHeap::new(false, 8) else {
            return; // no host GPU
        };
        let slots = |at: u64| -> Vec<u32> { heap.texture_slots_due(at, 8).0.into_iter().map(|d| d.0).collect() };
        // 64x64 BC7, one mip, at an address no test and no title uses.
        let at = 0x7fee_0000_0000u64;
        let view = |address: u64, width: u32| {
            let mut desc = [0u32; 16];
            (desc[10], desc[11]) = (address as u32, (address >> 32) as u32);
            View::Placed(false, [3, 0, 0, 0, width, 0, 64, 0x1_0001, 98, 1, 0, 0x105, 0, 0], desc)
        };
        let len = crate::resource::placed_bytes(&[3, 0, 0, 0, 64, 0, 64, 0x1_0001, 98, 1, 0, 0x105, 0, 0]).unwrap();
        assert!(heap.note_buffer(1, Some(&view(at, 64)), false).is_empty());
        let (queued, write) = heap.texture_slots_due(u64::MAX, 8).0[0];
        assert_eq!(queued, 1);
        heap.texture_slot_done(1, write, None);
        assert_eq!(slots(u64::MAX), []);
        // Memory elsewhere: nothing. Under the texture: due from the next frame.
        remapped((at + 2 * len) as usize, 0x1000);
        remapped(at as usize, 0x1000);
        assert_eq!(heap.texture_slots_remapped(50), 1);
        assert_eq!(slots(50), []);
        assert_eq!(slots(51), [1]);
        // A wider texture written at the same address: slot 1 is stale.
        assert_eq!(heap.note_buffer(2, Some(&view(at, 128)), false), [(1, 0)]);
        assert_eq!(slots(u64::MAX), [2]);
    }

    #[test]
    fn a_set_of_slots_holds_what_was_put_in() {
        let set = Slots::new(200);
        for slot in [199, 0, 64, 63, 130, 64] {
            set.put(slot);
        }
        assert_eq!(set.all(|_| true), [0, 63, 64, 130, 199]);
        assert_eq!(set.all(|slot| slot % 2 == 0), [0, 64, 130]);
        assert!(set.remove(64) && !set.remove(64) && !set.remove(5));
        assert_eq!(set.take(), [0, 63, 130, 199]);
        assert!(set.take().is_empty());
    }

    /// A slot a draw read through a table leaves the queue; the title's
    /// next write of it waits for its draw, and is due after the grace
    /// frames if none reads it.
    #[test]
    fn slots_read_through_tables_leave_the_texture_queue() {
        let Some(heap) = HostHeap::new(false, 8) else {
            return; // no host GPU
        };
        let frame = 100;
        let slots = |at: u64| -> Vec<u32> { heap.texture_slots_due(at, 8).0.into_iter().map(|d| d.0).collect() };
        let texture = View::Placed(false, [3, 0, 0, 0, 4, 0, 4, 0x1_0001, 28, 1, 0, 0x105, 0, 0], [0; 16]);
        assert!(is_texture_view(&texture));
        heap.queue_texture(2, true, false, frame);
        heap.queue_texture(3, true, false, frame);
        assert_eq!(slots(frame), [3, 2]);
        heap.tabled_in(3, true, frame);
        assert_eq!(slots(frame), [2]);
        // Made in place by the draw that read it: still out.
        heap.queue_texture(3, true, true, frame);
        assert_eq!(slots(frame), [2]);
        // Written again in the next frame: due once the grace frames have
        // passed without a draw that reads it.
        heap.queue_texture(3, true, false, frame + 1);
        assert_eq!(slots(frame + TABLED_GRACE), [2]);
        assert_eq!(slots(frame + 1 + TABLED_GRACE), [3, 2]);
        // The draw comes after all: out again.
        heap.tabled_in(3, true, frame + 1);
        assert_eq!(slots(u64::MAX), [2]);
        // A slot of a table no draw read stays queued; its next write waits.
        heap.tabled_in(2, false, frame + 1);
        assert_eq!(slots(frame + 1), [2]);
        heap.queue_texture(2, true, false, frame + 2);
        assert_eq!(slots(frame + 2), []);
        // Long after the last table, a write is due at once.
        heap.queue_texture(2, true, false, frame + 3 + TABLED_FRAMES);
        assert_eq!(slots(frame + 3 + TABLED_FRAMES), [2]);
    }

    #[test]
    fn dynamic_slots_are_held_until_released() {
        let Some(heap) = HostHeap::new(false, 4) else {
            return; // no host GPU
        };
        let a = heap.dynamic(heap.dynamic - 100).unwrap();
        let b = heap.dynamic(60).unwrap();
        assert_eq!((a, b), (4, 4 + heap.dynamic - 100));
        // 40 left at the end: 50 do not fit until something is given back.
        assert_eq!(heap.dynamic(50), None);
        heap.release(a, 50);
        assert_eq!(heap.dynamic(50), Some(4));
        assert_eq!(heap.dynamic(40), Some(4 + heap.dynamic - 40));
    }

    #[test]
    fn dynamic_search_can_find_a_run_across_the_cursor() {
        let Some(heap) = HostHeap::new(false, 4) else {
            eprintln!("no host descriptor heap; skipped");
            return;
        };
        let first = heap.dynamic(1).unwrap();
        let left = heap.dynamic(2).unwrap();
        let right = heap.dynamic(2).unwrap();
        let rest = heap.dynamic(heap.dynamic - 5).unwrap();
        assert_eq!((first, left, right, rest), (4, 5, 7, 9));

        // Reallocating the left half puts the cursor back in the middle.
        heap.release(left, 2);
        assert_eq!(heap.dynamic(2), Some(left));
        heap.release(left, 2);
        heap.release(right, 2);
        assert_eq!(heap.dynamic(4), Some(left));
        assert_eq!(heap.dynamic(1), None);

        // A free slot at each physical end does not form a two-slot range.
        heap.release(first, 1);
        let last = first + heap.dynamic - 1;
        heap.release(last, 1);
        assert_eq!(heap.dynamic(2), None);
    }

    #[test]
    fn bitmap_allocator_handles_word_boundaries_and_batch_release() {
        let mut bits = vec![0u64; 3]; // 192 slots
        assert_eq!(bitmap_find_run(&bits, 0, 192, 1), Some(0));
        bitmap_set(&mut bits, 0, 64);
        assert_eq!(bitmap_find_run(&bits, 0, 192, 1), Some(64));
        // Occupy bit 130 so a run of 70 across word boundary 64..134 does not fit,
        // while 66 (64..130) does fit.
        bitmap_set(&mut bits, 130, 1);
        assert_eq!(bitmap_find_run(&bits, 0, 192, 70), None);
        assert_eq!(bitmap_find_run(&bits, 0, 192, 66), Some(64));
        bitmap_set(&mut bits, 60, 10); // straddles word 0 and word 1
        assert_eq!(bitmap_find_run(&bits, 60, 130, 60), Some(70));
        assert_eq!(bitmap_clear(&mut bits, 60, 10), 10);
        assert_eq!(bitmap_clear(&mut bits, 60, 10), 0); // already cleared
        assert_eq!(bitmap_find_run(&bits, 60, 192, 70), Some(60));
        assert_eq!(bitmap_largest_free(&bits, 192), 70);
    }

    #[test]
    fn dynamic_slots_populate_and_clear_stride_table() {
        use victory_shader::emit::{VIEW_INTEGER, VIEW_SIGNED};
        let Some(heap) = HostHeap::new(false, 4) else {
            return; // no host GPU
        };
        let Some(strides) = &heap.strides else {
            panic!("view heap should allocate strides table");
        };
        let data = strides.data;
        let read_stride = |slot: u32| -> u32 {
            // SAFETY: inside `SLOT_STRIDES_COUNT` mapping of `heap.strides`.
            unsafe { *(data as *const u32).add(slot as usize) }
        };
        let Some(addresses) = &heap.addresses else {
            panic!("view heap should allocate addresses table");
        };
        let addr_data = addresses.data;
        let read_entry = |entry: usize| -> u64 {
            // SAFETY: inside `(SLOT_STRIDES_COUNT + 2)` mapping of `heap.addresses`.
            unsafe {
                let words = addr_data as *const u32;
                u64::from(*words.add(entry * 2))
                    | u64::from(*words.add(entry * 2 + 1)) << 32
            }
        };
        assert_eq!(
            read_entry(0),
            u64::from(heap.count.saturating_add(heap.dynamic).min(victory_shader::emit::SLOT_STRIDES_COUNT))
        );
        let read_address = |slot: u32| -> u64 { read_entry(slot as usize + 1) };
        let memory = vec![0u64; 1 << 11];
        let addr = (memory.as_ptr() as u64).next_multiple_of(4096);
        let placed_typed = |uav: bool, dxgi_fmt: u32, elems: u32| {
            let resource: [u32; 14] = [1, 0, 0, 0, 4096, 0, 1, 1 | 1 << 16, 0, 1, 0, 1, 0, 0];
            let mut desc = [0u32; 16];
            // [format, dim=1 (buffer), mapping/pad, ..., num_elements @6, stride @7, flags @8]
            let words = if uav {
                [dxgi_fmt, 1, 0, 0, elems, 0, 0, 0, 0, 0]
            } else {
                [dxgi_fmt, 1, 5768, 0, 0, 0, elems, 0, 0, 0]
            };
            desc[..10].copy_from_slice(&words);
            (desc[10], desc[11]) = (addr as u32, (addr >> 32) as u32);
            View::Placed(uav, resource, desc)
        };

        let s0 = heap.dynamic(4).unwrap();
        // R16G16B16A16_UINT (12): 8 bytes + VIEW_INTEGER
        let u16x4 = placed_typed(true, 12, 64);
        let u16x4_address = view_address(&u16x4).unwrap();
        heap.make_at(s0, &u16x4);
        assert_eq!(read_stride(s0), 8 | VIEW_INTEGER);
        assert_eq!(read_address(s0), u16x4_address);

        // R16_SINT (59): 2 bytes + VIEW_INTEGER | VIEW_SIGNED
        let s16 = placed_typed(false, 59, 64);
        heap.make_at(s0 + 1, &s16);
        assert_eq!(read_stride(s0 + 1), 2 | VIEW_INTEGER | VIEW_SIGNED);

        // R16G16B16A16_FLOAT (10): 8 bytes, no integer bits
        let f16x4 = placed_typed(true, 10, 64);
        heap.make_at(s0 + 2, &f16x4);
        assert_eq!(read_stride(s0 + 2), 8);

        // Clearing / nulling / raw views overwrite stale bits cleanly.
        heap.make_null(s0);
        assert_eq!(read_stride(s0), 0);
        assert_eq!(read_address(s0), 0);
        heap.null_raw_at(s0 + 1);
        assert_eq!(read_stride(s0 + 1), 0);
        assert_eq!(read_address(s0 + 1), 0);
        heap.null_raw_uav_at(s0 + 2);
        assert_eq!(read_stride(s0 + 2), 0);
        assert_eq!(read_address(s0 + 2), 0);

        // `make_listed` (both cold creation and cached copy hit) must populate strides.
        let mut slot_mem = [0u32; 8];
        crate::descriptor::record(slot_mem.as_mut_ptr() as u64, u16x4);
        let rec = [slot_mem[0], slot_mem[1], slot_mem[2]];
        assert!(heap.make_listed(0x1234, rec, s0).is_some());
        assert_eq!(read_stride(s0), 8 | VIEW_INTEGER);
        assert_eq!(read_address(s0), u16x4_address);
        heap.make_null(s0 + 3);
        assert_eq!(read_stride(s0 + 3), 0);
        assert_eq!(read_address(s0 + 3), 0);
        assert!(heap.make_listed(0x1234, rec, s0 + 3).is_some());
        assert_eq!(read_stride(s0 + 3), 8 | VIEW_INTEGER);
        assert_eq!(read_address(s0 + 3), u16x4_address);
    }
}

/// Returns the host device and whether constant slots retain their backing buffer.
fn constant_host_and_holds() -> Option<(&'static crate::host::Host, bool)> {
    static HOLDS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let holds = *HOLDS.get_or_init(|| std::env::var_os("VICTORY_SLOT_HOLDS").is_none_or(|v| v != "0"));
    Some((host()?, holds))
}

/// Buffers queued [`ListViews`] descriptor copies and deferred COM resource
/// retirements across a fresh descriptor table's slots ([`HostHeap::flush_table_batch`]).
#[derive(Default)]
pub(crate) struct TableBatch {
    dsts: Vec<D3D12_CPU_DESCRIPTOR_HANDLE>,
    srcs: Vec<D3D12_CPU_DESCRIPTOR_HANDLE>,
    dst_starts: Vec<D3D12_CPU_DESCRIPTOR_HANDLE>,
    dst_sizes: Vec<u32>,
    src_starts: Vec<D3D12_CPU_DESCRIPTOR_HANDLE>,
    src_sizes: Vec<u32>,
    retired: Vec<ID3D12Resource>,
    cbv_used: u32,
}

impl TableBatch {
    /// Clears all buffered handles and retired resources while keeping capacity.
    pub(crate) fn clear(&mut self) {
        self.dsts.clear();
        self.srcs.clear();
        self.dst_starts.clear();
        self.dst_sizes.clear();
        self.src_starts.clear();
        self.src_sizes.clear();
        self.retired.clear();
        self.cbv_used = 0;
    }
}

/// What is known of a record a list's tables hold, in that recording of the
/// list ([`HostHeap::make_listed`]).
#[derive(Clone, Copy)]
pub(crate) struct Listed {
    pub(crate) kind: Option<victory_shader::native::ResourceType>,
    pub(crate) texture: bool,
    /// Read at this epoch of the list ([`crate::host::HostList::epoch`]) with
    /// this depth target tested: up to date; and whether it is that target's.
    pub(crate) ready: (u64, usize, bool),
    /// The title's slot last noted for it, and whether the draw read it.
    pub(crate) tabled: Option<(u32, bool)>,
}

struct ListView {
    view: View,
    /// Its descriptor's slot in [`ListViews`]; its raw twin's is the next
    /// unless `twin_same` is true (identical to `at`).
    at: u32,
    twin: bool,
    /// Whether raw-twin creation was requested when this entry was built.
    twin_built: bool,
    twin_same: bool,
    /// Whether this entry is a buffer view (never a texture/aliased/tested-depth view).
    is_buf: bool,
    stride_word: u32,
    address: u64,
    /// Cached `buffer_copy(&view)` for buffer views (invalidated whenever
    /// [`BUFFER_VIEW_EPOCH`] bumps), skipping per-recording `shadow::find` +
    /// `view_home` + `View::clone` on SRV hits.
    buf_copy: Option<(std::sync::Arc<crate::shadow::Shadow>, u64, u64)>,
    kept: Kept,
    /// Texture backing and `HostTexture::view_gen` snapshot when this entry was
    /// built, allowing per-texture invalidation without wiping all workers'
    /// `ListViews::made` on every mip growth (`want_level`).
    kept_tex: Option<(std::sync::Arc<crate::resource::HostTexture>, u32)>,
    listed: Listed,
    /// Recording in which `listed.ready` and `listed.tabled` were last noted.
    listed_recording: u64,
}

/// Bumped whenever buffer shadows or descriptor table entries may be created,
/// replaced, or freed, invalidating cross-recording cached buffer descriptors
/// in [`ListViews::buf_made`].
static BUFFER_VIEW_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub(crate) fn bump_buffer_view_epoch() {
    BUFFER_VIEW_EPOCH.fetch_add(1, std::sync::atomic::Ordering::Release);
}

/// Bumped on bulk texture invalidations (VRAM eviction/unpinning in
/// `let_go_idle`, `TARGETS_AT` address replacement, or periodic amortized
/// `forget_resource` sweeps); per-texture mip replacements (`want_level`),
/// tiled `first_shown` updates, and individual `Resource::drop` invalidate
/// only the affected entry via `HostTexture::view_gen`.
static TEXTURE_VIEW_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub(crate) fn bump_texture_view_epoch() {
    TEXTURE_VIEW_EPOCH.fetch_add(1, std::sync::atomic::Ordering::Release);
}

fn is_buffer_view(view: &View) -> bool {
    match view {
        View::Placed(_, resource, _) => resource[0] == 1,
        View::Shader(r, _) | View::Unordered(r, _, _) => {
            crate::resource::buffer_bytes(*r as crate::object::This).is_some()
        }
        _ => false,
    }
}

/// Whether compiled CPU buffer and texture descriptors in [`ListViews`] persist
/// across recordings on the same worker thread until their respective view epoch
/// advances (`VICTORY_LIST_VIEWS_KEEP=0` clears on every recording, as before).
fn list_views_keep() -> bool {
    crate::toggled!("VICTORY_LIST_VIEWS_KEEP")
}

/// The descriptors a thread made for recording lists, by the record
/// they were made from, in a CPU-only heap the card does not see.
///
/// Slots `[0..BUFFER_SLOTS)` hold persistent buffer-view + raw-twin pairs kept
/// across recordings until [`BUFFER_VIEW_EPOCH`] bumps. Slots
/// `[BUFFER_SLOTS..SLOTS)` hold persistent texture views kept across recordings
/// until [`TEXTURE_VIEW_EPOCH`] bumps, 120 frames elapse, or 75% occupancy is
/// reached so worker COM references never pin evicted VRAM.
struct ListViews {
    recording: u64,
    buf_epoch: u64,
    tex_epoch: u64,
    tex_frame: u64,
    buf_next: u32,
    made_next: u32,
    heap: ID3D12DescriptorHeap,
    step: usize,
    start: usize,
    buf_made: std::collections::HashMap<[u32; 3], ListView, std::hash::BuildHasherDefault<crate::host::AddressHash>>,
    made: std::collections::HashMap<[u32; 3], ListView, std::hash::BuildHasherDefault<crate::host::AddressHash>>,
}

impl ListViews {
    const BUFFER_SLOTS: u32 = 32768;
    const SLOTS: u32 = 65536;

    fn new() -> Option<ListViews> {
        let host = host()?;
        // SAFETY: plain object creation.
        unsafe {
            let heap: ID3D12DescriptorHeap = host
                .device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: Self::SLOTS,
                    ..Default::default()
                })
                .ok()?;
            let step = host.device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
            let start = heap.GetCPUDescriptorHandleForHeapStart().ptr;
            LIST_VIEW_SLOTS.with(|range| range.set((start, start + Self::SLOTS as usize * step)));
            Some(ListViews {
                recording: 0,
                buf_epoch: BUFFER_VIEW_EPOCH.load(std::sync::atomic::Ordering::Acquire),
                tex_epoch: TEXTURE_VIEW_EPOCH.load(std::sync::atomic::Ordering::Acquire),
                tex_frame: crate::frame::current(),
                buf_next: 0,
                made_next: Self::BUFFER_SLOTS,
                heap,
                step,
                start,
                buf_made: Default::default(),
                made: Default::default(),
            })
        }
    }

    fn slot(&self, i: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        debug_assert!(i < Self::SLOTS && !windows::core::Interface::as_raw(&self.heap).is_null());
        D3D12_CPU_DESCRIPTOR_HANDLE { ptr: self.start + i as usize * self.step }
    }
}

thread_local! {
    static LIST_VIEWS: std::cell::RefCell<Option<ListViews>> = const { std::cell::RefCell::new(None) };
    /// The CPU addresses of this thread's [`ListViews`] slots ([`beside`]),
    /// kept apart so they can be asked while `LIST_VIEWS` is borrowed.
    static LIST_VIEW_SLOTS: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

/// The view the record `words` names, as this thread made it for `recording`.
#[allow(dead_code)]
pub(crate) fn listed_view(recording: u64, words: [u32; 3]) -> Option<View> {
    LIST_VIEWS.with(|views| {
        let views = views.borrow();
        let views = views.as_ref().filter(|v| v.recording == recording)?;
        views
            .buf_made
            .get(&words)
            .filter(|m| m.listed_recording == recording)
            .or_else(|| views.made.get(&words).filter(|m| m.listed_recording == recording))
            .map(|m| m.view.clone())
    })
}

/// Notes what is known of the record `words` in `recording`.
pub(crate) fn note_listed(recording: u64, words: [u32; 3], listed: Listed) {
    LIST_VIEWS.with(|views| {
        if let Some(views) = views.borrow_mut().as_mut().filter(|v| v.recording == recording) {
            if let Some(made) = views
                .buf_made
                .get_mut(&words)
                .filter(|m| m.listed_recording == recording)
            {
                made.listed = listed;
            } else if let Some(made) = views
                .made
                .get_mut(&words)
                .filter(|m| m.listed_recording == recording)
            {
                made.listed = listed;
            }
        }
    });
}

/// Whether a list makes a view its tables hold once (`VICTORY_LIST_VIEWS=0`:
/// for every table).
pub(crate) fn list_views() -> bool {
    crate::toggled!("VICTORY_LIST_VIEWS")
}

#[cfg(test)]
mod bake_flip_tests {
    use super::*;

    #[test]
    fn pending_list_flips_promote_once_and_clean_up() {
        let heap = 0xdead_beefusize;
        let id1 = NEXT_PENDING_FLIP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let id2 = NEXT_PENDING_FLIP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        {
            let mut pending = PENDING_LIST_FLIPS.lock().unwrap_or_else(|e| e.into_inner());
            pending.push(PendingListFlip {
                id: id1,
                origin: (1, 1),
                flip: Flip { after: 0, heap, index: 7, handle: 0, key: 11, late: Some(1) },
            });
            pending.push(PendingListFlip {
                id: id2,
                origin: (2, 1),
                flip: Flip { after: 0, heap, index: 8, handle: 0, key: 12, late: Some(1) },
            });
            PENDING_LIST_COUNT.store(pending.len(), std::sync::atomic::Ordering::Release);
        }
        let taken = take_pending_list_flip(id1).expect("id1 should be present");
        assert_eq!(taken.index, 7);
        assert!(take_pending_list_flip(id1).is_none(), "second take must be a no-op");
        remove_pending_list_flip(id2);
        assert!(take_pending_list_flip(id2).is_none(), "removed entry must be gone");
    }

    #[test]
    fn deferred_flip_closure_keeps_pending_entry_alive_until_called_or_dropped() {
        let heap = 0xcafe_babeusize;
        let id1 = NEXT_PENDING_FLIP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let id2 = NEXT_PENDING_FLIP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        {
            let mut pending = PENDING_LIST_FLIPS.lock().unwrap_or_else(|e| e.into_inner());
            for (id, idx) in [(id1, 10), (id2, 11)] {
                pending.push(PendingListFlip {
                    id,
                    origin: (3, 1),
                    flip: Flip { after: 0, heap, index: idx, handle: 0, key: 20, late: Some(1) },
                });
            }
            PENDING_LIST_COUNT.store(pending.len(), std::sync::atomic::Ordering::Release);
        }
        struct TestGuard(u64);
        impl TestGuard {
            fn id(&self) -> u64 {
                self.0
            }
        }
        impl Drop for TestGuard {
            fn drop(&mut self) {
                remove_pending_list_flip(self.0);
            }
        }
        let make_cb = |id: u64| -> Box<dyn Fn() -> Option<u32> + Send + 'static> {
            let guard = TestGuard(id);
            Box::new(move || take_pending_list_flip(guard.id()).map(|f| f.index))
        };
        let cb1 = make_cb(id1);
        let cb2 = make_cb(id2);
        // Must still be present after make_cb returns (guard moved, not dropped).
        assert_eq!(cb1(), Some(10));
        assert_eq!(cb1(), None);
        drop(cb2);
        assert!(take_pending_list_flip(id2).is_none(), "dropping uncalled closure cleans up entry");
    }

    /// Placed unordered texture views (2D and 3D) mirror onto host unordered
    /// access textures when written into a shader-visible heap, reuse an
    /// existing target at the same address, and feed shader views placed at
    /// that address in another format through `texture::alias`.
    #[test]
    fn placed_unordered_texture_view_mirrors_and_aliases_to_shader_view() {
        use super::*;

        let Some(host) = host() else {
            return; // no host GPU
        };
        let Some(heap) = HostHeap::new(false, 8) else {
            return;
        };

        // 1. 3D volume UAV (4x4x4 R32_UINT, resource flags = 0) mirrored via
        // `HostHeap::mirror(..., for_draw = false)` as a shader-visible heap
        // copy does.
        let vol_at = 0x7fed_1000_0000u64;
        let vol_res = [4, 0, 0, 0, 4, 0, 4, 0x1_0004, 42, 1, 0, 0, 0, 0];
        let mut vol_uav = [0u32; 16];
        (vol_uav[0], vol_uav[1], vol_uav[4]) = (42, 8, 4);
        (vol_uav[10], vol_uav[11]) = (vol_at as u32, (vol_at >> 32) as u32);
        let slot_mem = [0u64; 4];
        let slot_handle = slot_mem.as_ptr() as u64;
        super::super::create_placed_uav(std::ptr::null(), &vol_res, &vol_uav, slot_handle);
        assert!(heap.mirror(0, slot_handle, false).is_some());
        {
            let kept = heap.kept[0].lock().unwrap();
            let tex = kept.as_ref().expect("3D placed UAV must mirror immediately");
            // SAFETY: live D3D12 resource.
            let d = unsafe { tex.GetDesc() };
            assert_eq!(d.Dimension, D3D12_RESOURCE_DIMENSION_TEXTURE3D);
            assert_ne!(d.Flags.0 & D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS.0, 0);
        }
        // SAFETY: plain device query.
        assert!(unsafe { host.device.GetDeviceRemovedReason() }.is_ok());

        // Another placed UAV at the same address with compatible format reuses
        // the resource already recorded in `TARGETS_AT`.
        let Some(View::Unordered(first_vol, _, _)) =
            placed_texture(&View::Placed(true, vol_res, vol_uav))
        else {
            panic!("expected View::Unordered");
        };
        let mut explicit_flags = vol_res;
        explicit_flags[12] = 0x4;
        let Some(View::Unordered(second_vol, _, _)) =
            placed_texture(&View::Placed(true, explicit_flags, vol_uav))
        else {
            panic!("expected View::Unordered");
        };
        assert_eq!(first_vol, second_vol, "must reuse existing UAV texture at address");

        // 2. Cross-format aliasing: a 4x4 R9G9B9E5_SHAREDEXP (67) description
        // written through an R32_UINT (42) placed UAV and then read through an
        // R9G9B9E5_SHAREDEXP placed SRV (even if `ALLOW_UNORDERED_ACCESS` was
        // left on the SRV's resource description) copies the GPU texels across.
        let alias_at = 0x7fed_2000_0000u64;
        let rgb9e5_res = [3, 0, 0, 0, 4, 0, 4, 0x1_0001, 67, 1, 0, 0, 0x4, 0];
        let mut uav_desc = [0u32; 16];
        (uav_desc[0], uav_desc[1]) = (42, 4);
        (uav_desc[10], uav_desc[11]) = (alias_at as u32, (alias_at >> 32) as u32);
        let uav_placed = View::Placed(true, rgb9e5_res, uav_desc);
        let Some(View::Unordered(uav_obj, _, _)) = placed_texture(&uav_placed) else {
            panic!("expected placed UAV texture");
        };
        assert!(make(&uav_placed, heap.cpu(1)).flatten().is_some());

        let mut srv_words = [0u32; 16];
        (srv_words[0], srv_words[1], srv_words[2], srv_words[5]) =
            (67, 4, D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING, 1);
        (srv_words[10], srv_words[11]) = (alias_at as u32, (alias_at >> 32) as u32);
        let srv_placed = View::Placed(false, rgb9e5_res, srv_words);
        let Some(View::Shader(srv_obj, _)) = placed_texture(&srv_placed) else {
            panic!("expected placed SRV texture");
        };
        assert!(make(&srv_placed, heap.cpu(2)).flatten().is_some());
        assert_eq!(
            crate::resource::alias_of(srv_obj as crate::object::This).map(|h| h.get()),
            Some(uav_obj as crate::object::This),
            "placed SRV must find the placed UAV texture in TARGETS_AT"
        );

        // Upload a known R32_UINT pattern into `uav_obj` on the GPU, run
        // `texture::alias` into `srv_obj`, and read `srv_obj` back.
        let uav_tex = crate::resource::host_resource(uav_obj as crate::object::This).unwrap();
        let srv_tex = crate::resource::host_resource(srv_obj as crate::object::This).unwrap();
        let pattern = 0x7c40_8210u32;
        let make_buf = |heap_type, state| {
            let hp = D3D12_HEAP_PROPERTIES {
                Type: heap_type,
                ..Default::default()
            };
            let rd = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: 1024,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                ..Default::default()
            };
            let mut out: Option<ID3D12Resource> = None;
            // SAFETY: valid buffer description.
            unsafe {
                host.device
                    .CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &rd, state, None, &mut out)
                    .unwrap();
            }
            out.unwrap()
        };
        let upload = make_buf(D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_STATE_GENERIC_READ);
        let readback = make_buf(D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST);
        // SAFETY: 1024-byte upload buffer mapped on CPU.
        unsafe {
            let mut ptr = std::ptr::null_mut();
            upload.Map(0, None, Some(&mut ptr)).unwrap();
            std::slice::from_raw_parts_mut(ptr.cast::<u32>(), 256).fill(pattern);
            upload.Unmap(0, None);
        }

        let list = host.new_list().unwrap();
        crate::list::ensure_state(&list, uav_obj as crate::object::This, 0x400); // COPY_DEST
        let buf_loc = |buf: &ID3D12Resource, format| D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: borrowed pointer not released by the copy location.
            pResource: unsafe { std::mem::transmute_copy(buf) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: 0,
                    Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                        Format: format,
                        Width: 4,
                        Height: 4,
                        Depth: 1,
                        RowPitch: 256,
                    },
                },
            },
        };
        let tex_loc = |tex: &ID3D12Resource| D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: borrowed pointer not released by the copy location.
            pResource: unsafe { std::mem::transmute_copy(tex) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: 0,
            },
        };
        // SAFETY: open list and live resources in matching copy states.
        unsafe {
            list.list.CopyTextureRegion(
                &tex_loc(uav_tex),
                0,
                0,
                0,
                &buf_loc(&upload, DXGI_FORMAT_R32_UINT),
                None,
            );
        }
        crate::list::ensure_state(&list, uav_obj as crate::object::This, 0x8); // UNORDERED_ACCESS
        assert!(crate::texture::alias(
            &list,
            srv_obj as crate::object::This,
            uav_obj as crate::object::This
        ));
        crate::list::ensure_state(&list, srv_obj as crate::object::This, 0x800); // COPY_SOURCE
        // SAFETY: open list and `srv_tex` transitioned to `COPY_SOURCE`.
        unsafe {
            list.list.CopyTextureRegion(
                &buf_loc(&readback, DXGI_FORMAT_R9G9B9E5_SHAREDEXP),
                0,
                0,
                0,
                &tex_loc(srv_tex),
                None,
            );
        }
        list.close();
        host.execute(&[&list]);

        // SAFETY: GPU execution finished; readback holds 1024 bytes.
        let got = unsafe {
            let mut ptr = std::ptr::null_mut();
            readback.Map(0, None, Some(&mut ptr)).unwrap();
            let word = *ptr.cast::<u32>();
            readback.Unmap(0, None);
            word
        };
        assert_eq!(got, pattern);
        // SAFETY: plain device query.
        assert!(unsafe { host.device.GetDeviceRemovedReason() }.is_ok());
    }

    #[test]
    fn queue_marks_track_texture_queue_state() {
        let marks = std::sync::Arc::new(QueueMarks::new(16));
        let mut queue = TextureQueue::with_marks(marks.clone());
        assert_eq!(marks.get(3), Some(0));
        assert!(!marks.has_held());
        assert_eq!(marks.writes(), 0);

        queue.written(3, 1, 1, false);
        assert_eq!(marks.get(3), Some(1));
        assert_eq!(marks.writes(), 1);

        // `seen = true` leaves an already queued slot untouched.
        queue.written(3, 2, 2, true);
        assert_eq!(marks.get(3), Some(1));
        assert_eq!(marks.writes(), 1);

        queue.hold(3, 1, 5);
        assert!(marks.has_held());
        assert_eq!(queue.room(5), 1);
        assert!(!marks.has_held());
        assert_eq!(marks.get(3), Some(1));

        queue.hold(3, 1, 8);
        assert!(marks.has_held());
        assert!(queue.reschedule(3, 1).is_some());
        assert!(!marks.has_held());

        // Stale write number must not clear slot.
        queue.done(3, 999);
        assert_eq!(marks.get(3), Some(1));

        queue.done(3, 1);
        assert_eq!(marks.get(3), Some(0));

        queue.changed(4, 3, 3);
        assert_eq!(marks.get(4), Some(2));
        assert_eq!(marks.writes(), 2);

        queue.remove(4);
        assert_eq!(marks.get(4), Some(0));
        assert_eq!(marks.writes(), 2);
    }

    #[test]
    fn card_table_shadow_skips_unchanged_and_marks_dirty_on_change() {
        let Some(host) = crate::host::host() else {
            return;
        };
        let table = CardTable::new_inner(host, 8192, "card table shadow test", false).expect("card table");
        assert!(table.drain_dirty_spans().is_empty(), "fresh zeroed table has no dirty pages");
        // Writing 0 over 0 must skip marking dirty pages.
        table.write_u32(0, 0);
        table.write_u64(1, 0);
        assert!(table.drain_dirty_spans().is_empty(), "unchanged zero writes must not dirty pages");
        // Changing a u32 dirties page 0; repeating the same value must not dirty it again.
        table.write_u32(5, 0x1234_5678);
        let spans = table.drain_dirty_spans();
        if table.on_card {
            assert_eq!(spans, vec![(0, 4096)]);
        }
        table.write_u32(5, 0x1234_5678);
        assert!(table.drain_dirty_spans().is_empty(), "repeated u32 write must not re-dirty");
        // Changing a u64 on page 1 dirties page 1; repeating it must not re-dirty.
        table.write_u64(512, 0xdead_beef_cafe_babe);
        let spans = table.drain_dirty_spans();
        if table.on_card {
            assert_eq!(spans, vec![(4096, 4096)]);
        }
        table.write_u64(512, 0xdead_beef_cafe_babe);
        assert!(table.drain_dirty_spans().is_empty(), "repeated u64 write must not re-dirty");
    }

    #[test]
    fn flush_table_batch_coalesces_null_runs_and_stays_debug_clean() {
        let Some(host) = crate::host::host() else {
            return;
        };
        // Use a portable (no raw-twins) heap so the direct-mapped CBV staging cache path
        // is exercised identically on NVIDIA, AMD, and WARP adapters.
        let heap = HostHeap::new_with(false, 64, Some(PORTABLE_VIEWS), None).expect("host heap");
        let first = heap.dynamic_try(24).expect("24 dynamic slots");
        let mut batch = TableBatch::default();
        // Queue 20 contiguous null descriptors (> NULL_RUN = 16) plus 1 disjoint slot.
        for i in 0..20 {
            heap.make_null_into(first + i, &mut batch);
        }
        heap.make_null_into(first + 22, &mut batch);
        assert_eq!(batch.dsts.len(), 21);
        assert_eq!(batch.srcs.len(), 21);
        heap.flush_table_batch(&mut batch);
        assert!(batch.dsts.is_empty());
        assert!(batch.srcs.is_empty());
        // Coalesced dsts: [0..20) + [22..23) -> 2 ranges; srcs: [0..16) + [0..4) + [0..1) -> 3 ranges.
        assert_eq!(batch.dst_starts.len(), 2);
        assert_eq!(batch.dst_sizes, vec![20, 1]);
        assert_eq!(batch.src_starts.len(), 3);
        assert_eq!(batch.src_sizes, vec![16, 4, 1]);
        heap.release(first, 24);
        crate::host::flush_thread_retired();
        assert_eq!(host.log_messages(), None);
    }

    #[test]
    fn needs_gpu_settle_for_bake_ignores_pending_list_flips() {
        let Some(_host) = crate::host::host() else {
            return;
        };
        let heap = HostHeap::new(false, 32).expect("host heap");
        assert!(!heap.needs_gpu_settle_for_bake());
        // Unsubmitted per-list pending flips cannot be drained by `settle_for_fence()`,
        // so `needs_gpu_settle_for_bake` must ignore `PENDING_LIST_FLIPS`.
        let id = NEXT_PENDING_FLIP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        {
            let mut pending = PENDING_LIST_FLIPS.lock().unwrap_or_else(|e| e.into_inner());
            pending.push(PendingListFlip {
                id,
                origin: (0x1000, 1),
                flip: Flip {
                    after: 0,
                    heap: std::ptr::from_ref(&heap) as usize,
                    index: 0,
                    handle: 0,
                    key: 0,
                    late: None,
                },
            });
            PENDING_LIST_COUNT.store(pending.len(), std::sync::atomic::Ordering::Release);
        }
        let needs = heap.needs_gpu_settle_for_bake();
        remove_pending_list_flip(id);
        assert!(!needs);
    }

    #[test]
    fn texture_slots_due_for_bake_filters_old_backlog_and_keeps_recent_and_recheck() {
        let Some(_host) = crate::host::host() else {
            return;
        };
        let heap = HostHeap::new(false, 64).expect("host heap");
        {
            let mut q = heap.textures.lock().unwrap_or_else(|e| e.into_inner());
            // Old distant city streaming backlog: written 500 frames ago.
            q.written(1, 100, 100, false);
            q.written(2, 120, 120, false);
            // Old slot that was partially uploaded (FLAG_MAPPED): must be kept.
            q.written(3, 150, 150, false);
            let w3 = q.entry(3).unwrap().write;
            q.partly(3, w3, 600, 4096);
            // Old slot scheduled for exact recheck within ahead window (FLAG_CHECKED): must be kept.
            q.written(4, 200, 200, false);
            let w4 = q.entry(4).unwrap().write;
            q.recheck(
                4,
                w4,
                602,
                TextureRecheck {
                    address: 0x1000,
                    bytes: 4096,
                    fingerprint: 1,
                    unchanged_looks: 0,
                    uploaded: 200,
                    changed_in_place: false,
                },
            );
            // Recent slots written within the 64-frame bake window: must be kept newest-first.
            q.written(5, 580, 580, false);
            q.written(6, 599, 599, false);
        }
        let (order, known, census, on_time) = heap.texture_slots_due_for_bake(600, 604, 64);
        assert_eq!(census[0], 6, "census must still report full queue size");
        let slots: Vec<u32> = order.iter().map(|&(idx, _)| idx).collect();
        // Stale slots 1 & 2 excluded; again (4, 3 newest-first) before fresh (6, 5 newest-first).
        assert!(!slots.contains(&1));
        assert!(!slots.contains(&2));
        assert_eq!(slots, vec![4, 3, 6, 5]);
        assert!(known[0].is_some(), "slot 4 recheck metadata must be preserved");
        assert!(known[1].is_none());
        assert_eq!(on_time, 3, "slots 3, 5, 6 are due at frame 600 (slot 4 is ahead at 602)");
    }

    #[test]
    fn cbv_stage_cache_reuses_entries_handles_collisions_and_stays_debug_clean() {
        let Some(host) = crate::host::host() else {
            return;
        };
        // Use a portable (no raw-twins) heap so the direct-mapped CBV staging cache path
        // is exercised identically on NVIDIA, AMD, and WARP adapters.
        let heap = HostHeap::new_with(false, 64, Some(PORTABLE_VIEWS), None).expect("host heap");
        let first = heap.dynamic_try(8).expect("8 dynamic slots");
        let props = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_UPLOAD,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: 256 * 1024,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut buf: Option<ID3D12Resource> = None;
        // SAFETY: plain upload buffer on our device.
        unsafe {
            host.device
                .CreateCommittedResource(
                    &props,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                    None,
                    &mut buf,
                )
                .expect("create upload buffer");
        }
        let buf = buf.unwrap();
        // SAFETY: live buffer.
        let base_gpu = unsafe { buf.GetGPUVirtualAddress() };
        let mut batch = TableBatch::default();

        // Repeated identical `(gpu, size)` must hit the direct-mapped cache (`cbv_used == 0`).
        heap.constant_at_into(first, &buf, base_gpu, 256, &mut batch);
        heap.constant_at_into(first + 1, &buf, base_gpu, 256, &mut batch);
        assert_eq!(batch.cbv_used, 0);
        assert_eq!(batch.srcs.len(), 2);
        assert_eq!(batch.srcs[0].ptr, batch.srcs[1].ptr, "cache hit must reuse the same descriptor handle");

        // Two distinct addresses that collide on the same 512-slot index in the same batch:
        // offset `512 * 256 = 131072` flips bit 17 (`>> 8` bit 9, ignored by `& 511`) without
        // touching bits 20..28 unless `base_gpu` carries across a 1 MiB boundary; find a colliding offset.
        let slot_of = |gpu: u64, sz: u32| {
            (((gpu >> 8) ^ (gpu >> 20) ^ u64::from(sz >> 8)) as usize) & (CBV_CACHE_SLOTS - 1)
        };
        let target_slot = slot_of(base_gpu, 256);
        let collide_off = (1u64..1024)
            .map(|k| k * 256)
            .find(|&off| slot_of(base_gpu + off, 256) == target_slot)
            .expect("colliding offset within 256 KiB");
        heap.constant_at_into(first + 2, &buf, base_gpu + collide_off, 256, &mut batch);
        assert_eq!(batch.cbv_used, 1, "same-batch collision must fall back to linear staging slot");
        assert_ne!(batch.srcs[2].ptr, batch.srcs[0].ptr);

        // Flush advances `batch_gen` and clears `cbv_used`.
        heap.flush_table_batch(&mut batch);
        assert_eq!(batch.cbv_used, 0);

        // Next batch can overwrite the cache slot without hitting linear fallback.
        heap.constant_at_into(first + 3, &buf, base_gpu + collide_off, 256, &mut batch);
        assert_eq!(batch.cbv_used, 0);
        heap.flush_table_batch(&mut batch);

        let before = TEXTURE_VIEW_EPOCH.load(std::sync::atomic::Ordering::Acquire);
        bump_texture_view_epoch();
        assert!(TEXTURE_VIEW_EPOCH.load(std::sync::atomic::Ordering::Acquire) > before);

        heap.release(first, 8);
        crate::host::flush_thread_retired();
        assert_eq!(host.log_messages(), None);
    }

    #[test]
    fn raw_view_cache_hits_invalidates_on_epoch_and_stays_debug_clean() {
        let Some(host) = crate::host::host() else {
            return;
        };
        // Use a portable (no raw-twins) heap so the direct-mapped CBV staging cache path
        // is exercised identically on NVIDIA, AMD, and WARP adapters.
        let heap = HostHeap::new_with(false, 64, Some(PORTABLE_VIEWS), None).expect("host heap");
        let first = heap.dynamic_try(8).expect("8 dynamic slots");
        let buf = host.uav_buffer(4096).expect("uav buffer");

        // Same `(buffer, offset, elements, is_uav)` hits the TLS raw view cache.
        let h_srv1 = raw_view_cached(host, &buf, 64, 256, false).expect("cached srv");
        let h_srv2 = raw_view_cached(host, &buf, 64, 256, false).expect("cached srv hit");
        assert_eq!(h_srv1.ptr, h_srv2.ptr);
        // UAV vs SRV hashes/compares separately and writes a valid descriptor.
        let h_uav1 = raw_view_cached(host, &buf, 64, 256, true).expect("cached uav");
        let h_uav2 = raw_view_cached(host, &buf, 64, 256, true).expect("cached uav hit");
        assert_eq!(h_uav1.ptr, h_uav2.ptr);

        // End-to-end `raw_at` / `raw_uav_at` and epoch invalidation stay debug-layer clean.
        heap.raw_at(first, &buf, 64, 1024);
        heap.raw_at(first + 1, &buf, 64, 1024);
        heap.raw_uav_at(first + 2, &buf, 64, 1024);
        bump_buffer_view_epoch();
        heap.raw_at(first + 3, &buf, 64, 1024);
        heap.raw_uav_at(first + 4, &buf, 64, 1024);
        heap.null_raw_at(first);
        heap.null_raw_uav_at(first + 2);

        heap.release(first, 8);
        crate::host::flush_thread_retired();
        assert_eq!(host.log_messages(), None);
    }

    #[test]
    fn per_texture_view_gen_invalidates_only_target_without_wiping_buffers() {
        let Some(host) = crate::host::host() else {
            return;
        };
        // Use a portable (no raw-twins) heap so the direct-mapped CBV staging cache path
        // is exercised identically on NVIDIA, AMD, and WARP adapters.
        let heap = HostHeap::new_with(false, 64, Some(PORTABLE_VIEWS), None).expect("host heap");
        let first = heap.dynamic_try(8).expect("8 dynamic slots");
        let memory = vec![0u64; 1 << 14];
        let base = (memory.as_ptr() as u64).next_multiple_of(4096);
        let addr_buf = base;
        let addr_tex_a = base + 0x4000;
        let addr_tex_b = base + 0x8000;

        // Buffer view (R16G16B16A16_UINT).
        let buf_res: [u32; 14] = [1, 0, 0, 0, 4096, 0, 1, 1 | 1 << 16, 0, 1, 0, 1, 0, 0];
        let mut buf_desc = [0u32; 16];
        buf_desc[..10].copy_from_slice(&[12, 1, 5768, 0, 0, 0, 64, 0, 0, 0]);
        (buf_desc[10], buf_desc[11]) = (addr_buf as u32, (addr_buf >> 32) as u32);
        let view_buf = View::Placed(false, buf_res, buf_desc);

        // Two distinct placed 2D textures (R8G8B8A8_UNORM = 28, dim = 3, 16x16, 1 mip).
        let tex_res: [u32; 14] = [3, 0, 0, 0, 16, 0, 16, 1 | 1 << 16, 28, 1, 0, 0, 0, 0];
        let make_tex_view = |addr: u64| {
            let mut d = [0u32; 16];
            // format=28, dim=4 (Texture2D), mapping=5768, pad=0, most_detailed_mip=0, mip_levels=1
            d[..10].copy_from_slice(&[28, 4, 5768, 0, 0, 1, 0, 0, 0, 0]);
            (d[10], d[11]) = (addr as u32, (addr >> 32) as u32);
            View::Placed(false, tex_res, d)
        };
        let view_a = make_tex_view(addr_tex_a);
        let view_b = make_tex_view(addr_tex_b);

        let mut slots_mem = [[0u32; 8]; 3];
        crate::descriptor::record(slots_mem[0].as_mut_ptr() as u64, view_buf);
        crate::descriptor::record(slots_mem[1].as_mut_ptr() as u64, view_a);
        crate::descriptor::record(slots_mem[2].as_mut_ptr() as u64, view_b);
        let rec_buf = [slots_mem[0][0], slots_mem[0][1], slots_mem[0][2]];
        let rec_a = [slots_mem[1][0], slots_mem[1][1], slots_mem[1][2]];
        let rec_b = [slots_mem[2][0], slots_mem[2][1], slots_mem[2][2]];

        let mut batch = TableBatch::default();
        // Cold population on recording 101.
        let _ = heap.make_listed_into(101, rec_buf, first, None, None, false, 0, &mut batch).expect("buf cold");
        let _ = heap.make_listed_into(101, rec_a, first + 1, None, None, false, 0, &mut batch).expect("tex A cold");
        let _ = heap.make_listed_into(101, rec_b, first + 2, None, None, false, 0, &mut batch).expect("tex B cold");
        heap.flush_table_batch(&mut batch);

        // Recording 102: all three hit cache.
        assert!(heap.make_listed_into(102, rec_buf, first, None, None, false, 0, &mut batch).expect("buf hit").3);
        assert!(heap.make_listed_into(102, rec_a, first + 1, None, None, false, 0, &mut batch).expect("tex A hit").3);
        assert!(heap.make_listed_into(102, rec_b, first + 2, None, None, false, 0, &mut batch).expect("tex B hit").3);
        heap.flush_table_batch(&mut batch);

        // Bump `view_gen` on texture A ONLY: A must rebuild (`cache_hit == false`),
        // while texture B AND the buffer MUST stay warm (`cache_hit == true`).
        let tex_a_obj = crate::resource::placed_known(addr_tex_a, &tex_res).expect("placed tex A");
        let copy_a = crate::resource::host_copy(tex_a_obj).expect("host copy A");
        copy_a.view_gen.fetch_add(1, std::sync::atomic::Ordering::Release);

        assert!(heap.make_listed_into(103, rec_buf, first, None, None, false, 0, &mut batch).expect("buf still hot").3);
        assert!(!heap.make_listed_into(103, rec_a, first + 1, None, None, false, 0, &mut batch).expect("tex A rebuilt").3);
        assert!(heap.make_listed_into(103, rec_b, first + 2, None, None, false, 0, &mut batch).expect("tex B still hot").3);
        // Mid-batch global texture epoch bump must NOT invalidate cached buffers.
        bump_texture_view_epoch();
        assert!(heap.make_listed_into(103, rec_buf, first + 3, None, None, false, 0, &mut batch).expect("buf immune to tex_stale").3);
        heap.flush_table_batch(&mut batch);

        heap.release(first, 8);
        crate::host::flush_thread_retired();
        assert_eq!(host.log_messages(), None);
    }

    #[test]
    fn dynamic_slots_for_portable_and_uncapped_hosts() {
        let nvidia_null = PORTABLE_VIEWS - 1;
        assert_eq!(
            dynamic_slots_for(1_000_000, nvidia_null, None),
            (PORTABLE_DYNAMIC_DEFAULT, false)
        );
        assert_eq!(
            dynamic_slots_for(1_048_576, nvidia_null, None),
            (PORTABLE_DYNAMIC_DEFAULT, false)
        );
        assert_eq!(
            dynamic_slots_for(1_000_000, nvidia_null, Some(393_216)),
            (393_216, false)
        );
        assert_eq!(
            dynamic_slots_for(1_000_000, nvidia_null, Some(524_288)),
            (524_288, false)
        );
        assert_eq!(
            dynamic_slots_for(1_000_000, nvidia_null, Some(900_000)),
            (PORTABLE_DYNAMIC_CAP, true)
        );
        assert_eq!(dynamic_slots_for(600_000, nvidia_null, None), (399_998, false));
        assert_eq!(dynamic_slots_for(4, nvidia_null, None), (PORTABLE_DYNAMIC_CAP, false));

        let amd_null = UNCAPPED_VIEWS - 1;
        assert_eq!(dynamic_slots_for(1_000_000, amd_null, None), (DYNAMIC << 2, false));
        assert_eq!(dynamic_slots_for(1_000_000, amd_null, Some(524_288)), (524_288, false));

        assert_eq!(dynamic_slots_for(4, 0, None), (DYNAMIC, false));
        assert_eq!(dynamic_slots_for(4, 0, Some(393_216)), (393_216, false));
    }

    #[test]
    fn host_heap_honors_dynamic_slots_within_portable_views_cap() {
        let nvidia_null = PORTABLE_VIEWS - 1;
        let Some(default_heap) = HostHeap::new_with(false, 1_000_000, Some(nvidia_null), None) else {
            return;
        };
        // SAFETY: live heap query.
        assert_eq!(unsafe { default_heap.heap.GetDesc().NumDescriptors }, PORTABLE_VIEWS);
        assert_eq!(default_heap.dynamic, PORTABLE_DYNAMIC_DEFAULT);
        assert_eq!(default_heap.count, nvidia_null - PORTABLE_DYNAMIC_DEFAULT);

        let raised = HostHeap::new_with(false, 1_000_000, Some(nvidia_null), Some(393_216))
            .expect("PORTABLE_VIEWS heap with 393,216 dynamic slots");
        // SAFETY: live heap query.
        assert_eq!(unsafe { raised.heap.GetDesc().NumDescriptors }, PORTABLE_VIEWS);
        assert_eq!(raised.dynamic, 393_216);
        assert_eq!(raised.count, nvidia_null - 393_216);
        assert_eq!(raised.dynamic(393_216), Some(raised.count));
        assert_eq!(raised.dynamic(1), None);

        let capped = HostHeap::new_with(false, 1_000_000, Some(nvidia_null), Some(900_000))
            .expect("PORTABLE_VIEWS heap with capped dynamic slots");
        assert_eq!(capped.dynamic, PORTABLE_DYNAMIC_CAP);
        assert_eq!(capped.count, nvidia_null - PORTABLE_DYNAMIC_CAP);
        assert_eq!(capped.dynamic(PORTABLE_DYNAMIC_CAP), Some(capped.count));
    }

    #[test]
    fn small_linear_lookup_neighbours_stay() {
        let desc = [2u32, 0, 0, 0, 13, 0, 1, 0x1_0001, 29, 1, 0, 1, 0, 0];
        let mut spans = Spans::default();
        let bytes = spans.bytes(&desc).unwrap();
        assert_eq!(bytes, 256);
        let at = 0x1_0900;
        for (slot, offset) in [(1, 0), (2, 0x400), (3, 0x800)] {
            assert!(spans.note(slot, at + offset, at + offset + bytes, true).is_empty());
        }
        assert_eq!(spans.by_slot.len(), 3);
        assert!(spans.note(4, at + 0x400, at + 0x400 + bytes, false).is_empty());
        assert_eq!(spans.by_slot.len(), 4);
        let mut stale = spans.note(5, at + 0x480, at + 0x680, true);
        stale.sort_unstable();
        assert_eq!(stale, [2, 4]);
        assert!(spans.by_slot.contains_key(&1) && spans.by_slot.contains_key(&3));
    }

    #[test]
    fn shortened_view_mip_range_fits_the_host_texture() {
        let mut desc = srv_desc(&[98, 4, 5768, 0, 4, 5, 0, 0, 0, 0]);
        from_base(&mut desc, 1);
        clamp_view_mips(&mut desc, 7);
        // SAFETY: Texture2D view dimension.
        let t = unsafe { desc.Anonymous.Texture2D };
        assert_eq!((t.MostDetailedMip, t.MipLevels), (3, 4));
        let mut desc = srv_desc(&[98, 4, 5768, 0, 99, u32::MAX, 0, 0, 0, 0]);
        clamp_view_mips(&mut desc, 7);
        // SAFETY: Texture2D view dimension.
        let t = unsafe { desc.Anonymous.Texture2D };
        assert_eq!((t.MostDetailedMip, t.MipLevels), (6, u32::MAX));
    }

    #[test]
    fn raw_range_clamps_and_rejects_bad_ranges() {
        assert_eq!(raw_range(1024, 16, 64), (Some(RawRange { first: 4, elements: 16 }), None));
        assert_eq!(raw_range(1024, 4, 64), (None, Some(Cut::Unaligned)));
        assert_eq!(raw_range(1024, 1024, 64), (None, Some(Cut::Past)));
        assert_eq!(
            raw_range(1024, 960, 256),
            (Some(RawRange { first: 240, elements: 16 }), Some(Cut::Length))
        );
        assert_eq!(
            raw_range(1024, 0, 2),
            (Some(RawRange { first: 0, elements: 1 }), Some(Cut::Short))
        );
    }

    #[test]
    fn stale_release_checks_record_liveness_and_rewrites() {
        let dead = (1u64 << 32) | 7;
        let new = (2u64 << 32) | 7;
        assert!(stale_release(dead, dead, false));
        assert!(!stale_release(dead, new, false));
        assert!(!stale_release(dead, new, true));
        assert!(!stale_release(dead, dead, true));
        assert!(!stale_release(0, 0, false));
        assert!(!stale_release(42, 42, false));
        assert!(!stale_release(dead, 0, false));
    }

    #[test]
    fn slots_held_back_for_the_title_never_go_to_a_table() {
        let mut bits = vec![0u64; 1];
        let split = Split::new(64);
        bitmap_set(&mut bits, 4, 4);
        let taken = split.hold_back(&mut bits, 64, 0, 16);
        assert_eq!(taken, 12);
        assert_eq!(split.outstanding.load(std::sync::atomic::Ordering::Relaxed), 4);
        assert!(split.defer(5, 105, 0x1234));
        let mut for_title = Vec::new();
        let kept = split.keep_released(&mut bits, 4, 8, &mut for_title);
        assert_eq!(kept, 4);
        assert_eq!(for_title, [4, 5, 6, 7]);
        assert_eq!(split.take_handles(100, &for_title), [(105, 0x1234)]);
        assert!(bitmap_taken(&bits, 64, 5));
    }

    #[test]
    fn changed_soon_goes_ahead_of_fresh_slots() {
        let mut q = TextureQueue::default();
        for i in 0..8u32 {
            q.written(10 + i, u64::from(i) + 1, 0, false);
        }
        q.changed_soon(3, 9, 9);
        q.changed(4, 9, 9);
        let order: Vec<u32> = q.due(9, 100).into_iter().map(|d| d.0).collect();
        assert_eq!(order[0], 3);
        assert_eq!(order.len(), 10);
        assert_eq!(q.due(9, 1)[0].0, 3);
        q.changed(3, 10, 10);
        q.written(20, 11, 0, false);
        assert_eq!(q.due(11, 100)[0].0, 20);
    }

    #[test]
    fn a_view_placed_in_a_written_texture_is_a_view_of_that_texture() {
        use windows::core::Interface;
        let Some(_) = host() else {
            return;
        };
        if !crate::resource::alias_views() {
            return;
        }
        let Some(heap) = HostHeap::new(false, 8) else {
            return;
        };
        let at = 0x7fed_3000_0000u64;
        let rgb9e5 = [3, 0, 0, 0, 16, 0, 16, 0x1_0001, 67, 1, 0, 0, 0x4, 0];
        let mut uav_words = [0u32; 16];
        (uav_words[0], uav_words[1]) = (42, 4);
        (uav_words[10], uav_words[11]) = (at as u32, (at >> 32) as u32);
        let uav_placed = View::Placed(true, rgb9e5, uav_words);
        let Some(View::Unordered(uav_obj, _, _)) = placed_texture(&uav_placed) else {
            panic!("expected placed UAV texture");
        };
        assert!(make(&uav_placed, heap.cpu(1)).flatten().is_some());

        let mut srv_words = [0u32; 16];
        (srv_words[0], srv_words[1], srv_words[2], srv_words[5]) =
            (67, 4, D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING, 1);
        (srv_words[10], srv_words[11]) = (at as u32, (at >> 32) as u32);
        let srv_placed = View::Placed(false, rgb9e5, srv_words);
        let Some(View::Shader(srv_obj, _)) = placed_texture(&srv_placed) else {
            panic!("expected placed SRV texture");
        };
        let shown = make(&srv_placed, heap.cpu(2)).flatten().expect("a view of the written texture");
        let written = crate::resource::host_resource(uav_obj as crate::object::This).unwrap();
        assert_eq!(shown.as_raw(), written.as_raw());
        assert!(crate::resource::alias_through(
            srv_obj as crate::object::This,
            uav_obj as crate::object::This
        ));
        crate::resource::alias_gone(srv_obj as crate::object::This);
        assert!(!crate::resource::alias_through(
            srv_obj as crate::object::This,
            uav_obj as crate::object::This
        ));
    }

    /// B7: mode 0 (and unknown modes) keep the original mapping byte-for-byte:
    /// 512 unpadded locks, `index % 512`, whatever the heap's size.
    #[test]
    fn made_locks_mode_zero_keeps_the_512_modulo_mapping() {
        for count in [0, 1, 8, 65536] {
            for mode in [0, 3, 255] {
                let made = Made::with_mode(count, mode);
                assert_eq!(made.lock_count(), 512);
                for i in [0, 1, 511, 512, 513, 65535, 1 << 20, u32::MAX] {
                    assert_eq!(made.lock_index(i), i as usize % 512, "count {count}, mode {mode}, slot {i}");
                }
            }
        }
    }

    /// B7: modes 1/2 map exactly as `Stripes` does, scale down for small
    /// heaps, and spread the regular strides the modulo collides on.
    #[test]
    fn made_locks_hash_modes_follow_stripes_and_spread_strides() {
        for count in [0, 1, 63, 128, 4096, 1 << 20] {
            for mode in [1, 2] {
                let made = Made::with_mode(count, mode);
                let map = Stripes::new(count, mode);
                assert_eq!(made.lock_count(), map.len());
                assert!((64..=16384).contains(&made.lock_count()));
                for i in [0, 1, 63, 64, 511, 512, 65535, 1 << 20, u32::MAX] {
                    assert_eq!(made.lock_index(i), map.at(i));
                    assert!(made.lock_index(i) < made.lock_count());
                }
            }
        }
        assert_eq!(Made::with_mode(1 << 20, 1).lock_count(), 1024);
        assert_eq!(Made::with_mode(1 << 20, 2).lock_count(), 16384);
        // Slots a stride of 512 apart all share one lock under the modulo;
        // the mode-2 hash spreads them (>200 of 256 distinct, as the ported
        // stripes test asks of stride 64).
        let made = Made::with_mode(1 << 20, 2);
        let spread: std::collections::HashSet<usize> = (0..256).map(|i| made.lock_index(i * 512)).collect();
        assert!(spread.len() > 200, "only {} distinct locks", spread.len());
        let fixed = Made::with_mode(1 << 20, 0);
        assert_eq!((0..256).map(|i| fixed.lock_index(i * 512)).collect::<std::collections::HashSet<_>>().len(), 1);
    }

    /// B7: one slot is one lock under contention — eight threads increment
    /// the same stride-512 slots under `Made::lock` (mode 2), read-modify-write
    /// non-atomically: no update is lost, so the sum is exact.
    #[test]
    fn made_locks_serialize_concurrent_writers_of_one_slot() {
        const T: u64 = 8;
        const N: usize = 1000;
        let made = Made::with_mode(1 << 20, 2);
        std::thread::scope(|scope| {
            for _ in 0..T {
                scope.spawn(|| {
                    for i in 0..N {
                        let slot = (i * 512) as u32;
                        let _held = made.lock(slot);
                        let seen = made.get(slot).unwrap();
                        made.set(slot, seen + 1);
                    }
                });
            }
        });
        for i in 0..N {
            assert_eq!(made.get((i * 512) as u32), Some(T), "slot {}", i * 512);
        }
    }

    /// A6.1: the classifier mirrors `null_for`'s arms over all five kinds.
    /// Every buffer UAV null is the one typed `R32_UINT` (larp distinguishes
    /// raw/float/uint; we do not), and texture-specific nulls are `OTHER`.
    #[test]
    fn null_kind_classification_mirrors_null_for() {
        let buf_res = [1u32, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let tex_res = [3u32, 0, 0, 0, 4, 0, 4, 0, 98, 1, 0, 0, 0, 0];
        let srv = |dim: u32| {
            let mut d = [0u32; 10];
            d[1] = dim;
            d
        };
        let placed = |dim: u32| {
            let mut d = [0u32; 16];
            d[1] = dim;
            d
        };
        assert_eq!(null_kind_for(&View::Constant(0x1000, 256)), NULL_KIND_CBV);
        assert_eq!(null_kind_for(&View::Shader(0, Some(srv(1)))), NULL_KIND_BUF_SRV);
        assert_eq!(null_kind_for(&View::Placed(false, buf_res, [0; 16])), NULL_KIND_BUF_SRV);
        assert_eq!(null_kind_for(&View::Unordered(0, 0, Some(srv(1)))), NULL_KIND_BUF_UAV);
        assert_eq!(null_kind_for(&View::Placed(true, buf_res, placed(1))), NULL_KIND_BUF_UAV);
        // Raw, typed-float and typed-uint buffer UAVs: all the same null here.
        for format in [0u32, 41, 42] {
            let mut d = srv(1);
            d[0] = format;
            assert_eq!(null_kind_for(&View::Unordered(0, 0, Some(d))), NULL_KIND_BUF_UAV);
        }
        // Texture nulls of every dimension keep the title's shape: OTHER.
        for dim in 2..=10 {
            assert_eq!(null_kind_for(&View::Shader(0, Some(srv(dim)))), NULL_KIND_OTHER, "SRV dim {dim}");
            assert_eq!(null_kind_for(&View::Unordered(0, 0, Some(srv(dim)))), NULL_KIND_OTHER, "UAV dim {dim}");
            assert_eq!(null_kind_for(&View::Placed(true, tex_res, placed(dim))), NULL_KIND_OTHER, "placed UAV dim {dim}");
            assert_eq!(null_kind_for(&View::Placed(false, tex_res, placed(dim))), NULL_KIND_OTHER, "placed SRV dim {dim}");
        }
        // A texture UAV of no (or a buffer's) dimension is still a 2D null.
        assert_eq!(null_kind_for(&View::Unordered(0, 0, None)), NULL_KIND_OTHER);
        assert_eq!(null_kind_for(&View::Placed(true, tex_res, placed(0))), NULL_KIND_OTHER);
        // Everything `null_for` answers with `null_view` (including
        // `null_like` of a non-texture dimension): the default null 2D SRV.
        assert_eq!(null_kind_for(&View::Shader(0, None)), NULL_KIND_DEFAULT_SRV);
        assert_eq!(null_kind_for(&View::Shader(0, Some(srv(0)))), NULL_KIND_DEFAULT_SRV);
        assert_eq!(null_kind_for(&View::Shader(0, Some(srv(11)))), NULL_KIND_DEFAULT_SRV);
        assert_eq!(null_kind_for(&View::Placed(false, tex_res, placed(0))), NULL_KIND_DEFAULT_SRV);
        assert_eq!(null_kind_for(&View::Sampler([0; 13])), NULL_KIND_DEFAULT_SRV);
        assert_eq!(null_kind_for(&View::ConsoleSampler([0; 27])), NULL_KIND_DEFAULT_SRV);
    }

    /// A6.1: the skip predicate's truth table — every condition is needed,
    /// and the flag off never skips (the old behaviour).
    #[test]
    fn null_mirror_skip_needs_every_condition() {
        for wanted in [NULL_KIND_CBV, NULL_KIND_BUF_SRV, NULL_KIND_BUF_UAV, NULL_KIND_DEFAULT_SRV] {
            assert!(null_mirror_skip(true, true, 0, wanted, Some(wanted)));
            assert!(!null_mirror_skip(true, true, 0, wanted, Some(wanted + 1)));
            assert!(!null_mirror_skip(true, true, 0, wanted, None));
            assert!(!null_mirror_skip(true, true, 1, wanted, Some(wanted)));
            assert!(!null_mirror_skip(true, false, 0, wanted, Some(wanted)));
            assert!(!null_mirror_skip(false, true, 0, wanted, Some(wanted)));
        }
        // A texture-specific null is never interchangeable, even with itself.
        assert!(!null_mirror_skip(true, true, 0, NULL_KIND_OTHER, Some(NULL_KIND_OTHER)));
    }

    /// A6.1: every slot starts as the default null (`fill_null`), the null
    /// writers keep the kind exact, a real CBV notes `OTHER`, and the notes
    /// are bounds-checked (sampler heaps carry no kinds).
    #[test]
    fn null_kind_starts_default_and_writers_note_their_kind() {
        let Some(heap) = HostHeap::new(false, 8) else {
            return; // no host GPU
        };
        let kind = |i: u32| heap.null_kind[i as usize].load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(kind(0), NULL_KIND_DEFAULT_SRV);
        heap.make_null(0);
        assert_eq!(kind(0), NULL_KIND_DEFAULT_SRV);
        // A record no view answers (index u32::MAX, generation 1): `unmake`
        // falls back to `null_view`, which is the default null.
        let dead = (1u64 << 32) | u64::from(u32::MAX);
        heap.made.set(0, dead);
        heap.unmake(0);
        assert_eq!(kind(0), NULL_KIND_DEFAULT_SRV);
        heap.made.set(0, dead);
        heap.unmake_neutral(0);
        assert_eq!(kind(0), NULL_KIND_DEFAULT_SRV);
        let mut batch = TableBatch::default();
        heap.make_null_into(0, &mut batch);
        assert_eq!(kind(0), NULL_KIND_DEFAULT_SRV);
        heap.note_null_kind(0, NULL_KIND_BUF_SRV);
        assert_eq!(kind(0), NULL_KIND_BUF_SRV);
        // A real CBV, despite `made` staying 0: never a skippable kind.
        let Some(host) = host() else {
            return;
        };
        let (buffer, _) = host.upload_buffer(4096).expect("an upload buffer");
        // SAFETY: a live upload buffer.
        heap.constant_at(0, &buffer, unsafe { buffer.GetGPUVirtualAddress() }, 256);
        assert_eq!(kind(0), NULL_KIND_OTHER);
        // Past the books: nothing, not a panic.
        heap.note_null_kind(u32::MAX, NULL_KIND_CBV);
        let Some(samplers) = HostHeap::new(true, 4) else {
            return;
        };
        assert!(samplers.null_kind.is_empty());
        samplers.note_null_kind(0, NULL_KIND_CBV);
    }

    /// A6.1 end to end: a repeated buffer-view write into a title slot skips
    /// the second `null_for` (and its staging copy); a write of another kind
    /// makes the null again and is then skipped itself.
    #[test]
    fn mirror_skips_repeated_buffer_nulls_until_the_kind_changes() {
        let Some(heap) = HostHeap::new(false, 8) else {
            return; // no host GPU
        };
        let kind = |i: u32| heap.null_kind[i as usize].load(std::sync::atomic::Ordering::Relaxed);
        let skipped = || NULL_MIRROR_SKIPPED.load(std::sync::atomic::Ordering::Relaxed);
        // A buffer SRV placed in memory (resource[0] == 1): no host object,
        // so the slot is left for later and made null on every write.
        let buf_res = [1u32, 0, 0, 0, 64, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let srv_mem = [0u64; 4];
        let srv_handle = srv_mem.as_ptr() as u64;
        super::super::create_placed_srv(std::ptr::null(), &buf_res, &[0; 16], srv_handle);
        let before = skipped();
        assert!(heap.mirror(0, srv_handle, false).is_some());
        assert_eq!(kind(0), NULL_KIND_BUF_SRV);
        assert!(heap.mirror(0, srv_handle, false).is_some());
        assert_eq!(kind(0), NULL_KIND_BUF_SRV);
        if view_mirror() {
            assert!(skipped() > before, "the repeated write was not skipped");
        } else {
            assert_eq!(skipped(), before, "flag off: nothing is ever skipped");
        }
        // A buffer UAV of the same memory: another kind, made again.
        let mut uav_desc = [0u32; 16];
        uav_desc[1] = 1;
        let uav_mem = [0u64; 4];
        let uav_handle = uav_mem.as_ptr() as u64;
        super::super::create_placed_uav(std::ptr::null(), &buf_res, &uav_desc, uav_handle);
        let mid = skipped();
        assert!(heap.mirror(0, uav_handle, false).is_some());
        assert_eq!(kind(0), NULL_KIND_BUF_UAV);
        assert_eq!(skipped(), mid, "a new kind is never skipped");
        assert!(heap.mirror(0, uav_handle, false).is_some());
        assert_eq!(kind(0), NULL_KIND_BUF_UAV);
        if view_mirror() {
            assert!(skipped() > mid, "the repeated UAV write was not skipped");
        }
        // SAFETY: a plain device query.
        assert!(unsafe { host().unwrap().device.GetDeviceRemovedReason() }.is_ok());
    }

    /// A6.1: kind notes are atomic under contention — readers only ever see
    /// a whole kind, and the last writer's value stands.
    #[test]
    fn null_kind_notes_are_atomic_under_contention() {
        let Some(heap) = HostHeap::new(false, 8) else {
            return; // no host GPU
        };
        let h = &heap;
        h.note_null_kind(0, NULL_KIND_CBV);
        std::thread::scope(|scope| {
            for t in 0..8u8 {
                scope.spawn(move || {
                    for i in 0..2000u32 {
                        let kind = if (i + u32::from(t)) % 2 == 0 { NULL_KIND_CBV } else { NULL_KIND_BUF_SRV };
                        h.note_null_kind(0, kind);
                    }
                });
            }
            scope.spawn(move || {
                for _ in 0..2000 {
                    let seen = h.null_kind[0].load(std::sync::atomic::Ordering::Relaxed);
                    assert!(seen == NULL_KIND_CBV || seen == NULL_KIND_BUF_SRV, "torn kind {seen}");
                }
            });
        });
        let last = heap.null_kind[0].load(std::sync::atomic::Ordering::Relaxed);
        assert!(last == NULL_KIND_CBV || last == NULL_KIND_BUF_SRV);
    }
}
