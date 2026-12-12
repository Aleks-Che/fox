//! Textures shaders write that the title's own code then reads on the CPU,
//! and the persistently mapped pool of `D3D12_HEAP_TYPE_READBACK` buffers
//! shared with `VICTORY_READ_BACK`.
//!
//! On the console the CPU and the GPU share memory, so what a compute pass
//! stores into a texture is in title memory for the CPU to read. Here it stays
//! in the texture's host copy. The title's ocean is one: its wave passes write
//! a 256x256 height map (R32_FLOAT) and a displacement map (R32G32_FLOAT), and
//! its CPU code samples both, which is what boats float on; it read memory
//! nothing had written (run rw1, `VICTORY_READ_WATCH=1`: about 30 places in
//! the title read those two kinds), and boats sank.
//!
//! For textures of the kinds in `VICTORY_TEXTURE_BACK` (comma-separated
//! `<width>x<height>f<format>`; unset or `1`: the four water formats found by
//! the upstream trace; `0`: none), a list in which shaders write one copies it
//! into a read-back buffer of ours when it closes, and once the list has run
//! the texels are tiled into the texture's title memory in the console's
//! layout, as the console's GPU would have left them.
//!
//! shortcut: by kind, not by texture: textures of those kinds the title never
//! reads are copied back too (about a megabyte per such list). The copy shows
//! what the list's last write left; a title read in between sees the frame
//! before, as it would before the console's GPU has run.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};

use windows::Win32::Graphics::Direct3D12::*;

use crate::object::This;

/// Minimum bucket capacity for pooled read-back buffers.
const POOL_MIN: u64 = 4096;
/// Idle byte cap for pooled read-back buffers (64 MiB).
const POOL_CAP: u64 = 64 << 20;
/// Idle byte cap on systems with limited host RAM (32 MiB).
const POOL_CAP_LIMITED: u64 = 32 << 20;
/// Maximum retained capacity of a thread's tiling scratch buffer (4 MiB).
const TILED_CAP_MOST: usize = 4 << 20;

#[cfg(test)]
static TEST_POOL_OVERRIDE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Whether read-back buffers are pooled and kept persistently mapped
/// (`VICTORY_READBACK_POOL`, on by default; `0` disables pooling for A/B
/// benchmarking).
pub(crate) fn readback_pool() -> bool {
    #[cfg(test)]
    match TEST_POOL_OVERRIDE.load(Ordering::Relaxed) {
        1 => return false,
        2 => return true,
        _ => {}
    }
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_READBACK_POOL").is_none_or(|v| v != "0"))
}

/// Whether `VICTORY_READBACK_REGION` (pitched `CopyTextureRegion` readbacks
/// into title memory) is enabled (on by default; `0` disables).
#[allow(dead_code)]
pub(crate) fn readback_region() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_READBACK_REGION").is_none_or(|v| v != "0"))
}

fn allocator_trim_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_ALLOCATOR_TRIM").is_some_and(|v| v != "0"))
}

struct RawReadBack {
    buffer: ID3D12Resource,
    data: *mut u8,
    capacity: u64,
}

// SAFETY: `ID3D12Resource` is free-threaded COM, and `data` is the persistent
// CPU mapping of its `D3D12_HEAP_TYPE_READBACK` memory (`WRITE_BACK` coherent
// on x86-64). Only one `ReadBack` owns a `RawReadBack` at a time, and CPU reads
// happen after the GPU submission writing into it has signalled its fence.
unsafe impl Send for RawReadBack {}
// SAFETY: Shared references to `ReadBack` expose read-only access after fence
// completion and the free-threaded `ID3D12Resource`.
unsafe impl Sync for RawReadBack {}

impl Drop for RawReadBack {
    fn drop(&mut self) {
        // SAFETY: mapped once when created in `take_read_back`, never unmapped while pooled.
        unsafe { self.buffer.Unmap(0, None) };
    }
}

/// Idle persistently mapped read-back buffers, bucketed by power-of-two
/// capacity and ordered oldest-first so watermark trims evict untouched buffers.
struct ReadBackPool {
    kept: Vec<RawReadBack>,
    bytes: u64,
    low: u64,
}

impl ReadBackPool {
    const fn new() -> Self {
        Self { kept: Vec::new(), bytes: 0, low: 0 }
    }

    fn take(&mut self, capacity: u64) -> Option<RawReadBack> {
        let at = self.kept.iter().rposition(|b| b.capacity == capacity)?;
        self.bytes -= capacity;
        self.low = self.low.min(self.bytes);
        Some(self.kept.remove(at))
    }

    fn give(&mut self, raw: RawReadBack, most: u64) -> Option<RawReadBack> {
        if self.bytes.saturating_add(raw.capacity) > most {
            return Some(raw);
        }
        self.bytes += raw.capacity;
        self.kept.push(raw);
        None
    }

    fn trim_window(&mut self) -> Vec<RawReadBack> {
        let mut out = Vec::new();
        let mut left = self.low;
        while let Some(at) = self.kept.iter().position(|b| b.capacity <= left) {
            let raw = self.kept.remove(at);
            left -= raw.capacity;
            self.bytes -= raw.capacity;
            out.push(raw);
        }
        self.low = self.bytes;
        out
    }

    fn clear(&mut self) -> Vec<RawReadBack> {
        self.bytes = 0;
        self.low = 0;
        std::mem::take(&mut self.kept)
    }
}

static READBACK_POOL: Mutex<ReadBackPool> = Mutex::new(ReadBackPool::new());
static POOL_HITS: AtomicU64 = AtomicU64::new(0);
static POOL_MADE: AtomicU64 = AtomicU64::new(0);

/// Bytes currently held idle in [`READBACK_POOL`].
pub(crate) fn pool_bytes() -> u64 {
    READBACK_POOL.lock().unwrap_or_else(|e| e.into_inner()).bytes
}

fn bucket_capacity(size: u64) -> Option<u64> {
    size.max(POOL_MIN).checked_next_power_of_two()
}

fn pool_cap(pooled: bool, pressured: bool, limited_ram: bool) -> u64 {
    if !pooled || pressured {
        0
    } else if limited_ram {
        POOL_CAP_LIMITED
    } else {
        POOL_CAP
    }
}

/// A persistently mapped `D3D12_HEAP_TYPE_READBACK` buffer.
///
/// Recycled straight to [`READBACK_POOL`] in `HostList::reset()` once the
/// submission's fence has completed; if dropped directly (such as on an
/// aborted or unreset list), retired through `crate::host::retire` so an
/// in-flight GPU copy can never race with subsequent pool reuse or release.
pub(crate) struct ReadBack(Option<RawReadBack>);

struct RetiredReadBack(Option<RawReadBack>);

impl Drop for RetiredReadBack {
    fn drop(&mut self) {
        if let Some(raw) = self.0.take() {
            give_read_back(raw);
        }
    }
}

impl ReadBack {
    pub(crate) fn resource(&self) -> &ID3D12Resource {
        &self.0.as_ref().expect("live ReadBack").buffer
    }

    pub(crate) fn data(&self) -> *const u8 {
        self.0.as_ref().expect("live ReadBack").data.cast_const()
    }

    pub(crate) fn capacity(&self) -> u64 {
        self.0.as_ref().expect("live ReadBack").capacity
    }

    /// Returns this buffer directly to the pool. Call ONLY after every GPU
    /// command list that recorded a copy into it has finished executing (or if
    /// no command list naming it was ever submitted).
    #[allow(dead_code)]
    pub(crate) fn recycle(mut self) {
        if let Some(raw) = self.0.take() {
            give_read_back(raw);
        }
    }
}

impl Drop for ReadBack {
    fn drop(&mut self) {
        if let Some(raw) = self.0.take() {
            crate::host::retire(RetiredReadBack(Some(raw)));
        }
    }
}

pub(crate) fn take_read_back(host: &crate::host::Host, size: u64) -> Option<ReadBack> {
    let pooled = readback_pool();
    let capacity = if pooled { bucket_capacity(size)? } else { size.max(1) };
    if pooled
        && !crate::residency::critical_commit()
        && let Some(raw) = READBACK_POOL.lock().unwrap_or_else(|e| e.into_inner()).take(capacity)
    {
        POOL_HITS.fetch_add(1, Ordering::Relaxed);
        return Some(ReadBack(Some(raw)));
    }
    let buffer = host.read_back_buffer(capacity)?;
    let mut data = std::ptr::null_mut();
    // SAFETY: a fresh `D3D12_HEAP_TYPE_READBACK` buffer of `capacity` bytes,
    // mapped once for its lifetime.
    if unsafe { buffer.Map(0, None, Some(&mut data)) }.is_err() || data.is_null() {
        tracing::warn!(capacity, "a read-back buffer could not be mapped");
        return None;
    }
    POOL_MADE.fetch_add(1, Ordering::Relaxed);
    Some(ReadBack(Some(RawReadBack { buffer, data: data.cast(), capacity })))
}

fn give_read_back(raw: RawReadBack) {
    let most = pool_cap(
        readback_pool(),
        crate::residency::critical_commit(),
        crate::residency::limited_host_ram(),
    );
    let mut freed = Vec::new();
    if let Some(rejected) = READBACK_POOL.lock().unwrap_or_else(|e| e.into_inner()).give(raw, most) {
        freed.push(rejected);
    }
    if allocator_trim_enabled() {
        static LAST: AtomicU64 = AtomicU64::new(0);
        let now = crate::host::now_ms();
        let last = LAST.load(Ordering::Relaxed);
        if now >= last + 10_000 && LAST.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
            freed.extend(READBACK_POOL.lock().unwrap_or_else(|e| e.into_inner()).trim_window());
        }
    }
    // Dropped outside the pool lock (`D3DKMTDestroyAllocation2`).
    drop(freed);
}

/// Frees all idle read-back buffers when host memory is pressured.
#[allow(dead_code)]
pub(crate) fn trim_read_backs() {
    let freed = READBACK_POOL.lock().unwrap_or_else(|e| e.into_inner()).clear();
    drop(freed);
}

/// 1 Hz sweep trim of idle read-back buffers under host memory pressure:
/// trims only the unborrowed low-water surplus across the 1-second sweep
/// window unless commit is critical, so active per-frame read-back buffers
/// are not destroyed and recreated every second.
#[allow(dead_code)]
pub(crate) fn sweep_read_backs() {
    if crate::residency::critical_commit() {
        trim_read_backs();
    } else {
        let freed = READBACK_POOL.lock().unwrap_or_else(|e| e.into_inner()).trim_window();
        drop(freed);
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_KINDS: std::cell::Cell<Option<&'static [(u64, u32, u32)]>> =
        const { std::cell::Cell::new(None) };
}

/// The kinds copied back: (width, height, format).
fn kinds() -> &'static [(u64, u32, u32)] {
    #[cfg(test)]
    if let Some(kinds) = TEST_KINDS.get() {
        return kinds;
    }
    static KINDS: OnceLock<Vec<(u64, u32, u32)>> = OnceLock::new();
    KINDS.get_or_init(|| {
        const DEFAULT: &str = "256x256f41,256x256f16,64x64f16,128x128f36";
        let list = match std::env::var("VICTORY_TEXTURE_BACK").as_deref() {
            Ok("1") | Err(_) => DEFAULT.to_owned(),
            Ok(spec) => spec.to_owned(),
        };
        let kinds: Vec<(u64, u32, u32)> = list
            .split(',')
            .filter_map(|k| {
                let (size, format) = k.trim().split_once('f')?;
                let (w, h) = size.split_once('x')?;
                Some((w.parse().ok()?, h.parse().ok()?, format.parse().ok()?))
            })
            .collect();
        if !kinds.is_empty() {
            tracing::info!(?kinds, "textures of these kinds that shaders write are copied back into title memory (VICTORY_TEXTURE_BACK)");
        }
        kinds
    })
}

/// Whether title texture `resource` is of a kind copied back.
pub(crate) fn wanted(resource: This) -> bool {
    let kinds = kinds();
    !kinds.is_empty()
        && crate::resource::texture_kind(resource).is_some_and(|k| kinds.contains(&k))
}

/// An outstanding write to a specific allocation. Mapping and resource
/// changes invalidate only the writes that could touch the replaced memory.
struct Ticket {
    owner: usize,
    at: usize,
    end: usize,
    valid: AtomicBool,
    /// Held while a copy of it lands ([`land`]); an invalidation waits for
    /// it, so that nothing lands in memory after it was found changed.
    busy: Mutex<()>,
}

/// Whether landing copies back takes one lock per texture and lands only
/// the latest copy of each texture of a list (`VICTORY_READBACK_LATEST`, on
/// unless `=0`: every copy, under the one lock of all textures, as before).
/// After VIctory-xmem 9f573f8e (lobomfz, GPL-3.0-or-later, as this).
fn latest_only() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_READBACK_LATEST").is_none_or(|v| v != "0"))
}

static TICKETS: Mutex<Vec<Weak<Ticket>>> = Mutex::new(Vec::new());
static TRACKING: AtomicBool = AtomicBool::new(false);

fn track(owner: usize, at: usize, end: usize) -> Arc<Ticket> {
    let ticket = Arc::new(Ticket { owner, at, end, valid: AtomicBool::new(true), busy: Mutex::new(()) });
    let mut tickets = TICKETS.lock().unwrap_or_else(|e| e.into_inner());
    tickets.retain(|weak| weak.strong_count() != 0);
    tickets.push(Arc::downgrade(&ticket));
    TRACKING.store(true, Ordering::Relaxed);
    ticket
}

fn invalidate(matches: impl Fn(&Ticket) -> bool) {
    if !TRACKING.load(Ordering::Relaxed) {
        return;
    }
    let mut hit = Vec::new();
    TICKETS.lock().unwrap_or_else(|e| e.into_inner()).retain(|weak| {
        let Some(ticket) = weak.upgrade() else { return false };
        if matches(&ticket) {
            ticket.valid.store(false, Ordering::Release);
            hit.push(ticket);
        }
        true
    });
    // A copy of one of them landing now finishes before this returns: what
    // changes that memory next does not have it written over afterwards.
    for ticket in hit {
        drop(ticket.busy.lock().unwrap_or_else(|e| e.into_inner()));
    }
}

pub(crate) fn released(owner: usize) {
    invalidate(|ticket| ticket.owner == owner);
}

pub(crate) fn replaced(at: usize) {
    invalidate(|ticket| ticket.at == at);
}

pub(crate) fn remapped(at: usize, len: usize) {
    let end = at.saturating_add(len);
    invalidate(|ticket| at < ticket.end && ticket.at < end);
}

pub(crate) struct Target {
    pub(crate) copy: Arc<crate::resource::HostTexture>,
    layout: victory_formats::texture::Layout,
    ticket: Arc<Ticket>,
}

impl Target {
    pub(crate) fn new(resource: This) -> Option<Self> {
        // Keep the host copy independently of the title's resource lifetime.
        let copy = crate::resource::host_copy(resource)?;
        let _mapping = crate::watch::title_memory_reading();
        let (layout, at, size) = crate::resource::title_texture(resource)?;
        let end = at.checked_add(size).filter(|&end| at != 0 && end > at)?;
        let ticket = track(resource as usize, at, end);
        Some(Self { copy, layout, ticket })
    }

    pub(crate) fn owner(&self) -> usize { self.ticket.owner }

    /// Whether the ticket is still valid: the texture's memory has not been
    /// reused or remapped since it was registered. A stale target is
    /// re-registered so the read-back tracks the memory the texture is in
    /// now, not where it was when it was last written.
    pub(crate) fn fresh(&self) -> bool { self.ticket.valid.load(Ordering::Acquire) }

    #[allow(dead_code)]
    pub(crate) fn can_land(&self) -> bool {
        if self.layout.addressable() {
            return true;
        }
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!(
            width = self.layout.desc.width,
            height = self.layout.desc.height,
            swizzle = self.layout.desc.swizzle.0,
            samples = self.layout.desc.samples,
            block_aligned = self.ticket.at.is_multiple_of(self.layout.alignment as usize),
            "texture readback skipped: tiling this console layout is unsupported"
        ));
        false
    }
}

type FootprintKey = (i32, u64, u32, u16, u16, i32);

struct Footprints {
    subresources: Vec<(D3D12_PLACED_SUBRESOURCE_FOOTPRINT, u32)>,
    mips: u32,
    total: u64,
}

fn footprint_key(desc: &D3D12_RESOURCE_DESC) -> FootprintKey {
    (
        desc.Dimension.0,
        desc.Width,
        desc.Height,
        desc.DepthOrArraySize,
        desc.MipLevels,
        desc.Format.0,
    )
}

fn subresource_count(desc: &D3D12_RESOURCE_DESC) -> u32 {
    let mips = u32::from(desc.MipLevels.max(1));
    if desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D {
        mips
    } else {
        mips * u32::from(desc.DepthOrArraySize.max(1))
    }
}

fn footprints_cache() -> &'static RwLock<HashMap<FootprintKey, Arc<Footprints>>> {
    static CACHE: OnceLock<RwLock<HashMap<FootprintKey, Arc<Footprints>>>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn footprints_of(device: &ID3D12Device, desc: &D3D12_RESOURCE_DESC) -> Option<Arc<Footprints>> {
    let key = footprint_key(desc);
    if let Some(found) = footprints_cache().read().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return Some(found.clone());
    }
    let mips = u32::from(desc.MipLevels.max(1));
    let count = subresource_count(desc);
    let n = count as usize;
    let mut footprints = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); n];
    let mut rows = vec![0u32; n];
    let mut total = 0u64;
    // SAFETY: out arrays of `n` entries.
    unsafe {
        device.GetCopyableFootprints(
            desc,
            0,
            count,
            0,
            Some(footprints.as_mut_ptr()),
            Some(rows.as_mut_ptr()),
            None,
            Some(&mut total),
        );
    }
    // The last footprint's advertised extent can omit row-end padding.
    // The tiler reads a pitched slice, so the mapped buffer must include it.
    let mut subresources = Vec::with_capacity(n);
    for (footprint, row_count) in footprints.into_iter().zip(rows) {
        let format = footprint.Footprint;
        let pitched = u64::from(format.RowPitch)
            .checked_mul(u64::from(row_count))?
            .checked_mul(u64::from(format.Depth))?;
        total = total.max(footprint.Offset.checked_add(pitched)?);
        subresources.push((footprint, row_count));
    }
    let built = Arc::new(Footprints { subresources, mips, total });
    let mut cache = footprints_cache().write().unwrap_or_else(|e| e.into_inner());
    Some(cache.entry(key).or_insert_with(|| built).clone())
}

enum BackBuffer {
    Pooled(ReadBack),
    #[cfg(test)]
    Lease(crate::host::TextureReadback),
}

/// The readback resources and the allocation the pixels belong to.
pub(crate) struct Back {
    buffer: BackBuffer,
    footprints: Arc<Footprints>,
    layout: victory_formats::texture::Layout,
    ticket: Arc<Ticket>,
}

impl Back {
    pub(crate) fn range(&self) -> (usize, usize) {
        (self.ticket.at, self.ticket.end)
    }

    #[allow(dead_code)]
    pub(crate) fn recycle(self) {
        match self.buffer {
            BackBuffer::Pooled(rb) => rb.recycle(),
            #[cfg(test)]
            BackBuffer::Lease(_) => {}
        }
    }
}

fn record_texture(
    host: &crate::host::Host,
    list: &ID3D12GraphicsCommandList,
    texture: &ID3D12Resource,
    layout: victory_formats::texture::Layout,
    ticket: Arc<Ticket>,
) -> Option<Back> {
    // SAFETY: a live texture kept through the command list's state tracking.
    let desc = unsafe { texture.GetDesc() };
    let footprints = footprints_of(&host.device, &desc)?;
    let buffer = take_read_back(host, footprints.total)?;
    let raw_dst = buffer.resource();
    for (i, (footprint, _)) in footprints.subresources.iter().enumerate() {
        let to = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: a borrowed pointer the location never releases.
            pResource: unsafe { std::mem::transmute_copy(raw_dst) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: *footprint },
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: as above.
            pResource: unsafe { std::mem::transmute_copy(texture) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: i as u32 },
        };
        // SAFETY: an open list; the texture is in the copy-source state.
        unsafe { list.CopyTextureRegion(&to, 0, 0, 0, &from, None) };
    }
    Some(Back { buffer: BackBuffer::Pooled(buffer), footprints, layout, ticket })
}

/// Records a host copy from a texture already in COPY_SOURCE.
pub(crate) fn record(list: &ID3D12GraphicsCommandList, target: Target) -> Option<Back> {
    if !target.ticket.valid.load(Ordering::Acquire) {
        return None;
    }
    let host = crate::host::host()?;
    record_texture(host, list, &target.copy.texture, target.layout, target.ticket)
}

std::thread_local! {
    static TILED: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

fn with_tiled_scratch<R>(size: usize, f: impl FnOnce(&mut [u8]) -> R) -> R {
    TILED.with(|cell| {
        if let Ok(mut scratch) = cell.try_borrow_mut() {
            if scratch.len() < size {
                scratch.resize(size, 0);
            }
            let out = f(&mut scratch[..size]);
            if scratch.capacity() > TILED_CAP_MOST {
                *scratch = Vec::new();
            }
            out
        } else {
            let mut fallback = vec![0u8; size];
            f(&mut fallback)
        }
    })
}

const PAGE_BYTES: usize = 4096;

/// `VICTORY_TEXBACK_FULL_OVERWRITE=1` skips the old title bytes only when
/// a single addressable subresource covers the whole allocation.
fn skip_old_pixels() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_TEXBACK_FULL_OVERWRITE"))
}

fn full_overwrite(layout: &victory_formats::texture::Layout, subresources: usize, size: usize) -> bool {
    use victory_formats::texture::{Dimension, Swizzle};

    let [mip] = layout.mips.as_slice() else { return false };
    let pixels = u64::from(mip.width) * u64::from(mip.height);
    subresources == 1
        && layout.desc.dimension == Dimension::Tex2d
        && matches!(layout.desc.swizzle, Swizzle::LINEAR | Swizzle::SW_4KB_S)
        && layout.addressable()
        && layout.desc.samples == 1
        && layout.slices == 1
        && mip.depth == 1
        && pixels.checked_mul(u64::from(layout.desc.element_bytes)) == Some(size as u64)
        && layout.size == size as u64
}

/// Under the mapping guard, use the existing full read for partial layouts
/// and software views. A full native overwrite only needs one safe read
/// per page to retain the previous mapping check.
fn read_previous(at: usize, tiled: &mut [u8], overwrite: bool) -> Option<usize> {
    let size = tiled.len();
    if !overwrite || size == 0 || !crate::safecopy::on() || !crate::watch::soft_runs(at, size).is_empty() {
        return crate::host::read_into(at as *const u8, tiled).then_some(0);
    }
    let end = at.checked_add(size)?;
    if crate::watch::soft().is_none() {
        crate::watch::materialize(at, size);
    }
    let pages = at / PAGE_BYTES..=(end - 1) / PAGE_BYTES;
    let probes = pages.end() - pages.start() + 1;
    let mut byte = 0u8;
    let readable = pages.into_iter().all(|page| {
        let src = (page * PAGE_BYTES).max(at) as *const u8;
        // SAFETY: byte is writable and safecopy handles unreadable title pages.
        unsafe { crate::safecopy::copy(&mut byte, src, 1) }
    });
    readable.then_some(size - probes)
}

static OLD_BYTES_SAVED: AtomicU64 = AtomicU64::new(0);

/// Once a list has run: its copies back land, the latest of each texture
/// alone ([`latest_only`]; an earlier one would only be written over).
#[allow(dead_code)]
pub(crate) fn land_all(backs: &[Back]) {
    static SKIPPED: AtomicU64 = AtomicU64::new(0);
    if !latest_only() {
        for back in backs {
            land(back);
        }
        return;
    }
    for (i, back) in backs.iter().enumerate() {
        let key = (back.ticket.owner, back.ticket.at, back.ticket.end);
        if backs[i + 1..].iter().any(|later| (later.ticket.owner, later.ticket.at, later.ticket.end) == key) {
            let n = SKIPPED.fetch_add(1, Ordering::Relaxed) + 1;
            if n == 1 || n.is_power_of_two() {
                tracing::info!(skipped = n, "texture readbacks left out for a later copy of the same texture in the list (VICTORY_READBACK_LATEST)");
            }
            continue;
        }
        land(back);
    }
}

/// Once the list has run, tile its texels back into the same title allocation.
pub(crate) fn land(back: &Back) {
    static COPIED: AtomicU64 = AtomicU64::new(0);
    static STALE: AtomicU64 = AtomicU64::new(0);
    let _mapping = crate::watch::title_memory_reading();
    // This texture's lock alone (`latest_only`), or the lock of all, as before.
    let (_one, _all) = if latest_only() {
        (Some(back.ticket.busy.lock().unwrap_or_else(|e| e.into_inner())), None)
    } else {
        (None, Some(TICKETS.lock().unwrap_or_else(|e| e.into_inner())))
    };
    if !back.ticket.valid.load(Ordering::Acquire) {
        let skipped = STALE.fetch_add(1, Ordering::Relaxed) + 1;
        if skipped.is_power_of_two() {
            tracing::info!(skipped, "skipping texture readbacks whose title allocation changed");
        }
        return;
    }
    let (at, end) = back.range();
    let size = end - at;
    let compare = same();
    let overwrite = !compare && skip_old_pixels() && full_overwrite(&back.layout, back.footprints.subresources.len(), size);
    let landed = with_tiled_scratch(size, |tiled| {
        // Keep bytes outside the copied subresource or needed for comparison.
        let Some(saved) = read_previous(at, tiled, overwrite) else { return false };
        let title = compare.then(|| tiled.to_vec());
        let ok = match &back.buffer {
            BackBuffer::Pooled(rb) => {
                tile_from_ptr(rb.data(), rb.capacity() as usize, &back.footprints, &back.layout, tiled)
            }
            #[cfg(test)]
            BackBuffer::Lease(lease) => {
                let resource = lease.resource();
                let mut mapped = std::ptr::null_mut();
                // SAFETY: our read-back buffer, written by the list that has run.
                if unsafe { resource.Map(0, None, Some(&mut mapped)) }.is_err() {
                    return false;
                }
                if mapped.is_null() {
                    // SAFETY: Map succeeded, even though it supplied no pointer.
                    unsafe { resource.Unmap(0, None) };
                    return false;
                }
                let ok = tile_from_ptr(mapped.cast_const().cast(), back.footprints.total as usize, &back.footprints, &back.layout, tiled);
                // SAFETY: mapped above.
                unsafe { resource.Unmap(0, None) };
                ok
            }
        };
        if !ok {
            return false;
        }
        // With `same`: only from the first to the last byte that differs from
        // title memory, and nothing when none does.
        let (from, to) = match &title {
            Some(title) => match tiled.iter().zip(title).position(|(a, b)| a != b) {
                Some(first) => (first, size - tiled.iter().zip(title).rev().position(|(a, b)| a != b).unwrap_or(0)),
                None => (0, 0),
            },
            None => (0, size),
        };
        if to > from {
            crate::host::copy_mapped((at + from) as *mut u8, tiled[from..].as_ptr(), to - from, true);
        }
        if saved != 0 {
            OLD_BYTES_SAVED.fetch_add(saved as u64, Ordering::Relaxed);
        }
        PUT.fetch_add((to - from) as u64, Ordering::Relaxed);
        if to == from {
            SAME.fetch_add(1, Ordering::Relaxed);
        }
        true
    });
    if !landed {
        return;
    }
    let copied = COPIED.fetch_add(1, Ordering::Relaxed) + 1;
    if copied == 1 || copied.is_multiple_of(128) {
        if compare {
            let (put, unchanged) = (PUT.load(Ordering::Relaxed), SAME.load(Ordering::Relaxed));
            tracing::info!(copied, bytes = size, unchanged, put_mb = put as f64 / 1e6, "texture readback landed (VICTORY_TEXBACK_SAME=1)");
        } else if skip_old_pixels() {
            let old_bytes_saved = OLD_BYTES_SAVED.load(Ordering::Relaxed);
            tracing::info!(copied, bytes = size, old_bytes_saved, "texture readback landed");
        } else {
            tracing::info!(copied, bytes = size, "texture readback landed");
        }
    }
}

fn tile_from_ptr(
    data: *const u8,
    capacity: usize,
    footprints: &Footprints,
    layout: &victory_formats::texture::Layout,
    tiled: &mut [u8],
) -> bool {
    for (i, (footprint, rows)) in footprints.subresources.iter().enumerate() {
        let mips = footprints.mips;
        let (mip, slice) = (i as u32 % mips, i as u32 / mips);
        let f = footprint.Footprint;
        let pitch = f.RowPitch as usize;
        let len = pitch * (*rows as usize) * (f.Depth as usize);
        let offset = footprint.Offset as usize;
        if offset.saturating_add(len) > capacity {
            return false;
        }
        // SAFETY: mapped `D3D12_HEAP_TYPE_READBACK` buffer of at least `capacity`
        // bytes, written by the GPU list whose fence has completed.
        let linear = unsafe { std::slice::from_raw_parts(data.add(offset), len) };
        if let Err(e) = layout.tile(tiled, mip, slice, linear, pitch, pitch * (*rows as usize)) {
            // Counted, not said once: a texture that never lands is one the
            // title's CPU keeps reading stale, after every list that writes it.
            static UNTILED: AtomicU64 = AtomicU64::new(0);
            let failed = UNTILED.fetch_add(1, Ordering::Relaxed) + 1;
            if failed.is_power_of_two() {
                let d = &layout.desc;
                tracing::warn!(
                    ?e,
                    failed,
                    mip,
                    slice,
                    swizzle = d.swizzle.0,
                    width = d.width,
                    height = d.height,
                    element_bytes = d.element_bytes,
                    "a texture copied back could not be tiled; title memory keeps what it had"
                );
            }
            return false;
        }
    }
    true
}

/// Bytes put into title memory, and landings that put none.
static PUT: AtomicU64 = AtomicU64::new(0);
static SAME: AtomicU64 = AtomicU64::new(0);

/// Whether a landing puts only the bytes that differ from title memory
/// (`VICTORY_TEXBACK_SAME=1`; off by default). Each landing is tiled and
/// written before the title is told its submission ran.
fn same() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_TEXBACK_SAME"))
}

/// Register the initialized upload row copied by the host's test list as a
/// linear 1×1 readback, so it goes through the real landing/reset path.
#[cfg(test)]
pub(crate) fn buffer_back_for_test(buffer: crate::host::TextureReadback, dst: &mut [u8; 256]) -> Back {
    use victory_formats::texture::{Desc, Dimension, Layout, Swizzle};
    let layout = Layout::new(&Desc {
        dimension: Dimension::Tex2d,
        width: 1,
        height: 1,
        depth: 1,
        mips: 1,
        element_bytes: 4,
        block: 1,
        samples: 1,
        swizzle: Swizzle::LINEAR,
    }).unwrap();
    assert_eq!(layout.size, dst.len() as u64);
    let at = dst.as_mut_ptr() as usize;
    let footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
        Offset: 0,
        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_UINT,
            Width: 1,
            Height: 1,
            Depth: 1,
            RowPitch: 256,
        },
    };
    Back {
        buffer: BackBuffer::Lease(buffer),
        footprints: Arc::new(Footprints { subresources: vec![(footprint, 1)], mips: 1, total: 256 }),
        layout,
        ticket: track(at, at, at + dst.len()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_readbacks_for_changed_allocations_are_invalidated() {
        let first = track(91, 0x1000, 0x2000);
        let next = track(92, 0x2000, 0x3000);
        let far = track(93, 0x4000, 0x5000);

        remapped(0x0f00, 0x200);
        assert!(!first.valid.load(Ordering::Acquire));
        assert!(next.valid.load(Ordering::Acquire));
        replaced(0x2000);
        assert!(!next.valid.load(Ordering::Acquire));
        assert!(far.valid.load(Ordering::Acquire));

        released(93);
        assert!(!far.valid.load(Ordering::Acquire));
        assert!(track(94, 0x2000, 0x3000).valid.load(Ordering::Acquire));
    }

    #[test]
    fn full_overwrite_checks_complete_single_subresource_layouts() {
        use victory_formats::texture::{Desc, Dimension, Layout, Swizzle};
        let layout = Layout::new(&Desc {
            dimension: Dimension::Tex2d,
            width: 256,
            height: 256,
            depth: 1,
            mips: 1,
            element_bytes: 8,
            block: 1,
            samples: 1,
            swizzle: Swizzle::SW_4KB_S,
        })
        .unwrap();
        assert!(full_overwrite(&layout, 1, layout.size as usize));
        assert!(!full_overwrite(&layout, 2, layout.size as usize));
        assert!(!full_overwrite(&layout, 1, layout.size as usize + 64));
    }

    #[test]
    fn bucket_capacity_rounds_up_to_power_of_two_and_respects_floor() {
        assert_eq!(bucket_capacity(0), Some(POOL_MIN));
        assert_eq!(bucket_capacity(100), Some(POOL_MIN));
        assert_eq!(bucket_capacity(4096), Some(4096));
        assert_eq!(bucket_capacity(4097), Some(8192));
        assert_eq!(bucket_capacity(512 << 10), Some(512 << 10));
        assert_eq!(pool_cap(false, false, false), 0);
        assert_eq!(pool_cap(true, true, false), 0);
        assert_eq!(pool_cap(true, false, true), POOL_CAP_LIMITED);
        assert_eq!(pool_cap(true, false, false), POOL_CAP);
    }

    #[test]
    fn a_complete_readback_probes_each_native_page_and_refuses_holes() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE, VirtualAlloc, VirtualFree, VirtualProtect,
        };
        assert!(crate::safecopy::on());
        let len = 3 * PAGE_BYTES;
        // SAFETY: test allocation of three pages.
        let base = unsafe { VirtualAlloc(std::ptr::null(), len, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as usize;
        assert_ne!(base, 0);
        let mut tiled = vec![0u8; len];
        assert_eq!(read_previous(base, &mut tiled, true), Some(len - 3));
        let mut old = 0u32;
        // SAFETY: protecting the middle page of our test allocation.
        assert_ne!(unsafe { VirtualProtect((base + PAGE_BYTES) as *const _, PAGE_BYTES, PAGE_NOACCESS, &mut old) }, 0);
        assert_eq!(read_previous(base, &mut tiled, true), None);
        // SAFETY: freeing test allocation.
        assert_ne!(unsafe { VirtualFree(base as *mut _, 0, MEM_RELEASE) }, 0);
    }

    #[test]
    fn texture2d_array_and_texture3d_have_distinct_footprint_keys_and_subresource_counts() {
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};
        let base = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 64,
            Height: 64,
            DepthOrArraySize: 4,
            MipLevels: 2,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        let tex2d_array = base;
        let tex3d = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE3D,
            ..base
        };

        assert_ne!(footprint_key(&tex2d_array), footprint_key(&tex3d));
        assert_eq!(subresource_count(&tex2d_array), 8);
        assert_eq!(subresource_count(&tex3d), 2);

        if let Some(host) = crate::host::host() {
            let fp2d = footprints_of(&host.device, &tex2d_array).expect("2D array footprints");
            let fp3d = footprints_of(&host.device, &tex3d).expect("3D texture footprints");
            assert_eq!(fp2d.subresources.len(), 8);
            assert_eq!(fp2d.subresources[0].0.Footprint.Depth, 1);
            assert_eq!(fp3d.subresources.len(), 2);
            assert_eq!(fp3d.subresources[0].0.Footprint.Depth, 4);
            assert_eq!(fp3d.subresources[1].0.Footprint.Depth, 2);

            // Re-querying from the cache must keep both entries distinct.
            let fp2d_again = footprints_of(&host.device, &tex2d_array).expect("cached 2D array footprints");
            let fp3d_again = footprints_of(&host.device, &tex3d).expect("cached 3D footprints");
            assert_eq!(fp2d_again.subresources.len(), 8);
            assert_eq!(fp3d_again.subresources.len(), 2);
        }
    }
}
