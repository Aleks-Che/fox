//! Host DXR 1.1 ray-tracing acceleration structures (`VICTORY_HW_RT=1`, off by default).
//!
//! Adapted from LarpCity / VIctory (GPL-3.0, Darner / VIscosity / lobomfz).
//!
//! When `VICTORY_HW_RT=1` is enabled and the host GPU supports D3D12 Raytracing Tier 1.1+
//! (`D3D12_FEATURE_DATA_D3D12_OPTIONS5::RaytracingTier >= D3D12_RAYTRACING_TIER_1_1`),
//! [`crate::bvh`] intercepts `XboxBvhBuilder.dll` and routes structure calls here:
//!
//! - **prebuild** ([`prebuild`]): answers with `ID3D12Device5::GetRaytracingAccelerationStructurePrebuildInfo`
//!   after translating console-specific geometry formats (packed index format 53 -> `R16_UINT`,
//!   quantised vertex format 16 -> `R32G32B32_FLOAT` stride 12). Unsupported inputs return `[0; 3]`.
//! - **build** ([`built`], [`built_single`]): builds host BLAS/TLAS structures via
//!   `ID3D12GraphicsCommandList4::BuildRaytracingAccelerationStructure`, running precompiled
//!   compute passes first for packed indices ([`DECODE`]), quantised vertices ([`POSITIONS`]),
//!   and TLAS instance BLAS-address rewriting ([`INSTANCES`]). Emits `POSTBUILD_INFO_COMPACTED_SIZE`
//!   into a persistently mapped [`PostBuild`] buffer and defers compacted-size readbacks into
//!   title memory via `Written::Mapped` and [`size_copied`].
//! - **rehydrate** ([`rehydrated`], [`rehydrated_single`]): performs full host BLAS builds from
//!   the call's geometry descriptions into 256-byte-aligned [`Lease`] ranges of 4 MiB [`Slab`]
//!   buffers (`D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE`).
//! - **copy** ([`copied`]): performs host `CLONE` or `COMPACT` copies (`CopyRaytracingAccelerationStructure`)
//!   using the GPU-emitted compacted size when compacting.
//!
//! Storage works without title-specific memory detours: structures addressed by title virtual
//! addresses live in [`Slab`]/[`Lease`] buffers (reusing in-place leases when rebuilding and
//! evicting strictly overlapping arena entries when the title's allocator splits or coalesces
//! ranges). Optional [`Block`] allocation hooks ([`block`], [`freed`]) are also supported if a
//! caller detours title structure memory directly.
//!
//! Translated shaders with inline ray queries (`victory_shader::emit::sites`, `SLOT_RTAS = 245..=248`,
//! `SLOT_RT_COUNTS = 247`, `USER_RTAS = 0x10b..=0x10e`) bind host TLAS GPU virtual addresses
//! through [`structure`] (falling back to an empty TLAS when unbuilt) and diagnostic counters
//! through [`counters`].

#[cfg(feature = "diagnostics")]
use std::collections::HashMap;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ops::Bound::Excluded;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;

use crate::host::{Host, HostList, host, transition, uav_barrier, uav_barrier_all};

/// Wrapper allowing `ID3D12Resource` handles (which are free-threaded COM objects)
/// to move across thread boundaries inside `list::external` closures.
#[derive(Clone)]
struct SendResource(ID3D12Resource);

// SAFETY: D3D12 resources are free-threaded COM objects.
unsafe impl Send for SendResource {}
// SAFETY: as above.
unsafe impl Sync for SendResource {}

/// Host DXR 1.1 state initialized lazily on the first active builder call.
struct Ready {
    device: ID3D12Device5,
    decode: Pass,
    positions: Pass,
    instances: Pass,
    /// Prebuilt empty TLAS bound when a shader queries an unbuilt title view.
    empty: ID3D12Resource,
    empty_gpu: u64,
    /// Diagnostic counters (`RT_COUNTS` dwords), instance-miss dword at `RT_COUNTS`,
    /// and committed-hit samples from `SAMPLES_AT` (`SLOT_RT_COUNTS = u247`).
    counts: ID3D12Resource,
    counts_gpu: u64,
    #[cfg(feature = "diagnostics")]
    counts_data: usize,
}

// SAFETY: D3D12 objects are free-threaded; `counts_data` is a persistent mapping.
unsafe impl Send for Ready {}
// SAFETY: as above.
unsafe impl Sync for Ready {}

static READY: OnceLock<Option<Ready>> = OnceLock::new();

/// Whether host hardware ray tracing is enabled and hooked on this host.
pub(crate) fn active() -> bool {
    crate::bvh::active()
}

/// Whether the DXR 1.1 host runtime is active and ready (initializing lazily if active).
pub(crate) fn is_ready() -> bool {
    ready().is_some()
}

/// Initializes or fetches [`Ready`]. Returns `None` when `VICTORY_HW_RT` is off,
/// hooks are not installed, or the host GPU does not support DXR Tier 1.1+.
fn ready() -> Option<&'static Ready> {
    if !crate::bvh::active() {
        return None;
    }
    READY
        .get_or_init(|| {
            let r = make_ready();
            if r.is_none() {
                victory_shader::emit::set_host_hw_rt(false);
                tracing::warn!(
                    "host ray tracing: disabled (requires D3D12 Raytracing Tier 1.1+ and working helper passes); \
                     falling back to software BVH"
                );
            }
            r
        })
        .as_ref()
}

/// Fetches [`Ready`] if already initialized, without triggering lazy setup.
fn made() -> Option<&'static Ready> {
    READY.get().and_then(Option::as_ref)
}

/// Dwords of the [`victory_shader::emit::SLOT_RT_COUNTS`] buffer:
/// per-site counters (`RT_COUNTS`), 4 dwords including instance misses at `RT_COUNTS`,
/// and committed-hit samples (`SAMPLES`).
const COUNTS_DWORDS: u32 =
    victory_shader::emit::sites::SAMPLES_AT + victory_shader::emit::sites::SAMPLES;

fn make_ready() -> Option<Ready> {
    #[cfg(feature = "tracy")]
    let _zone = victory_tracy::zone!("ray tracing: set-up");
    let host = host()?;
    let tier = crate::host::raytracing_tier(&host.device).unwrap_or(0);
    TIER.store(tier as u64, Ordering::Relaxed);
    tracing::info!(
        tier = crate::host::tier_text(tier),
        "host ray tracing: querying device ray-tracing tier"
    );
    if !crate::host::raytracing_supported(Some(tier)) {
        tracing::warn!(
            tier = crate::host::tier_text(tier),
            "host ray tracing: needs D3D12 Raytracing Tier 1.1+ (inline RayQuery and Tier 1.1 vertex formats)"
        );
        return None;
    }
    let device = host.device.cast::<ID3D12Device5>().ok()?;
    let decode = pass(&host.device, "packed indices", DECODE)?;
    let positions = pass(&host.device, "quantised positions", POSITIONS)?;
    let instances = pass(&host.device, "instance rewrite", INSTANCES)?;
    let (counts, data) = host.shared_buffer(u64::from(COUNTS_DWORDS) * 4)?;
    crate::host::name(&counts, || "host ray tracing counts".into());
    // SAFETY: persistent mapping of `COUNTS_DWORDS * 4` bytes.
    unsafe { std::ptr::write_bytes(data, 0, COUNTS_DWORDS as usize * 4) };
    let empty = make_empty(host, &device)?;
    // SAFETY: live resources owned by `Ready` for the process lifetime.
    let empty_gpu = unsafe { empty.GetGPUVirtualAddress() };
    let counts_gpu = unsafe { counts.GetGPUVirtualAddress() };
    tracing::info!("host ray tracing: DXR tier 1.1+ runtime ready (VICTORY_HW_RT=1)");
    Some(Ready {
        device,
        decode,
        positions,
        instances,
        empty,
        empty_gpu,
        counts,
        counts_gpu,
        #[cfg(feature = "diagnostics")]
        counts_data: data as usize,
    })
}

/// Builds the empty TLAS once on a one-shot list so any shader querying an unbuilt
/// view always traces a valid D3D12 acceleration structure.
fn make_empty(host: &'static Host, device: &ID3D12Device5) -> Option<ID3D12Resource> {
    let inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
        Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL,
        DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
        ..Default::default()
    };
    let mut info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
    // SAFETY: plain empty TLAS inputs.
    unsafe { device.GetRaytracingAccelerationStructurePrebuildInfo(&inputs, &mut info) };
    let structure = buffer(
        info.ResultDataMaxSizeInBytes,
        D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE,
    )?;
    let scratch = buffer(
        info.ScratchDataSizeInBytes.max(256),
        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
    )?;
    crate::host::name(&structure, || "host ray tracing: empty top level".into());
    let list = host.new_list().ok()?;
    let l4 = list.list.cast::<ID3D12GraphicsCommandList4>().ok()?;
    // SAFETY: open host list and live buffers.
    unsafe {
        let desc = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
            DestAccelerationStructureData: structure.GetGPUVirtualAddress(),
            Inputs: inputs,
            SourceAccelerationStructureData: 0,
            ScratchAccelerationStructureData: scratch.GetGPUVirtualAddress(),
        };
        l4.BuildRaytracingAccelerationStructure(&desc, None);
    }
    list.keep(&scratch);
    list.close();
    host.execute(&[&list]);
    Some(structure)
}

/// Allocates a 256-byte-aligned device-local UAV buffer in `state`.
fn buffer(size: u64, state: D3D12_RESOURCE_STATES) -> Option<ID3D12Resource> {
    let made = host()?.rt_buffer(size, state);
    if made.is_none() {
        C[C_NO_MEMORY].fetch_add(1, Ordering::Relaxed);
    }
    made
}

// ---- free-list allocator for Slab ranges ----

/// Coalescing first-fit free list of byte ranges (offset -> length).
struct Runs(BTreeMap<u64, u64>);

impl Runs {
    fn new(len: u64) -> Self {
        Self(BTreeMap::from([(0, len)]))
    }

    fn take(&mut self, len: u64) -> Option<u64> {
        let (&at, &free) = self.0.iter().find(|e| *e.1 >= len)?;
        self.0.remove(&at);
        if free > len {
            self.0.insert(at + len, free - len);
        }
        Some(at)
    }

    fn give(&mut self, at: u64, len: u64) {
        let (mut from, mut n) = (at, len);
        if let Some((&before, &l)) = self.0.range(..at).next_back()
            && before + l == at
        {
            self.0.remove(&before);
            from = before;
            n += l;
        }
        if let Some(l) = self.0.remove(&(at + len)) {
            n += l;
        }
        self.0.insert(from, n);
    }
}

// ---- counts ----

static TIER: AtomicU64 = AtomicU64::new(0);

const C_BUILDS: usize = 0;
const C_UPDATES: usize = 1;
const C_REHYDRATES: usize = 2;
const C_COPIES: usize = 3;
const C_UPDATE_WITHOUT: usize = 4;
const C_TOPS: usize = 5;
const C_FREED: usize = 6;
const C_FREED_OTHER: usize = 7;
const C_COPY_WITHOUT: usize = 8;
const C_NO_MEMORY: usize = 9;
const C_NO_LIST: usize = 10;
const C_IN_PLACE: usize = 11;
const C_DECODED: usize = 12;
const C_POSITIONS: usize = 13;
const C_POSITION_VERTICES: usize = 14;
const C_CALL_BUILDS: usize = 15;
const C_CALL_REHYDRATES: usize = 16;
const C_CALL_COPIES: usize = 17;
const C_COMPACTED: usize = 18;
const C_COMPACTED_FROM: usize = 19;
const C_COMPACTED_TO: usize = 20;
const C_COMPACT_UNFLAGGED: usize = 21;
const C_COMPACT_UNREAD: usize = 22;
const C_COPY_OTHER_MODE: usize = 23;
const C_POST_ASKED: usize = 24;
const C_POST_GIVEN: usize = 25;
const C_POST_UNFLAGGED: usize = 26;
const C_POST_OTHER_TYPE: usize = 27;
const C_POST_NO_BUFFER: usize = 28;
const C_TRANSFORMS: usize = 29;
const C_PREBUILD_BOTTOM: usize = 30;
const C_PREBUILD_TOP: usize = 31;
const C_PREBUILD_CONSOLE: usize = 32;
const C_PREBUILD_STREAM: usize = 33;
const C_ENDED_WITH_MEMORY: usize = 34;
const C_REHYDRATE_OVER: usize = 35;
const C_OVERLAP_EVICTED: usize = 36;
const C_SLABS_MADE: usize = 37;
const C_SLABS_RELEASED: usize = 38;
const C_BLOCKS_MADE: usize = 39;
const C_BLOCKS_RELEASED: usize = 40;
const C_BLOCKS_TITLE: usize = 41;
const C_LARGER: usize = 42;
const C_UNPLACED: usize = 43;
const C_FREED_NEITHER: usize = 44;
const C_UPDATE_RESIZED: usize = 45;
const C_DECODES_KEPT: usize = 46;
const C_REFUSED: usize = 47;
const C_PREBUILD_ZERO: usize = C_REFUSED + Refusal::ALL.len();
static C: [AtomicU64; C_PREBUILD_ZERO + Refusal::ALL.len()] =
    [const { AtomicU64::new(0) }; C_PREBUILD_ZERO + Refusal::ALL.len()];

const P_BOUND_HOST: usize = 0;
const P_BOUND_EMPTY: usize = 1;
const P_DROPPED: usize = 2;
const P_WALKS_BOUND: usize = 3;
static P: [[AtomicU64; 4]; victory_shader::emit::sites::PROGRAMS] =
    [const { [const { AtomicU64::new(0) }; 4] }; victory_shader::emit::sites::PROGRAMS];

fn count_program(hash: &str, what: usize) {
    if let Some(k) = u64::from_str_radix(hash, 16)
        .ok()
        .and_then(victory_shader::emit::sites::program)
    {
        P[k][what].fetch_add(1, Ordering::Relaxed);
    }
}

static SCRATCH_MOST: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refusal {
    VertexFormat,
    IndexFormat,
    Alignment,
    NoCopy,
    Procedural,
    Layout,
    Unreadable,
    Header,
}

impl Refusal {
    const ALL: [Refusal; 8] = [
        Refusal::VertexFormat,
        Refusal::IndexFormat,
        Refusal::Alignment,
        Refusal::NoCopy,
        Refusal::Procedural,
        Refusal::Layout,
        Refusal::Unreadable,
        Refusal::Header,
    ];

    #[cfg(feature = "diagnostics")]
    fn name(self) -> &'static str {
        match self {
            Refusal::VertexFormat => "vertex format",
            Refusal::IndexFormat => "index format",
            Refusal::Alignment => "alignment",
            Refusal::NoCopy => "no host copy",
            Refusal::Procedural => "procedural",
            Refusal::Layout => "array of pointers",
            Refusal::Unreadable => "unreadable",
            Refusal::Header => "format 16 header",
        }
    }

    fn index(self) -> usize {
        Refusal::ALL.iter().position(|r| *r == self).unwrap_or(0)
    }

    fn count(self) {
        C[C_REFUSED + self.index()].fetch_add(1, Ordering::Relaxed);
    }

    fn zero(self) {
        C[C_PREBUILD_ZERO + self.index()].fetch_add(1, Ordering::Relaxed);
    }
}

// ---- structure map & lifetime ----

struct Structure {
    resource: ID3D12Resource,
    gpu: u64,
    size: u64,
    /// Extent reserved in title address space (`size` for arena builds/copies,
    /// `1` for rehydrates so densely packed dehydrated blobs do not evict neighbors).
    title_extent: u64,
    lease: Option<Arc<Lease>>,
    top: bool,
    updatable: bool,
    /// Host build flags (without `PERFORM_UPDATE`) used when this structure was built,
    /// checked before permitting an in-place `PERFORM_UPDATE` (#5464).
    build_flags: u32,
    /// Stable signature of the geometry/instance layout used when this structure was built,
    /// checked before permitting an in-place `PERFORM_UPDATE` (#5464).
    geom_sig: u64,
    holds: Option<Arc<Holds>>,
    compactable: bool,
    compacted: Option<(Arc<PostBuild>, u32)>,
    updated: Option<(Arc<PostBuild>, u32)>,
    /// A bottom level built with `ALLOW_UPDATE`: its packed index buffers as its
    /// full build decoded them, reused by `PERFORM_UPDATE` refits ([`Kept`]).
    indices: Option<Arc<Kept>>,
}

/// A bottom level's packed index buffers decoded at its full build and kept for
/// subsequent `PERFORM_UPDATE` refits (D3D12 updates only modify vertex
/// positions/transforms, not triangle index topology).
struct Kept {
    resource: ID3D12Resource,
    /// Each decoded geometry: `(geometry_idx, gpu_addr, triangles, corner_swap)`.
    at: Vec<(usize, u64, u32, bool)>,
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Kept {}
// SAFETY: as above.
unsafe impl Sync for Kept {}

impl Kept {
    fn takes(&self, decodes: &[(usize, (u64, u64), u32, bool, u32, u32)]) -> bool {
        same_decodes(&self.at, decodes)
    }
}

fn same_decodes(
    at: &[(usize, u64, u32, bool)],
    decodes: &[(usize, (u64, u64), u32, bool, u32, u32)],
) -> bool {
    at.len() == decodes.len()
        && at
            .iter()
            .zip(decodes)
            .all(|(k, d)| k.0 == d.0 && k.2 == d.2 && k.3 == d.3)
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Structure {}
// SAFETY: as above.
unsafe impl Sync for Structure {}

impl Structure {
    fn qword(slot: &(Arc<PostBuild>, u32)) -> u64 {
        // SAFETY: `PostBuild::data` maps at least `slot.1 + 1` qwords while `Arc<PostBuild>` lives.
        unsafe { std::ptr::read_volatile(slot.0.data.cast::<u64>().add(slot.1 as usize)) }
    }

    fn compacted_size(&self) -> Option<u64> {
        let n = [&self.updated, &self.compacted]
            .into_iter()
            .flatten()
            .map(Self::qword)
            .find(|&n| n != 0)?;
        (n <= self.size).then_some(n)
    }

    fn resized(&self) -> bool {
        let written = |slot: &Option<(Arc<PostBuild>, u32)>| {
            slot.as_ref().map(Self::qword).filter(|&n| n != 0)
        };
        matches!(
            (written(&self.updated), written(&self.compacted)),
            (Some(update), Some(build)) if update != build
        )
    }
}

/// Persistently mapped shared buffer holding GPU-emitted compacted sizes for one call.
struct PostBuild {
    resource: ID3D12Resource,
    data: *mut u8,
}

// SAFETY: D3D12 objects are free-threaded; `data` is a persistent mapping only read by CPU.
unsafe impl Send for PostBuild {}
// SAFETY: as above.
unsafe impl Sync for PostBuild {}

static MAP: RwLock<Option<BTreeMap<u64, Structure>>> = RwLock::new(None);

/// Post-build compacted-size staging slots remembered for `CopyBufferRegion` interception.
static SLOTS: Mutex<BTreeMap<u64, (Arc<PostBuild>, usize)>> = Mutex::new(BTreeMap::new());
const SLOTS_CAP: usize = 65_536;

/// Intercepts an 8-byte `CopyBufferRegion` from a post-build compacted-size slot `from`
/// to readback destination `to` on `l`, deferring a `Written::Mapped` store once `l` completes.
pub(crate) fn size_copied(l: &HostList, to: usize, from: usize, len: u64) -> bool {
    if len != 8 || !active() {
        return false;
    }
    let Some((post, at)) = SLOTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&(from as u64))
        .cloned()
    else {
        return false;
    };
    l.defer_write(to as *mut u8, crate::queue::Written::Mapped(at), 8);
    l.hold(Box::new(post));
    C[C_POST_GIVEN].fetch_add(1, Ordering::Relaxed);
    true
}

fn map() -> std::sync::RwLockWriteGuard<'static, Option<BTreeMap<u64, Structure>>> {
    MAP.write().unwrap_or_else(|e| e.into_inner())
}

#[inline]
fn map_read() -> std::sync::RwLockReadGuard<'static, Option<BTreeMap<u64, Structure>>> {
    MAP.read().unwrap_or_else(|e| e.into_inner())
}

static BOTTOMS: AtomicU64 = AtomicU64::new(1);

fn bottom_key(s: &Structure) -> Option<(u64, usize)> {
    (!s.top).then(|| (s.gpu, s.resource.as_raw() as usize))
}

/// Finds keys in `m` that strictly overlap `[dest, dest + extent)` other than
/// `dest` itself. Rehydrates (`extent <= 1`) do not evict neighbors.
fn overlapping_entries<V>(
    m: &BTreeMap<u64, V>,
    dest: u64,
    extent: u64,
    extent_of: impl Fn(&V) -> u64,
) -> Vec<u64> {
    if extent <= 1 {
        return Vec::new();
    }
    let mut out = Vec::new();
    if let Some((&prev, prev_v)) = m.range(..dest).next_back() {
        let prev_ext = extent_of(prev_v);
        if prev_ext > 1 && prev.saturating_add(prev_ext) > dest {
            out.push(prev);
        }
    }
    let end = dest.saturating_add(extent);
    for (&addr, _) in m.range((Excluded(dest), Excluded(end))) {
        out.push(addr);
    }
    out
}

/// Inserts `s` at `at`, evicting strictly overlapping stale arena entries when `s.title_extent > 1`.
/// Returns replaced/evicted structures so the caller can drop them outside the map lock.
fn put(m: &mut BTreeMap<u64, Structure>, at: u64, s: Structure) -> Vec<Structure> {
    let mut dropped = Vec::new();
    for key in overlapping_entries(m, at, s.title_extent, |entry| entry.title_extent) {
        if let Some(old) = gone(m, key) {
            C[C_OVERLAP_EVICTED].fetch_add(1, Ordering::Relaxed);
            dropped.push(old);
        }
    }
    let new = bottom_key(&s);
    #[cfg(feature = "diagnostics")]
    with_diag(&ENDED, |e| e.remove(&at));
    let old = m.insert(at, s);
    if new != old.as_ref().and_then(bottom_key) {
        BOTTOMS.fetch_add(1, Ordering::Relaxed);
    }
    if let Some(old) = old {
        dropped.push(old);
    }
    dropped
}

fn gone(m: &mut BTreeMap<u64, Structure>, at: u64) -> Option<Structure> {
    let old = m.remove(&at);
    if old.as_ref().is_some_and(|s| !s.top) {
        BOTTOMS.fetch_add(1, Ordering::Relaxed);
    }
    old
}

/// Appends bottom-level `(title_addr, host_gpu)` pairs and deduplicated holds.
#[cfg(test)]
fn live_parts<'a, I, B, L>(items: I, count: usize) -> (Vec<u64>, Vec<B>, Vec<L>)
where
    I: IntoIterator<Item = (bool, u64, u64, &'a B, Option<&'a L>)>,
    B: Clone + 'a,
    L: Clone + 'a,
{
    let mut table = Vec::with_capacity(count * 2);
    let mut buffers = Vec::with_capacity(count);
    let mut leases = Vec::with_capacity(count);
    for (top, address, gpu, buffer, lease) in items {
        if top {
            continue;
        }
        table.extend_from_slice(&[address, gpu]);
        buffers.push(buffer.clone());
        if let Some(lease) = lease {
            leases.push(lease.clone());
        }
    }
    (table, buffers, leases)
}

/// Minimum size of a bump-suballocated GPU slab holding [`LiveGpu`] snapshots (2 MiB).
const LIVE_SLAB_MIN: u64 = 2 << 20;

/// Append-only CPU-visible GPU slab for [`Live`] BLAS address table snapshots (#1444).
/// Placed in CPU-visible VRAM (`Host::mapped_card_buffer`, supporting both Win10 NVAPI
/// CVV and Win11 `GPU_UPLOAD`) when available so `INSTANCES` binary-searches `table`
/// in VRAM instead of across PCIe, with `upload_buffer` fallback.
///
/// Ported from VODKA (`larp-gpu/src/rt.rs`, GPL-3.0-or-later).
struct LiveSlab {
    resource: Option<ID3D12Resource>,
    data: *mut u8,
    gpu: u64,
    cap: u64,
}
// SAFETY: D3D12 resources are free-threaded; each caller writes only its own disjoint slice.
unsafe impl Send for LiveSlab {}
// SAFETY: as above.
unsafe impl Sync for LiveSlab {}

impl Drop for LiveSlab {
    fn drop(&mut self) {
        if let Some(resource) = self.resource.take() {
            crate::host::retire_resource(resource);
        }
    }
}

struct LiveSlabCursor {
    slab: Arc<LiveSlab>,
    used: u64,
}

static LIVE_SLAB: Mutex<Option<LiveSlabCursor>> = Mutex::new(None);

/// GPU-side slice of a [`Live`] snapshot's BLAS table inside a [`LiveSlab`].
struct LiveGpu {
    slab: Arc<LiveSlab>,
    table_gpu: u64,
}

fn upload_live_table(table: &[u64]) -> Option<LiveGpu> {
    let total = (table.len() as u64 * 8).max(16).next_multiple_of(256);
    let existing = {
        let mut cur = LIVE_SLAB.lock().unwrap_or_else(|e| e.into_inner());
        cur.as_mut().and_then(|c| {
            let end = c.used.checked_add(total)?;
            if end <= c.slab.cap {
                let at = c.used;
                c.used = end;
                Some((c.slab.clone(), at))
            } else {
                None
            }
        })
    };
    let (slab, slice_at) = match existing {
        Some(pair) => pair,
        None => {
            let host = host()?;
            let cap = total.max(LIVE_SLAB_MIN);
            let (resource, data) = host
                .mapped_card_buffer(cap, false)
                .or_else(|| host.upload_buffer(cap))?;
            crate::host::name(&resource, || "host ray tracing: live bottom-level table slab".into());
            // SAFETY: live buffer.
            let gpu = unsafe { resource.GetGPUVirtualAddress() };
            let slab = Arc::new(LiveSlab {
                resource: Some(resource),
                data,
                gpu,
                cap,
            });
            let old = {
                let mut cur = LIVE_SLAB.lock().unwrap_or_else(|e| e.into_inner());
                cur.replace(LiveSlabCursor {
                    slab: slab.clone(),
                    used: total,
                })
            };
            drop(old);
            (slab, 0)
        }
    };
    // SAFETY: `[slice_at, slice_at + total)` is exclusively carved inside `slab.data`.
    unsafe {
        let base_ptr = slab.data.add(slice_at as usize);
        if table.is_empty() {
            std::ptr::write_bytes(base_ptr, 0, 16);
        } else {
            std::ptr::copy_nonoverlapping(table.as_ptr().cast::<u8>(), base_ptr, table.len() * 8);
        }
    }
    let table_gpu = slab.gpu + slice_at;
    Some(LiveGpu { slab, table_gpu })
}

/// Cached sorted bottom-level address table and holds for TLAS instance rewriting.
struct Live {
    table: Vec<u64>,
    entries: u32,
    gpu: Option<LiveGpu>,
    holds: Arc<Holds>,
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Live {}
// SAFETY: as above.
unsafe impl Sync for Live {}

static TABLES: AtomicU64 = AtomicU64::new(0);
static LIVE: RwLock<Option<(u64, Arc<Live>)>> = RwLock::new(None);

fn live() -> Arc<Live> {
    let current = BOTTOMS.load(Ordering::Acquire);
    if let Some((made_at, live)) = LIVE.read().unwrap_or_else(|e| e.into_inner()).as_ref()
        && *made_at == current
    {
        return live.clone();
    }
    let mut kept = LIVE.write().unwrap_or_else(|e| e.into_inner());
    let (at, table, buffers, leases) = {
        let m = map_read();
        let at = BOTTOMS.load(Ordering::Acquire);
        if let Some((made_at, live)) = kept.as_ref()
            && *made_at == at
        {
            return live.clone();
        }
        let cap = m.as_ref().map_or(0, BTreeMap::len);
        let mut table = Vec::with_capacity(cap * 2);
        let mut seen_bufs: HashSet<usize> = HashSet::new();
        let mut buffers: Vec<ID3D12Resource> = Vec::with_capacity(32);
        let mut leases: Vec<Arc<Lease>> = Vec::with_capacity(cap);
        if let Some(m) = m.as_ref() {
            // Single pass directly into output vectors, deduplicating slab
            // ID3D12Resources by raw COM pointer BEFORE cloning (avoids thousands
            // of redundant COM AddRef/Release bounces per BLAS update).
            for (&address, s) in m.iter().filter(|(_, s)| !s.top) {
                table.push(address);
                table.push(s.gpu);
                if seen_bufs.insert(s.resource.as_raw() as usize) {
                    buffers.push(s.resource.clone());
                }
                if let Some(lease) = &s.lease {
                    leases.push(lease.clone());
                }
            }
        }
        (at, table, buffers, leases)
    };
    let entries = (table.len() / 2) as u32;
    let gpu = upload_live_table(&table);
    #[cfg(not(feature = "diagnostics"))]
    let table = if gpu.is_some() { Vec::new() } else { table };
    let live = Arc::new(Live {
        table,
        entries,
        gpu,
        holds: Arc::new(Holds { buffers, leases }),
    });
    TABLES.fetch_add(1, Ordering::Relaxed);
    let old = kept.replace((at, live.clone()));
    drop(kept);
    drop(old);
    live
}

/// Buffers and slab leases of bottom levels kept alive while any TLAS or command list
/// built over them can still trace or build against them.
struct Holds {
    #[allow(dead_code)]
    buffers: Vec<ID3D12Resource>,
    #[allow(dead_code)]
    leases: Vec<Arc<Lease>>,
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Holds {}
// SAFETY: as above.
unsafe impl Sync for Holds {}

struct Held(#[allow(dead_code)] Arc<Holds>);

// SAFETY: `Holds` is `Send + Sync`.
unsafe impl Send for Held {}

fn keep_holds(list: &HostList, holds: &Arc<Holds>) {
    if list.first_rt(Arc::as_ptr(holds) as usize) {
        list.hold(Box::new(Held(holds.clone())));
    }
}

fn end_at(at: u64) {
    let removed = map().as_mut().and_then(|m| gone(m, at));
    C[if removed.is_some() { C_FREED } else { C_FREED_OTHER }].fetch_add(1, Ordering::Relaxed);
    ended(at, removed);
}

fn ended(at: u64, removed: Option<Structure>) {
    #[cfg(feature = "diagnostics")]
    {
        with_diag(&MADE, |m| m.remove(&at));
        with_diag(&TOPS, |m| m.remove(&at));
    }
    #[cfg(not(feature = "diagnostics"))]
    let _ = at;
    drop(removed);
}

/// Called from [`crate::watch`] when title memory `[at, at + len)` is freed or unmapped:
/// drops any acceleration structures keyed inside that range and prunes post-build slots.
pub(crate) fn released(at: usize, len: usize) {
    if made().is_none() || len == 0 {
        return;
    }
    let (from, to) = (at as u64, (at as u64).saturating_add(len as u64));
    let ended_here: Vec<(u64, Structure)> = {
        let mut m = map();
        let Some(m) = m.as_mut() else { return };
        let names: Vec<u64> = m.range(from..to).map(|(&a, _)| a).collect();
        names.into_iter().filter_map(|a| gone(m, a).map(|s| (a, s))).collect()
    };
    for (name, s) in ended_here {
        C[C_ENDED_WITH_MEMORY].fetch_add(1, Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        with_diag(&ENDED, |e| e.insert(name, ()));
        ended(name, Some(s));
    }
    let mut slots = SLOTS.lock().unwrap_or_else(|e| e.into_inner());
    let stale: Vec<u64> = slots.range(from..to).map(|(&a, _)| a).collect();
    for k in stale {
        slots.remove(&k);
    }
}

/// Returns the host GPU virtual address of the TLAS mapped at `title` (or our empty
/// TLAS if none is built there yet), keeping its buffer, lease, and BLAS holds alive
/// until `list` is reset. Returns `None` if DXR 1.1 is not ready (dispatch dropped).
pub(crate) fn structure(list: &HostList, title: Option<u64>, hash: &str, view: u32) -> Option<u64> {
    #[cfg(feature = "diagnostics")]
    if let (Some(t), Some(k)) = (
        title,
        u64::from_str_radix(hash, 16)
            .ok()
            .and_then(victory_shader::emit::sites::program),
    ) {
        with_diag(&BOUND_TOPS, |m| m.insert((k, view), t));
    }
    #[cfg(not(feature = "diagnostics"))]
    let _ = view;
    let Some(ready) = made().or_else(ready) else {
        count_program(hash, P_DROPPED);
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            tracing::warn!(
                "host ray tracing: a program translated with inline ray queries is dispatched while DXR 1.1 is not ready; \
                 dispatches are dropped until ready"
            );
        });
        return None;
    };
    if let Some(title) = title
        && let Some(s) = map_read().as_ref().and_then(|m| m.get(&title)).filter(|s| s.top)
    {
        list.keep(&s.resource);
        if let Some(lease) = &s.lease {
            list.hold(Box::new(lease.clone()));
        }
        if let Some(holds) = &s.holds {
            keep_holds(list, holds);
        }
        count_program(hash, P_BOUND_HOST);
        return Some(s.gpu);
    }
    list.keep(&ready.empty);
    count_program(hash, P_BOUND_EMPTY);
    Some(ready.empty_gpu)
}

/// Host GPU virtual address of the diagnostic ray-query counters & samples buffer
/// (`victory_shader::emit::SLOT_RT_COUNTS`), kept alive on `list`.
pub(crate) fn counters(list: &HostList) -> Option<u64> {
    let ready = made().or_else(ready)?;
    list.keep(&ready.counts);
    Some(ready.counts_gpu)
}

/// Logs once when a listed program runs with software BVH walks instead of inline ray queries.
pub(crate) fn walks_bound(hash: &str) {
    count_program(hash, P_WALKS_BOUND);
    static SAID: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if !said.iter().any(|h| h == hash) {
        said.push(hash.to_owned());
        tracing::warn!(
            hash,
            "host ray tracing: a listed program runs with software walks instead of inline ray queries"
        );
    }
}

/// Logs once when an unlisted structure-walking shader runs while host DXR builds structures.
pub(crate) fn walks_unbuilt(hash: &str) {
    {
        static SAID: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
        if !said.iter().any(|h| h == hash) {
            said.push(hash.to_owned());
            tracing::warn!(
                hash,
                "host ray tracing: an unlisted program runs with software console BVH walks"
            );
        }
    }
    #[cfg(feature = "diagnostics")]
    {
        let mut u = UNBUILT.lock().unwrap_or_else(|e| e.into_inner());
        match u.iter_mut().find(|e| e.0 == hash) {
            Some(e) => e.1 += 1,
            None => u.push((hash.to_owned(), 1)),
        }
    }
}

#[cfg(feature = "diagnostics")]
static UNBUILT: Mutex<Vec<(String, u64)>> = Mutex::new(Vec::new());

// ---- Slab / Lease allocator (4 MiB buffers in RAYTRACING_ACCELERATION_STRUCTURE state) ----

const SLAB: u64 = 4 << 20;
const SLAB_OWN: u64 = SLAB / 2;

struct Slab {
    resource: ID3D12Resource,
    gpu: u64,
    len: u64,
    free: Runs,
    used: u64,
}

struct Slabs {
    by_id: BTreeMap<u64, Slab>,
    next: u64,
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    leases: u64,
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    leased: u64,
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Slabs {}

static SLABS: Mutex<Slabs> = Mutex::new(Slabs {
    by_id: BTreeMap::new(),
    next: 0,
    leases: 0,
    leased: 0,
});

fn slabs() -> std::sync::MutexGuard<'static, Slabs> {
    SLABS.lock().unwrap_or_else(|e| e.into_inner())
}

struct Lease {
    slab: u64,
    at: u64,
    len: u64,
    resource: ID3D12Resource,
    gpu: u64,
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Lease {}
// SAFETY: as above.
unsafe impl Sync for Lease {}

impl Lease {
    fn take(size: u64) -> Option<Self> {
        let len = size.max(256).next_multiple_of(256);
        let mut s = slabs();
        let found = if len > SLAB_OWN {
            None
        } else {
            s.by_id
                .iter_mut()
                .find_map(|(&id, b)| b.free.take(len).map(|at| (id, at)))
        };
        let (id, at) = match found {
            Some(f) => f,
            None => {
                let whole = if len > SLAB_OWN { len } else { SLAB };
                let resource = buffer(whole, D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE)?;
                crate::host::name(&resource, || format!("host ray tracing: slab ({whole} bytes)"));
                // SAFETY: live buffer just created.
                let gpu = unsafe { resource.GetGPUVirtualAddress() };
                let mut free = Runs::new(whole);
                let at = free.take(len)?;
                let id = s.next;
                s.next += 1;
                s.by_id.insert(
                    id,
                    Slab {
                        resource,
                        gpu,
                        len: whole,
                        free,
                        used: 0,
                    },
                );
                C[C_SLABS_MADE].fetch_add(1, Ordering::Relaxed);
                (id, at)
            }
        };
        let b = s.by_id.get_mut(&id)?;
        b.used += len;
        let (resource, gpu) = (b.resource.clone(), b.gpu + at);
        s.leases += 1;
        s.leased += len;
        Some(Self {
            slab: id,
            at,
            len,
            resource,
            gpu,
        })
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let emptied = {
            let mut s = slabs();
            s.leases -= 1;
            s.leased -= self.len;
            match s.by_id.get_mut(&self.slab) {
                Some(b) => {
                    b.free.give(self.at, self.len);
                    b.used -= self.len;
                    if b.used == 0 {
                        s.by_id.remove(&self.slab)
                    } else {
                        None
                    }
                }
                None => None,
            }
        };
        if let Some(b) = emptied {
            C[C_SLABS_RELEASED].fetch_add(1, Ordering::Relaxed);
            crate::host::retire_resource(b.resource);
        }
    }
}

#[cfg(feature = "diagnostics")]
fn slab_counts() -> (u64, u64, usize, u64, usize) {
    let s = slabs();
    let own = s.by_id.values().filter(|b| b.len != SLAB).count();
    (
        s.leases,
        s.leased,
        s.by_id.len(),
        s.by_id.values().map(|b| b.len).sum(),
        own,
    )
}

// ---- optional title-block structure memory (when caller detours xmem_alloc/xmem_free) ----

struct Block {
    resource: ID3D12Resource,
    len: u64,
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    width: u64,
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    arena: bool,
}

struct Blocks {
    by_gpu: BTreeMap<u64, Block>,
    title: BTreeSet<u64>,
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Blocks {}

static BLOCKS: Mutex<Blocks> = Mutex::new(Blocks {
    by_gpu: BTreeMap::new(),
    title: BTreeSet::new(),
});

fn blocks() -> std::sync::MutexGuard<'static, Blocks> {
    BLOCKS.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn block(size: u64, title: impl FnOnce(u64) -> u64) -> u64 {
    if ready().is_none() {
        return title(size);
    }
    let Some(resource) = buffer(size, D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE) else {
        C[C_BLOCKS_TITLE].fetch_add(1, Ordering::Relaxed);
        let at = title(size);
        if at != 0 {
            blocks().title.insert(at);
        }
        return at;
    };
    crate::host::name(&resource, || format!("host ray tracing: block ({size} bytes)"));
    // SAFETY: live buffer.
    let (gpu, width) = unsafe { (resource.GetGPUVirtualAddress(), resource.GetDesc().Width) };
    blocks().by_gpu.insert(
        gpu,
        Block {
            resource,
            len: size,
            width,
            arena: false,
        },
    );
    C[C_BLOCKS_MADE].fetch_add(1, Ordering::Relaxed);
    gpu
}

pub(crate) fn freed(at: u64) -> bool {
    if at == 0 || made().is_none() {
        return true;
    }
    if crate::bvh::in_arena(at) && crate::bvh::handed_out(at) != 0 {
        end_at(at);
        return true;
    }
    let (block, title) = {
        let mut b = blocks();
        match b.by_gpu.remove(&at) {
            Some(block) => (Some(block), false),
            None => (None, b.title.remove(&at)),
        }
    };
    if let Some(block) = block {
        let ended_here: Vec<(u64, Structure)> = {
            let mut m = map();
            m.as_mut().map_or_else(Vec::new, |m| {
                let names: Vec<u64> = m.range(at..at + block.len).map(|(&a, _)| a).collect();
                names.into_iter().filter_map(|a| gone(m, a).map(|s| (a, s))).collect()
            })
        };
        for (name, s) in ended_here {
            ended(name, Some(s));
        }
        C[C_BLOCKS_RELEASED].fetch_add(1, Ordering::Relaxed);
        crate::host::retire_resource(block.resource);
        return false;
    }
    if !title {
        C[C_FREED_NEITHER].fetch_add(1, Ordering::Relaxed);
        end_at(at);
    }
    true
}

/// Checks if `dest` falls inside an optional registered [`Block`].
/// Returns `Some(Ok(resource))` if inside a block with sufficient range,
/// `Some(Err(()))` if inside a block with insufficient range (must refuse),
/// or `None` if `dest` is a normal title address (use [`Slab`]/[`Lease`]).
fn placed_block(dest: u64, need: u64, what: &'static str) -> Option<Result<SendResource, ()>> {
    let has_blocks = !blocks().by_gpu.is_empty();
    if !has_blocks {
        return None;
    }
    let in_arena = crate::bvh::in_arena(dest);
    let handed = if in_arena { crate::bvh::handed_out(dest) } else { 0 };
    let mut b = blocks();
    let (&base, block) = b.by_gpu.range_mut(..=dest).next_back()?;
    if dest >= base + block.len {
        return None;
    }
    let range = if in_arena {
        block.arena = true;
        handed
    } else if dest == base {
        block.len
    } else {
        0
    };
    let resource = block.resource.clone();
    drop(b);
    if range == 0 {
        C[C_UNPLACED].fetch_add(1, Ordering::Relaxed);
        let removed = map().as_mut().and_then(|m| gone(m, dest));
        drop(removed);
        return Some(Err(()));
    }
    if need > range {
        static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        if SAID.fetch_add(1, Ordering::Relaxed) < 8 {
            tracing::warn!(
                at = format_args!("{dest:#x}"),
                host = need,
                range,
                what,
                "host ray tracing: host size exceeds title block range; refused (first 8 logged)"
            );
        }
        C[C_LARGER].fetch_add(1, Ordering::Relaxed);
        let removed = map().as_mut().and_then(|m| gone(m, dest));
        drop(removed);
        return Some(Err(()));
    }
    Some(Ok(SendResource(resource)))
}

#[cfg(feature = "diagnostics")]
fn block_counts() -> (u64, u64, u64, u64) {
    let b = blocks();
    let (arena, other): (Vec<&Block>, Vec<&Block>) = b.by_gpu.values().partition(|b| b.arena);
    let bytes = |v: &[&Block]| v.iter().map(|b| b.width).sum::<u64>();
    (arena.len() as u64, bytes(&arena), other.len() as u64, bytes(&other))
}

// ---- hooks: prebuild, build, rehydrate, copy ----

fn read<T: Copy + Default>(at: u64) -> Option<T> {
    if at == 0 {
        return None;
    }
    let mut v = T::default();
    // SAFETY: `v` is plain data of `size_of::<T>()` bytes.
    let bytes = unsafe { std::slice::from_raw_parts_mut((&raw mut v).cast::<u8>(), size_of::<T>()) };
    crate::host::read_into(at as *const u8, bytes).then_some(v)
}

struct Job {
    dest: u64,
    /// Source structure title address for an update (`0` for non-updates or in-place).
    source: u64,
    top: bool,
    flags: u32,
    count: u32,
    geometries: Vec<D3D12_RAYTRACING_GEOMETRY_DESC>,
    /// Packed index buffers to decode: (geometry_idx, (aligned_gpu, bias), triangles, swap, vertex_count, ib_bytes).
    decodes: Vec<(usize, (u64, u64), u32, bool, u32, u32)>,
    /// Decoded packed indices retained across `PERFORM_UPDATE` refits ([`Kept`]).
    kept: Option<Arc<Kept>>,
    /// Quantised positions (format 16) to decode: (geometry_idx, (aligned_gpu, bias), vertices, stride).
    positions: Vec<(usize, (u64, u64), u32, u32)>,
    /// Geometry 3x4 transforms read at call time: (geometry_idx, title_addr, 12 dwords).
    transforms: Vec<(usize, u64, [u32; 12])>,
    /// TLAS instance array source: (host_gpu, bias_from_16).
    instances: Option<(u64, u32)>,
    /// Host prebuild sizes for this job.
    info: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO,
    /// Optional registered [`Block`] if `dest` lies in one; `None` uses [`Slab`]/[`Lease`].
    block: Option<SendResource>,
    /// Compacted-size post-build destinations requested by the title.
    posts: Vec<u64>,
    #[cfg(feature = "diagnostics")]
    described: Vec<[u32; 16]>,
    #[cfg(feature = "diagnostics")]
    sources: Vec<Source>,
}

/// Batched build (`BuildRaytracingAccelerationStructureBatched2X`).
/// Returns `true` if handled by host DXR 1.1, `false` if not ready (caller falls back).
pub(crate) fn built(list: usize, count: u32, descs: *const u8) -> bool {
    let Some(ready) = ready() else { return false };
    C[C_CALL_BUILDS].fetch_add(1, Ordering::Relaxed);
    let count = u64::from(count.min(4096));
    let mut jobs = Vec::new();
    let mut copies = Vec::new();
    for i in 0..count {
        let d = descs as u64 + i * 80;
        let Some(dest) = read::<u64>(d).filter(|&a| a != 0) else { continue };
        let source = read::<u64>(d + 0x20).unwrap_or(0);
        let posts = post_asks_batched(d);
        if let Some(mut job) = make_job(dest, source, d + 8, &mut copies) {
            job.posts = posts;
            size_job(ready, &mut job);
            let need = build_need(&job);
            match placed_block(dest, need, "a build") {
                Some(Ok(block)) => job.block = Some(block),
                Some(Err(())) => continue,
                None => {}
            }
            jobs.push(job);
        }
    }
    record(list, jobs, copies, false);
    true
}

/// Single build (`BuildRaytracingAccelerationStructure`).
/// Returns `true` if handled by host DXR 1.1, `false` if not ready (caller falls back).
pub(crate) fn built_single(
    list: usize,
    desc: *const u8,
    postbuild_count: u32,
    postbuild_descs: *const u8,
) -> bool {
    let Some(ready) = ready() else { return false };
    C[C_CALL_BUILDS].fetch_add(1, Ordering::Relaxed);
    let d = desc as u64;
    let Some(dest) = read::<u64>(d).filter(|&a| a != 0) else { return true };
    let source = read::<u64>(d + 0x20).unwrap_or(0);
    let posts = post_asks_array(postbuild_count, postbuild_descs as u64);
    let mut copies = Vec::new();
    let mut jobs = Vec::new();
    if let Some(mut job) = make_job(dest, source, d + 8, &mut copies) {
        job.posts = posts;
        size_job(ready, &mut job);
        let need = build_need(&job);
        match placed_block(dest, need, "a single build") {
            Some(Ok(block)) => job.block = Some(block),
            Some(Err(())) => return true,
            None => {}
        }
        jobs.push(job);
    }
    record(list, jobs, copies, false);
    true
}

fn build_need(job: &Job) -> u64 {
    let source_addr = if job.source != 0 { job.source } else { job.dest };
    let standing = (job.flags & 0x20 != 0)
        .then(|| {
            map_read()
                .as_ref()
                .and_then(|m| m.get(&source_addr))
                .filter(|s| s.top == job.top && s.updatable)
                .map(|s| s.size)
        })
        .flatten();
    standing.unwrap_or(job.info.ResultDataMaxSizeInBytes)
}

fn post_asks_batched(d: u64) -> Vec<u64> {
    let (Some(n), Some(at)) = (read::<u32>(d + 0x30), read::<u64>(d + 0x38)) else {
        return Vec::new();
    };
    post_asks_array(n, at)
}

fn post_asks_array(n: u32, at: u64) -> Vec<u64> {
    if n == 0 || at == 0 {
        return Vec::new();
    }
    let mut asks = Vec::new();
    for p in 0..u64::from(n.min(16)) {
        let (Some(dest), Some(kind)) = (read::<u64>(at + p * 16), read::<u32>(at + p * 16 + 8)) else {
            continue;
        };
        if dest == 0 {
            continue;
        }
        if kind == D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_COMPACTED_SIZE.0 as u32 {
            C[C_POST_ASKED].fetch_add(1, Ordering::Relaxed);
            asks.push(dest);
            continue;
        }
        C[C_POST_OTHER_TYPE].fetch_add(1, Ordering::Relaxed);
        static SAID: Mutex<Vec<u32>> = Mutex::new(Vec::new());
        let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
        if !said.contains(&kind) {
            said.push(kind);
            tracing::warn!(
                kind,
                dest = format_args!("{dest:#x}"),
                "host ray tracing: post-build info type other than compacted size ignored"
            );
        }
    }
    asks
}

/// Batched rehydrate (`RehydrateRaytracingAccelerationStructureBatched2X` / `BatchedX`).
pub(crate) fn rehydrated(list: usize, count: u32, descs: *const u8, cpu: *const u64) -> bool {
    let Some(ready) = ready() else { return false };
    C[C_CALL_REHYDRATES].fetch_add(1, Ordering::Relaxed);
    #[cfg(not(feature = "diagnostics"))]
    let _ = cpu;
    let mut jobs = Vec::new();
    let mut copies = Vec::new();
    let dests: Vec<(u64, u64, u64)> = (0..u64::from(count.min(4096)))
        .filter_map(|i| {
            let d = descs as u64 + i * 48;
            read::<u64>(d).filter(|&a| a != 0).map(|dest| (i, d, dest))
        })
        .collect();
    let over = map_read()
        .as_ref()
        .map_or(0, |m| dests.iter().filter(|e| m.contains_key(&e.2)).count());
    C[C_REHYDRATE_OVER].fetch_add(over as u64, Ordering::Relaxed);
    for (i, d, dest) in dests {
        #[cfg(not(feature = "diagnostics"))]
        let _ = i;
        if let Some(mut job) = make_job(dest, 0, d + 8, &mut copies) {
            job.flags &= !0x20;
            size_job(ready, &mut job);
            #[cfg(feature = "diagnostics")]
            leaf_flags(&job, d, cpu as u64, i);
            jobs.push(job);
        }
    }
    record(list, jobs, copies, true);
    true
}

/// Device-level single rehydrate (`RehydrateRaytracingAccelerationStructureX`): executes
/// on a one-shot host command list.
pub(crate) fn rehydrated_single(desc: *const u8) -> bool {
    let Some(ready) = ready() else { return false };
    C[C_CALL_REHYDRATES].fetch_add(1, Ordering::Relaxed);
    let d = desc as u64;
    let Some(dest) = read::<u64>(d).filter(|&a| a != 0) else { return true };
    let mut copies = Vec::new();
    let Some(mut job) = make_job(dest, 0, d + 8, &mut copies) else { return true };
    job.flags &= !0x20;
    size_job(ready, &mut job);
    let Some(host) = host() else { return true };
    let Ok(list) = host.new_list() else {
        C[C_NO_LIST].fetch_add(1, Ordering::Relaxed);
        return true;
    };
    for (copy, at, len) in &copies {
        copy.refresh(&list, *at, *len);
    }
    let _ = record_jobs(ready, &list, vec![job], true);
    list.close();
    host.execute(&[&list]);
    true
}

/// Structure copy (`CopyRaytracingAccelerationStructure`: `CLONE` or `COMPACT`).
pub(crate) fn copied(list: usize, dest: u64, source: u64, mode: u32) -> bool {
    let Some(_ready) = ready() else { return false };
    const COMPACT: u32 = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_COMPACT.0 as u32;
    C[C_CALL_COPIES].fetch_add(1, Ordering::Relaxed);
    if mode != COMPACT && mode != D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_CLONE.0 as u32 {
        C[C_COPY_OTHER_MODE].fetch_add(1, Ordering::Relaxed);
        static SAID: Mutex<Vec<u32>> = Mutex::new(Vec::new());
        let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
        if !said.contains(&mode) {
            said.push(mode);
            tracing::warn!(
                mode,
                "host ray tracing: copy mode other than clone/compact treated as clone"
            );
        }
    }
    let sized = map_read().as_ref().and_then(|m| m.get(&source)).map(|from| {
        let compact = (mode == COMPACT)
            .then(|| {
                if !from.compactable {
                    C[C_COMPACT_UNFLAGGED].fetch_add(1, Ordering::Relaxed);
                    return None;
                }
                let n = from.compacted_size();
                if n.is_none() {
                    C[C_COMPACT_UNREAD].fetch_add(1, Ordering::Relaxed);
                }
                n
            })
            .flatten();
        (compact, compact.unwrap_or(from.size))
    });
    let Some((compact, size)) = sized else {
        C[C_COPY_WITHOUT].fetch_add(1, Ordering::Relaxed);
        let removed = map().as_mut().and_then(|m| gone(m, dest));
        drop(removed);
        return true;
    };
    let dest_block = match placed_block(
        dest,
        size,
        if compact.is_some() { "a compaction copy" } else { "a copy" },
    ) {
        Some(Ok(block)) => Some(block),
        Some(Err(())) => return true,
        None => None,
    };
    let ok = crate::list::external(
        list as crate::object::This,
        Box::new(move |l: &HostList| -> bool {
            let mut dropped = Vec::new();
            {
                let mut m = map();
                let m = m.get_or_insert_with(BTreeMap::new);
                let Some(from) = m.get(&source) else {
                    C[C_COPY_WITHOUT].fetch_add(1, Ordering::Relaxed);
                    if let Some(old) = gone(m, dest) {
                        dropped.push(old);
                    }
                    return false;
                };
                let (from_gpu, top, holds) = (from.gpu, from.top, from.holds.clone());
                let (from_resource, from_lease) = (from.resource.clone(), from.lease.clone());
                let from_indices = from.indices.clone();
                let (from_size, build_flags, geom_sig) = (from.size, from.build_flags, from.geom_sig);
                let (updatable, compactable, compacted, updated) = match compact {
                    Some(_) => (from.updatable, false, None, None),
                    None => (
                        from.updatable,
                        from.compactable,
                        from.compacted.clone(),
                        from.updated.clone(),
                    ),
                };
                let Ok(l4) = l.list.cast::<ID3D12GraphicsCommandList4>() else {
                    if let Some(old) = gone(m, dest) {
                        dropped.push(old);
                    }
                    return false;
                };
                let dest_placed = match dest_block {
                    Some(block) => Some((block.0, dest, None, size)),
                    None => {
                        let reuse = (dest != source)
                            .then(|| m.get(&dest))
                            .flatten()
                            .filter(|s| s.top == top && s.size >= size && s.lease.is_some())
                            .map(|s| (s.resource.clone(), s.gpu, s.lease.clone(), s.size));
                        match reuse {
                            Some(existing) => {
                                C[C_IN_PLACE].fetch_add(1, Ordering::Relaxed);
                                Some(existing)
                            }
                            None => Lease::take(size).map(|lease| {
                                let (res, gpu, len) = (lease.resource.clone(), lease.gpu, lease.len);
                                (res, gpu, Some(Arc::new(lease)), len)
                            }),
                        }
                    }
                };
                let Some((resource, gpu, lease, stored_size)) = dest_placed else {
                    if let Some(old) = gone(m, dest) {
                        dropped.push(old);
                    }
                    return false;
                };
                if let Some(n) = compact {
                    C[C_COMPACTED].fetch_add(1, Ordering::Relaxed);
                    C[C_COMPACTED_FROM].fetch_add(from_size, Ordering::Relaxed);
                    C[C_COMPACTED_TO].fetch_add(n, Ordering::Relaxed);
                }
                let how = if compact.is_some() {
                    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_COMPACT
                } else {
                    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_CLONE
                };
                // SAFETY: open list; source and destination buffers live while kept on `l`.
                unsafe {
                    l4.ResourceBarrier(&[uav_barrier(&from_resource)]);
                    l4.CopyRaytracingAccelerationStructure(gpu, from_gpu, how);
                    l4.ResourceBarrier(&[uav_barrier(&resource)]);
                }
                l.keep(&from_resource);
                l.keep(&resource);
                if let Some(lease) = &from_lease {
                    l.hold(Box::new(lease.clone()));
                }
                if let Some(lease) = &lease {
                    l.hold(Box::new(lease.clone()));
                }
                if let Some(holds) = &holds {
                    keep_holds(l, holds);
                }
                dropped.extend(put(
                    m,
                    dest,
                    Structure {
                        resource,
                        gpu,
                        size: stored_size,
                        title_extent: size,
                        lease,
                        top,
                        updatable,
                        build_flags,
                        geom_sig,
                        holds,
                        compactable,
                        compacted,
                        updated,
                        indices: from_indices,
                    },
                ));
                C[C_COPIES].fetch_add(1, Ordering::Relaxed);
                #[cfg(feature = "diagnostics")]
                if top {
                    with_diag(&TOPS, |t| {
                        if let Some(d) = t.get(&source).cloned() {
                            t.insert(dest, d);
                        }
                    });
                } else {
                    with_diag(&MADE, |md| {
                        let geometries = md.get(&source).map(|f| f.geometries.clone()).unwrap_or_default();
                        md.insert(
                            dest,
                            Made {
                                how: format!("copied from {source:#x}"),
                                geometries,
                            },
                        );
                    });
                }
            }
            drop(dropped);
            false
        }),
    );
    if !ok {
        C[C_NO_LIST].fetch_add(1, Ordering::Relaxed);
    }
    true
}

type CopyList = Vec<(Arc<crate::shadow::Shadow>, u64, u64)>;

fn make_job(dest: u64, source: u64, inputs: u64, copies: &mut CopyList) -> Option<Job> {
    let refuse = |r: Refusal| -> Option<Job> {
        r.count();
        let removed = map().as_mut().and_then(|m| gone(m, dest));
        drop(removed);
        None
    };
    let Header {
        top,
        flags,
        count,
        descs: at,
    } = match header(inputs) {
        Ok(h) => h,
        Err(r) => return refuse(r),
    };
    let mut job = Job {
        dest,
        source,
        top,
        flags,
        count,
        geometries: Vec::new(),
        decodes: Vec::new(),
        kept: None,
        positions: Vec::new(),
        transforms: Vec::new(),
        instances: None,
        info: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default(),
        block: None,
        posts: Vec::new(),
        #[cfg(feature = "diagnostics")]
        described: Vec::new(),
        #[cfg(feature = "diagnostics")]
        sources: Vec::new(),
    };
    if count == 0 {
        return Some(job);
    }
    if top {
        let len = u64::from(count) * 64;
        let Some(copy) = crate::shadow::find(at, len).filter(|c| c.left(at) >= len) else {
            return refuse(Refusal::NoCopy);
        };
        let gpu = copy.gpu(at);
        if !gpu.is_multiple_of(4) {
            return refuse(Refusal::Alignment);
        }
        job.instances = Some((gpu, (gpu & 15) as u32));
        #[cfg(feature = "diagnostics")]
        {
            let mut d = vec![[0u32; 16]; count.min(1 << 16) as usize];
            // SAFETY: plain data of `d.len() * 64` bytes.
            let bytes = unsafe { std::slice::from_raw_parts_mut(d.as_mut_ptr().cast::<u8>(), d.len() * 64) };
            if crate::host::read_into(at as *const u8, bytes) {
                job.described = d;
            }
        }
        copies.push((copy, at, len));
        return Some(job);
    }
    let mut geom_copies = Vec::new();
    for i in 0..u64::from(count.min(MOST_GEOMETRIES)) {
        match geometry(at + i * 56, &mut geom_copies) {
            Ok((g, decode, positions, transform, seen)) => {
                if let Some((source, triangles, swap, vertex_count, ib_bytes)) = decode {
                    job.decodes.push((job.geometries.len(), source, triangles, swap, vertex_count, ib_bytes));
                }
                if let Some((source, stride)) = positions {
                    // SAFETY: triangle descriptions (`geometry` makes only those).
                    let vertices = unsafe { g.Anonymous.Triangles.VertexCount };
                    job.positions.push((job.geometries.len(), source, vertices, stride));
                }
                if let Some((at, bytes)) = transform {
                    job.transforms.push((job.geometries.len(), at, bytes));
                }
                job.geometries.push(g);
                #[cfg(feature = "diagnostics")]
                job.sources.push(seen);
                #[cfg(not(feature = "diagnostics"))]
                let () = seen;
            }
            Err(r) => return refuse(r),
        }
    }
    copies.extend(geom_copies);
    Some(job)
}

fn size_job(ready: &Ready, job: &mut Job) {
    let stand_in = ready.empty_gpu;
    let mut geometries = job.geometries.clone();
    for g in job.transforms.iter().map(|t| t.0) {
        geometries[g].Anonymous.Triangles.Transform3x4 = stand_in;
    }
    for g in job.decodes.iter().map(|d| d.0) {
        geometries[g].Anonymous.Triangles.IndexBuffer = stand_in;
    }
    for g in job.positions.iter().map(|p| p.0) {
        geometries[g].Anonymous.Triangles.VertexBuffer.StartAddress = stand_in;
    }
    let instances = if job.top && job.count > 0 { stand_in } else { 0 };
    let inputs = host_inputs(job.top, job.flags & !0x20, job.count, &geometries, instances);
    // SAFETY: descriptions live through the call; D3D12 reads no GPU address during prebuild info.
    unsafe {
        ready
            .device
            .GetRaytracingAccelerationStructurePrebuildInfo(&inputs, &mut job.info)
    };
}

/// Component alignment bytes for Tier 1.1 triangle vertex formats.
fn component(format: u32) -> Option<u64> {
    match format {
        6 | 16 | 24 => Some(4),
        10 | 34 | 13 | 37 | 11 | 35 => Some(2),
        28 | 31 | 49 | 51 => Some(1),
        _ => None,
    }
}

/// Byte size of one vertex for a format [`component`] accepts.
fn vertex_bytes(format: u32) -> u64 {
    match format {
        6 => 12,
        16 | 10 | 13 | 11 => 8,
        34 | 37 | 35 | 24 | 28 | 31 => 4,
        _ => 2,
    }
}

#[cfg(feature = "diagnostics")]
type Seen = Source;
#[cfg(not(feature = "diagnostics"))]
type Seen = ();

const MOST_GEOMETRIES: u32 = 1 << 16;

struct Header {
    top: bool,
    flags: u32,
    count: u32,
    descs: u64,
}

fn header(at: u64) -> Result<Header, Refusal> {
    let (Some(kind), Some(flags), Some(count), Some(layout), Some(descs)) = (
        read::<u32>(at),
        read::<u32>(at + 4),
        read::<u32>(at + 8),
        read::<u32>(at + 12),
        read::<u64>(at + 16),
    ) else {
        return Err(Refusal::Unreadable);
    };
    if count > 0 && layout != 0 {
        return Err(Refusal::Layout);
    }
    Ok(Header {
        top: kind == 0,
        flags: flags & 0x3F,
        count,
        descs,
    })
}

struct Described {
    desc: D3D12_RAYTRACING_GEOMETRY_DESC,
    index_format: u32,
    vertex_format: u32,
    transform: u64,
    indices: u32,
    vertices: u32,
    ib: u64,
    vb: u64,
    stride: u64,
    swap: bool,
}

fn describe(g: u64, stand_in: u64) -> Result<Described, Refusal> {
    let r = |at: u64| read::<u32>(at).ok_or(Refusal::Unreadable);
    let r64 = |at: u64| read::<u64>(at).ok_or(Refusal::Unreadable);
    if r(g)? != 0 {
        return Err(Refusal::Procedural);
    }
    let flags = r(g + 4)?;
    let transform = r64(g + 8)?;
    let (index_format, vertex_format) = (r(g + 16)?, r(g + 20)?);
    let (indices, vertices) = (r(g + 24)?, r(g + 28)?);
    let (ib, vb) = (r64(g + 32)?, r64(g + 40)?);
    let stride_word = r64(g + 48)?;
    let stride = stride_word & 0x7FFF;
    let swap = stride_word & 0x8000 != 0;
    let comp = component(vertex_format).ok_or(Refusal::VertexFormat)?;
    if vertices > 0 && !stride.is_multiple_of(comp) {
        return Err(Refusal::Alignment);
    }
    let (vertex_host, stride_host) = if vertex_format == 16 {
        (DXGI_FORMAT_R32G32B32_FLOAT, 12)
    } else {
        (DXGI_FORMAT(vertex_format as i32), stride)
    };
    let (index_host, count_host) = match index_format {
        0 => (DXGI_FORMAT_UNKNOWN, indices),
        57 | 42 => (DXGI_FORMAT(index_format as i32), indices),
        53 => (DXGI_FORMAT_R16_UINT, indices / 3 * 3),
        _ => return Err(Refusal::IndexFormat),
    };
    let present = |yes: bool| if yes { stand_in } else { 0 };
    let desc = D3D12_RAYTRACING_GEOMETRY_DESC {
        Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
        Flags: D3D12_RAYTRACING_GEOMETRY_FLAGS(flags as i32 & 3),
        Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
            Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                Transform3x4: present(transform != 0),
                IndexFormat: index_host,
                VertexFormat: vertex_host,
                IndexCount: count_host,
                VertexCount: vertices,
                IndexBuffer: present(index_format != 0),
                VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                    StartAddress: present(vertices > 0),
                    StrideInBytes: stride_host,
                },
            },
        },
    };
    Ok(Described {
        desc,
        index_format,
        vertex_format,
        transform,
        indices,
        vertices,
        ib,
        vb,
        stride,
        swap,
    })
}

/// Keep the traversal preference consistent between sizing, builds and updates.
/// Default promotes TLAS (`top`) only: forcing `PREFER_FAST_TRACE` on static BLASes
/// inflates their size by ~1.47x on NVIDIA, causing BLAS copies into fixed slots to
/// be refused and leaving indoor sunlight leaks (#66). Set `VICTORY_RT_FAST_TRACE=all`
/// to promote BLASes or `0`/`off` to disable.
///
/// Ported from VODKA (`larp-gpu/src/rt.rs`, GPL-3.0-or-later).
fn fast_trace_flags(top: bool, flags: u32) -> u32 {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Mode {
        Off,
        TlasOnly,
        All,
    }
    static MODE: OnceLock<Mode> = OnceLock::new();
    let mode = *MODE.get_or_init(|| match std::env::var("VICTORY_RT_FAST_TRACE").ok().as_deref().map(str::trim) {
        Some("0" | "off") => Mode::Off,
        Some("all" | "blas") => Mode::All,
        _ => Mode::TlasOnly,
    });
    let allow_update = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_UPDATE.0 as u32;
    let promote = match mode {
        Mode::Off => false,
        Mode::TlasOnly => top,
        Mode::All => top || flags & allow_update == 0,
    };
    if promote {
        let fast_build = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_BUILD.0 as u32;
        let fast_trace = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0 as u32;
        (flags & !fast_build) | fast_trace
    } else {
        flags
    }
}

/// Whether a structure stays eligible for `COMPACT` copies after a build or in-place update.
/// An in-place update's D3D12 call has `ALLOW_COMPACTION` stripped (no post-build query on an
/// update, avoiding NVIDIA Xid 109 hangs), while preserving the compactability of the full build
/// it stands on so subsequent `COMPACT` copies succeed (#66).
fn compactable_after_build(flags: u32, updating: bool, prev_compactable: bool) -> bool {
    flags & ALLOW_COMPACTION != 0 || (updating && prev_compactable)
}

/// Checks whether an existing structure `(top, updatable, build_flags, geom_sig)` can legally be
/// updated in place with `PERFORM_UPDATE` (`flags` and `geom_sig`; #5464).
#[inline]
fn update_compatible(existing: (bool, bool, u32, u64), top: bool, flags: u32, geom_sig: u64) -> bool {
    let mask = !(0x20 | ALLOW_COMPACTION);
    existing.0 == top && existing.1 && (existing.2 & mask) == (flags & mask) && existing.3 == geom_sig
}

/// Stable signature of an RT structure's geometry/instance layout for validating in-place
/// `PERFORM_UPDATE` compatibility (#5464).
fn geom_signature(top: bool, count: u32, geometries: &[D3D12_RAYTRACING_GEOMETRY_DESC]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    top.hash(&mut h);
    count.hash(&mut h);
    if !top {
        geometries.len().hash(&mut h);
        for d in geometries {
            d.Type.0.hash(&mut h);
            d.Flags.0.hash(&mut h);
            if d.Type == D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES {
                // SAFETY: `d.Type` is `D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES`.
                let t = unsafe { d.Anonymous.Triangles };
                t.VertexFormat.0.hash(&mut h);
                t.VertexCount.hash(&mut h);
                t.IndexFormat.0.hash(&mut h);
                t.IndexCount.hash(&mut h);
                (t.Transform3x4 != 0).hash(&mut h);
            } else if d.Type == D3D12_RAYTRACING_GEOMETRY_TYPE_PROCEDURAL_PRIMITIVE_AABBS {
                // SAFETY: `d.Type` is `D3D12_RAYTRACING_GEOMETRY_TYPE_PROCEDURAL_PRIMITIVE_AABBS`.
                let a = unsafe { d.Anonymous.AABBs };
                a.AABBCount.hash(&mut h);
            }
        }
    }
    h.finish()
}

fn host_inputs(
    top: bool,
    flags: u32,
    count: u32,
    geometries: &[D3D12_RAYTRACING_GEOMETRY_DESC],
    instances: u64,
) -> D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
    D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
        Type: if top {
            D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL
        } else {
            D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL
        },
        Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS(fast_trace_flags(top, flags) as i32),
        NumDescs: if top { count } else { geometries.len() as u32 },
        DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
        Anonymous: if top {
            D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                InstanceDescs: instances,
            }
        } else {
            D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 {
                pGeometryDescs: geometries.as_ptr(),
            }
        },
    }
}

/// Host prebuild info (`GetRaytracingAccelerationStructurePrebuildInfo`).
/// Returns `None` when host DXR 1.1 is inactive/unsupported (caller forwards to console DLL).
pub(crate) fn prebuild(inputs: u64, stream: u64) -> Option<[u64; 3]> {
    let Some(ready) = ready() else {
        C[C_PREBUILD_CONSOLE].fetch_add(1, Ordering::Relaxed);
        return None;
    };
    if stream != 0 {
        C[C_PREBUILD_STREAM].fetch_add(1, Ordering::Relaxed);
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            tracing::warn!(
                stream = format_args!("{stream:#x}"),
                "host ray tracing: prebuild called with stream desc; answering from D3D12 inputs"
            );
        });
    }
    let stand_in = ready.empty_gpu;
    let sized = header(inputs).and_then(|h| {
        let mut geometries = Vec::new();
        if !h.top {
            for i in 0..u64::from(h.count.min(MOST_GEOMETRIES)) {
                geometries.push(describe(h.descs + i * 56, stand_in)?.desc);
            }
        }
        let instances = if h.top && h.count > 0 { stand_in } else { 0 };
        let inputs = host_inputs(h.top, h.flags, h.count, &geometries, instances);
        let mut info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
        // SAFETY: descriptions live through the call; D3D12 reads no GPU address.
        unsafe {
            ready
                .device
                .GetRaytracingAccelerationStructurePrebuildInfo(&inputs, &mut info)
        };
        Ok((h.top, info))
    });
    match sized {
        Ok((top, info)) => {
            C[if top { C_PREBUILD_TOP } else { C_PREBUILD_BOTTOM }].fetch_add(1, Ordering::Relaxed);
            let result = info.ResultDataMaxSizeInBytes;
            let scratch = if result > 0 {
                info.ScratchDataSizeInBytes.max(256)
            } else {
                info.ScratchDataSizeInBytes
            };
            Some([result, scratch, info.UpdateScratchDataSizeInBytes])
        }
        Err(r) => {
            r.zero();
            Some([0; 3])
        }
    }
}

#[allow(clippy::type_complexity)]
fn geometry(
    g: u64,
    copies: &mut CopyList,
) -> Result<
    (
        D3D12_RAYTRACING_GEOMETRY_DESC,
        Option<((u64, u64), u32, bool, u32, u32)>,
        Option<((u64, u64), u32)>,
        Option<(u64, [u32; 12])>,
        Seen,
    ),
    Refusal,
> {
    let Described {
        mut desc,
        index_format,
        vertex_format,
        transform,
        indices,
        vertices,
        ib,
        vb,
        stride,
        swap,
    } = describe(g, 0)?;
    let comp = component(vertex_format).ok_or(Refusal::VertexFormat)?;
    let mut copy_of = |at: u64, len: u64| -> Result<u64, Refusal> {
        let c = crate::shadow::find(at, len).ok_or(Refusal::NoCopy)?;
        if c.left(at) < len {
            return Err(Refusal::NoCopy);
        }
        let gpu = c.gpu(at);
        copies.push((c, at, len));
        Ok(gpu)
    };
    let transform_bytes = if transform != 0 {
        Some((transform, read::<[u32; 12]>(transform).ok_or(Refusal::Unreadable)?))
    } else {
        None
    };
    let quantised = vertex_format == 16;
    let mut positions = None;
    let vertex_gpu = if vertices > 0 {
        let len = u64::from(vertices - 1) * stride + vertex_bytes(vertex_format);
        let gpu = if quantised {
            let hdr = vb.checked_sub(HEADER).ok_or(Refusal::Header)?;
            read::<[u32; 8]>(hdr).ok_or(Refusal::Header)?;
            copy_of(hdr, HEADER + len)? + HEADER
        } else {
            copy_of(vb, len)?
        };
        if !gpu.is_multiple_of(comp) {
            return Err(Refusal::Alignment);
        }
        if quantised {
            let hdr = gpu - HEADER;
            positions = Some(((hdr & !15, hdr & 15), stride as u32));
            0
        } else {
            gpu
        }
    } else {
        0
    };
    let (index_gpu, decode) = match index_format {
        0 => (0, None),
        57 | 42 => {
            let size = if index_format == 57 { 2 } else { 4 };
            let gpu = copy_of(ib, u64::from(indices) * size)?;
            if !gpu.is_multiple_of(size) {
                return Err(Refusal::Alignment);
            }
            (gpu, None)
        }
        _ => {
            let len = crate::bvh::packed_indices(ib);
            if len == 0 {
                return Err(Refusal::Unreadable);
            }
            let gpu = copy_of(ib, len)?;
            if !gpu.is_multiple_of(4) {
                return Err(Refusal::Alignment);
            }
            let ib_bytes = u32::try_from(len).unwrap_or(u32::MAX);
            (0, Some(((gpu & !15, gpu & 15), indices / 3, swap, vertices, ib_bytes)))
        }
    };
    // SAFETY: triangle descriptions (`describe` creates only those).
    unsafe {
        let t = &mut desc.Anonymous.Triangles;
        t.Transform3x4 = 0;
        t.IndexBuffer = index_gpu;
        t.VertexBuffer.StartAddress = vertex_gpu;
    }
    #[cfg(feature = "diagnostics")]
    let seen = Source {
        vertices_at: vb,
        indices_at: ib,
        transform_at: transform,
        stride,
        vertex_format,
        index_format,
        swap,
        vertices,
        indices,
    };
    #[cfg(not(feature = "diagnostics"))]
    let seen = ();
    Ok((desc, decode, positions, transform_bytes, seen))
}

fn place_transforms(l: &HostList, jobs: &mut Vec<Job>) {
    let n: usize = jobs.iter().map(|j| j.transforms.len()).sum();
    if n == 0 {
        return;
    }
    let Some((gpu, data)) = l.scratch(48 * n as u64) else {
        C[C_NO_MEMORY].fetch_add(1, Ordering::Relaxed);
        let mut dropped = Vec::new();
        {
            let mut m = map();
            jobs.retain(|j| {
                if j.transforms.is_empty() {
                    return true;
                }
                if let Some(old) = m.as_mut().and_then(|m| gone(m, j.dest)) {
                    dropped.push(old);
                }
                false
            });
        }
        drop(dropped);
        return;
    };
    let mut at = 0u64;
    for job in jobs.iter_mut() {
        for &(g, _, bytes) in &job.transforms {
            // SAFETY: `data` maps `48 * n` bytes of list scratch; `at` stays in bounds.
            unsafe {
                std::ptr::copy_nonoverlapping(bytes.as_ptr().cast::<u8>(), data.add(at as usize), 48);
            }
            job.geometries[g].Anonymous.Triangles.Transform3x4 = gpu + at;
            at += 48;
        }
    }
    C[C_TRANSFORMS].fetch_add(n as u64, Ordering::Relaxed);
    #[cfg(feature = "diagnostics")]
    {
        let kept: Vec<(u64, [u32; 12])> = jobs
            .iter()
            .flat_map(|j| j.transforms.iter().map(|&(_, at, bytes)| (at, bytes)))
            .collect();
        l.defer_host(move || transforms_checked(&kept));
    }
}

#[cfg(feature = "diagnostics")]
fn transforms_checked(kept: &[(u64, [u32; 12])]) {
    for &(at, bytes) in kept {
        let mut now = [0u32; 12];
        // SAFETY: plain 48-byte buffer.
        let to = unsafe { std::slice::from_raw_parts_mut(now.as_mut_ptr().cast::<u8>(), 48) };
        let i = if !crate::host::read_into(at as *const u8, to) {
            T_UNREADABLE
        } else if now != bytes {
            T_CHANGED
        } else {
            T_SAME
        };
        TRANSFORM_CHECK[i].fetch_add(1, Ordering::Relaxed);
    }
}

#[cfg(feature = "diagnostics")]
static TRANSFORM_CHECK: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
#[cfg(feature = "diagnostics")]
const T_SAME: usize = 0;
#[cfg(feature = "diagnostics")]
const T_CHANGED: usize = 1;
#[cfg(feature = "diagnostics")]
const T_UNREADABLE: usize = 2;

fn record(list: usize, jobs: Vec<Job>, copies: CopyList, rehydrate: bool) {
    if jobs.is_empty() {
        return;
    }
    let Some(ready) = made() else { return };
    let ok = crate::list::external(
        list as crate::object::This,
        Box::new(move |l: &HostList| -> bool {
            for (copy, at, len) in &copies {
                copy.refresh(l, *at, *len);
            }
            record_jobs(ready, l, jobs, rehydrate)
        }),
    );
    if !ok {
        C[C_NO_LIST].fetch_add(1, Ordering::Relaxed);
    }
}

#[inline]
fn next_indexed<'a, T>(items: &'a [(usize, T)], cursor: &mut usize, index: usize) -> Option<&'a T> {
    while items.get(*cursor).is_some_and(|(at, _)| *at < index) {
        *cursor += 1;
    }
    let (at, item) = items.get(*cursor)?;
    if *at != index {
        return None;
    }
    *cursor += 1;
    Some(item)
}

const ALLOW_UPDATE: u32 =
    D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_UPDATE.0 as u32;

/// Returns the compatible standing structure for an in-place `PERFORM_UPDATE`
/// job before the batch records any builds (`None` for full builds or when an
/// earlier job in the same call already targets `source_addr`).
fn standing<'a>(
    m: Option<&'a BTreeMap<u64, Structure>>,
    jobs: &[Job],
    index: usize,
) -> Option<&'a Structure> {
    let j = jobs.get(index)?;
    if j.flags & 0x20 == 0 {
        return None;
    }
    let source_addr = if j.source != 0 { j.source } else { j.dest };
    if jobs[..index].iter().any(|earlier| earlier.dest == source_addr) {
        return None;
    }
    let s = m?.get(&source_addr)?;
    let sig = geom_signature(j.top, j.count, &j.geometries);
    update_compatible((s.top, s.updatable, s.build_flags, s.geom_sig), j.top, j.flags, sig)
        .then_some(s)
}

/// Only a full build with `ALLOW_COMPACTION` can emit a compacted size
/// (VODKA #669). Lazily allocates the batch's post-build buffer on first need
/// and remembers allocation failure so one batch attempts it at most once.
fn compaction_buffer<T>(
    post: &std::cell::OnceCell<Option<T>>,
    flags: u32,
    allocate: impl FnOnce() -> Option<T>,
) -> Option<&T> {
    if flags & ALLOW_COMPACTION == 0 {
        return None;
    }
    post.get_or_init(allocate).as_ref()
}

fn record_jobs(ready: &Ready, l: &HostList, mut jobs: Vec<Job>, rehydrate: bool) -> bool {
    #[cfg(feature = "tracy")]
    let _zone = victory_tracy::zone!("ray tracing: host structure builds recorded");
    let Ok(l4) = l.list.cast::<ID3D12GraphicsCommandList4>() else {
        return false;
    };
    place_transforms(l, &mut jobs);
    if jobs.is_empty() {
        return false;
    }
    // An update of a bottom level whose full build kept its decoded indices
    // reuses them directly ([`Kept`]) and skips the `DECODE` compute pass.
    {
        let m = map_read();
        for i in 0..jobs.len() {
            let s = standing(m.as_ref(), &jobs, i);
            let kept = s.and_then(|s| s.indices.clone()).filter(|k| {
                !jobs[i].decodes.is_empty() && k.takes(&jobs[i].decodes)
            });
            jobs[i].kept = kept;
        }
    }
    for job in &mut jobs {
        let Some(kept) = job.kept.clone() else {
            continue;
        };
        for &(g, at, ..) in &kept.at {
            job.geometries[g].Anonymous.Triangles.IndexBuffer = at;
        }
        l.keep(&kept.resource);
        C[C_DECODES_KEPT].fetch_add(kept.at.len() as u64, Ordering::Relaxed);
    }
    // A full build of an `ALLOW_UPDATE` BLAS decodes its packed indices into a
    // dedicated UAV buffer retained on `Structure.indices` for subsequent
    // `PERFORM_UPDATE` refits; all other decoded indices and quantised
    // positions share one per-call buffer held only by the list.
    let index_len = |j: &Job| j.decodes.iter().map(|d| decoded_indices(d.2)).sum::<u64>();
    let keeps = |j: &Job| {
        j.kept.is_none() && !j.top && j.flags & ALLOW_UPDATE != 0 && !j.decodes.is_empty()
    };
    let keeping: u64 = jobs.iter().filter(|j| keeps(j)).map(index_len).sum();
    let kept_out = (keeping > 0)
        .then(|| buffer(keeping, D3D12_RESOURCE_STATE_UNORDERED_ACCESS))
        .flatten();
    if let Some(k) = &kept_out {
        crate::host::name(k, || "host ray tracing: kept decoded indices".into());
    }
    let in_call = |j: &Job| j.kept.is_none() && !(kept_out.is_some() && keeps(j));
    let decoded: u64 = jobs
        .iter()
        .map(|j| {
            let indices = if in_call(j) { index_len(j) } else { 0 };
            indices
                + j.positions
                    .iter()
                    .map(|p| (u64::from(p.2) * 12).next_multiple_of(256))
                    .sum::<u64>()
        })
        .sum();
    let out = (decoded > 0)
        .then(|| buffer(decoded, D3D12_RESOURCE_STATE_UNORDERED_ACCESS))
        .flatten();
    if let Some(o) = &out {
        crate::host::name(o, || "host ray tracing: decoded inputs".into());
    }
    let has_instances = jobs.iter().any(|j| j.instances.is_some());
    if decoded > 0 || keeping > 0 || has_instances {
        // Ensure earlier compute writes (e.g. skinning or instance generation) on this
        // list are visible before our decode/instance passes read them.
        // SAFETY: open list.
        unsafe { l.list.ResourceBarrier(&[uav_barrier_all()]) };
    }
    let mut passes = false;
    let mut written: Vec<ID3D12Resource> = Vec::new();
    let mut instances_ran = false;
    if decoded > 0 && out.is_none() {
        let mut dropped = Vec::new();
        {
            let mut m = map();
            jobs.retain(|j| {
                if (!in_call(j) || j.decodes.is_empty()) && j.positions.is_empty() {
                    return true;
                }
                if let Some(old) = m.as_mut().and_then(|m| gone(m, j.dest)) {
                    dropped.push(old);
                }
                false
            });
        }
        drop(dropped);
    }
    // SAFETY: live buffers.
    let mut call = out.as_ref().map(|o| (unsafe { o.GetGPUVirtualAddress() }, 0u64));
    // SAFETY: live buffer.
    let mut own = kept_out
        .as_ref()
        .map(|o| (unsafe { o.GetGPUVirtualAddress() }, 0u64));
    if jobs.iter().any(|j| j.kept.is_none() && !j.decodes.is_empty()) {
        ready.decode.bind(l);
        passes = true;
    }
    for job in &mut jobs {
        if job.kept.is_some() {
            continue;
        }
        let keep = kept_out.is_some() && keeps(job);
        let mut at_kept = Vec::new();
        for &(g, (source, bias), triangles, swap, vertex_count, ib_bytes) in &job.decodes {
            let Some((base, at)) = (if keep { own.as_mut() } else { call.as_mut() }) else {
                break;
            };
            let to = *base + *at;
            // SAFETY: open list and live buffers.
            unsafe {
                let constants = [triangles, u32::from(swap), bias as u32, vertex_count, ib_bytes];
                l.list
                    .SetComputeRoot32BitConstants(0, 5, constants.as_ptr().cast(), 0);
                l.list.SetComputeRootShaderResourceView(1, source);
                l.list.SetComputeRootUnorderedAccessView(2, to);
                l.list.Dispatch(triangles.div_ceil(2).div_ceil(64).max(1), 1, 1);
                job.geometries[g].Anonymous.Triangles.IndexBuffer = to;
            }
            *at += decoded_indices(triangles);
            at_kept.push((g, to, triangles, swap));
            C[C_DECODED].fetch_add(1, Ordering::Relaxed);
        }
        if keep && let Some(resource) = &kept_out {
            job.kept = Some(Arc::new(Kept {
                resource: resource.clone(),
                at: at_kept,
            }));
        }
    }
    if let Some((base, at)) = call.as_mut() {
        if jobs.iter().any(|j| !j.positions.is_empty()) {
            ready.positions.bind(l);
            passes = true;
        }
        for job in &mut jobs {
            for &(g, (source, bias), vertices, stride) in &job.positions {
                // SAFETY: open list and live buffers.
                unsafe {
                    let constants = [vertices, stride, bias as u32, 0];
                    l.list
                        .SetComputeRoot32BitConstants(0, 4, constants.as_ptr().cast(), 0);
                    l.list.SetComputeRootShaderResourceView(1, source);
                    l.list.SetComputeRootUnorderedAccessView(2, *base + *at);
                    l.list.Dispatch(vertices.div_ceil(64).max(1), 1, 1);
                    job.geometries[g].Anonymous.Triangles.VertexBuffer.StartAddress = *base + *at;
                }
                *at += (u64::from(vertices) * 12).next_multiple_of(256);
                C[C_POSITIONS].fetch_add(1, Ordering::Relaxed);
                C[C_POSITION_VERTICES].fetch_add(u64::from(vertices), Ordering::Relaxed);
            }
        }
    }
    written.extend(out.into_iter().chain(kept_out));
    let mut tables: Vec<(usize, (ID3D12Resource, Arc<Holds>))> = Vec::new();
    for (k, job) in jobs.iter().enumerate() {
        let Some((source, bias)) = job.instances else { continue };
        let Some(out) = buffer(u64::from(job.count) * 64, D3D12_RESOURCE_STATE_UNORDERED_ACCESS) else {
            continue;
        };
        crate::host::name(&out, || "host ray tracing: rewritten instances".into());
        let live = live();
        let holds = live.holds.clone();
        let table_gpu = if let Some(gpu) = &live.gpu {
            l.hold(Box::new(gpu.slab.clone()));
            gpu.table_gpu
        } else {
            let table = &live.table;
            let bytes = (table.len() as u64 * 8).max(16);
            let Some((gpu, data)) = l.scratch(bytes) else { continue };
            // SAFETY: `bytes` of list upload scratch live until reset.
            unsafe {
                std::ptr::copy_nonoverlapping(table.as_ptr().cast::<u8>(), data, table.len() * 8);
            }
            gpu
        };
        ready.instances.bind(l);
        #[cfg(feature = "diagnostics")]
        count_instances(&job.described, &live.table);
        // SAFETY: open list and live buffers.
        unsafe {
            let constants = [job.count, live.entries, bias, 0];
            l.list
                .SetComputeRoot32BitConstants(0, 4, constants.as_ptr().cast(), 0);
            l.list.SetComputeRootShaderResourceView(1, source - u64::from(bias));
            l.list.SetComputeRootShaderResourceView(2, table_gpu);
            l.list
                .SetComputeRootUnorderedAccessView(3, out.GetGPUVirtualAddress());
            l.list.SetComputeRootUnorderedAccessView(
                4,
                ready.counts_gpu + u64::from(victory_shader::emit::sites::RT_COUNTS) * 4,
            );
            l.list.Dispatch(job.count.div_ceil(64).max(1), 1, 1);
        }
        l.keep(&ready.counts);
        passes = true;
        instances_ran = true;
        tables.push((k, (out.clone(), holds)));
        written.push(out);
    }
    if !written.is_empty() {
        let mut barriers = Vec::with_capacity(written.len() + usize::from(instances_ran));
        if instances_ran {
            barriers.push(uav_barrier(&ready.counts));
        }
        barriers.extend(written.iter().map(|w| {
            transition(
                w,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
            )
        }));
        // SAFETY: open list; all `written` buffers are in UNORDERED_ACCESS.
        unsafe { l.list.ResourceBarrier(&barriers) };
        for w in &written {
            l.keep(w);
        }
    }
    let mut descs = Vec::new();
    let mut build_memory: Vec<(u64, u64, u64)> = Vec::new();
    let mut build_resources: Vec<ID3D12Resource> = Vec::new();
    let mut scratch_len = 0u64;
    let compactable = jobs.iter().filter(|j| j.flags & ALLOW_COMPACTION != 0).count() as u64;
    let post: std::cell::OnceCell<Option<Arc<PostBuild>>> = std::cell::OnceCell::new();
    let mut slots = 0u32;
    let mut dropped_structures = Vec::new();
    {
        let mut table_cursor = 0;
        for (k, job) in jobs.iter_mut().enumerate() {
            let instances = next_indexed(&tables, &mut table_cursor, k);
            if job.top && job.count > 0 && instances.is_none() {
                Refusal::NoCopy.count();
                if let Some(old) = map().as_mut().and_then(|m| gone(m, job.dest)) {
                    dropped_structures.push(old);
                }
                continue;
            }
            let source_addr = if job.source != 0 { job.source } else { job.dest };
            let (mapped_dest, mapped_src) = {
                let m = map_read();
                let snap = |addr: u64| {
                    m.as_ref().and_then(|m| m.get(&addr)).map(|s| {
                        (
                            s.top,
                            s.updatable,
                            s.size,
                            s.resource.clone(),
                            s.gpu,
                            s.lease.clone(),
                            s.build_flags,
                            s.geom_sig,
                        )
                    })
                };
                let d = snap(job.dest);
                let s = if source_addr == job.dest { d.clone() } else { snap(source_addr) };
                (d, s)
            };
            let mut flags = job.flags;
            let geom_sig = geom_signature(job.top, job.count, &job.geometries);
            let update = flags & 0x20 != 0;
            let valid_src = mapped_src
                .as_ref()
                .filter(|s| update_compatible((s.0, s.1, s.6, s.7), job.top, flags, geom_sig));
            if update && valid_src.is_none() {
                C[C_UPDATE_WITHOUT].fetch_add(1, Ordering::Relaxed);
                flags &= !0x20;
            }
            let updating = flags & 0x20 != 0;
            if updating {
                // In-place AS updates must not re-flag ALLOW_COMPACTION or emit post-build
                // compacted-size queries on NVIDIA, avoiding Xid 109 / 10s hangs.
                flags &= !ALLOW_COMPACTION;
            }
            // SAFETY: live instance buffer.
            let instance_descs = instances.map_or(0, |t| unsafe { t.0.GetGPUVirtualAddress() });
            let inputs = host_inputs(job.top, flags, job.count, &job.geometries, instance_descs);
            let info = job.info;
            let target_size = if updating {
                valid_src.map_or(info.ResultDataMaxSizeInBytes, |s| s.2)
            } else {
                info.ResultDataMaxSizeInBytes
            };
            let placed = match &job.block {
                Some(block) => Some((block.0.clone(), job.dest, None, target_size)),
                None => {
                    let reuse = mapped_dest
                        .filter(|s| s.0 == job.top && s.2 >= target_size && s.5.is_some())
                        .map(|s| (s.3, s.4, s.5, s.2));
                    match reuse {
                        Some(existing) => {
                            C[C_IN_PLACE].fetch_add(1, Ordering::Relaxed);
                            Some(existing)
                        }
                        None => Lease::take(target_size).map(|lease| {
                            let (res, gpu, len) = (lease.resource.clone(), lease.gpu, lease.len);
                            (res, gpu, Some(Arc::new(lease)), len)
                        }),
                    }
                }
            };
            let mut m = map();
            let m = m.get_or_insert_with(BTreeMap::new);
            let Some((resource, gpu, lease, stored_size)) = placed else {
                if let Some(old) = gone(m, job.dest) {
                    dropped_structures.push(old);
                }
                continue;
            };
            let source_gpu = if updating {
                let src = valid_src.expect("checked above");
                l.keep(&src.3);
                collect_build_resource(&mut build_resources, &src.3);
                if let Some(src_lease) = &src.5 {
                    l.hold(Box::new(src_lease.clone()));
                }
                src.4
            } else {
                0
            };
            let need = if updating {
                info.UpdateScratchDataSizeInBytes
            } else {
                info.ScratchDataSizeInBytes
            };
            let scratch_at = scratch_len;
            let scratch_need = need.max(256).next_multiple_of(256);
            scratch_len += scratch_need;
            build_memory.push((scratch_at, scratch_need, stored_size));
            l.keep(&resource);
            collect_build_resource(&mut build_resources, &resource);
            if let Some(lease) = &lease {
                l.hold(Box::new(lease.clone()));
            }
            let holds = instances.map(|t| t.1.clone());
            if let Some(h) = &holds {
                keep_holds(l, h);
            }
            let slot = compaction_buffer(&post, flags, || {
                (compactable > 0).then(|| post_build(compactable)).flatten()
            })
            .map(|p| {
                slots += 1;
                (p.clone(), slots - 1)
            });
            let at = slot.as_ref().map(|s| s.1);
            if updating && m.get(&source_addr).is_some_and(Structure::resized) {
                C[C_UPDATE_RESIZED].fetch_add(1, Ordering::Relaxed);
            }
            let (compacted, updated, prev_compactable) = if updating {
                let prev = m.get(&source_addr);
                (
                    prev.and_then(|s| s.compacted.clone()),
                    slot,
                    prev.is_some_and(|s| s.compactable),
                )
            } else {
                (slot, None, false)
            };
            let stored_compactable = compactable_after_build(flags, updating, prev_compactable);
            let title_extent = if rehydrate { 1 } else { target_size.max(1) };
            dropped_structures.extend(put(
                m,
                job.dest,
                Structure {
                    resource,
                    gpu,
                    size: stored_size,
                    title_extent,
                    lease,
                    top: job.top,
                    updatable: flags & 0x1 != 0,
                    build_flags: flags & !0x20,
                    geom_sig,
                    holds,
                    compactable: stored_compactable,
                    compacted,
                    updated,
                    indices: job.kept.clone(),
                },
            ));
            descs.push((
                D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
                    DestAccelerationStructureData: gpu,
                    Inputs: inputs,
                    SourceAccelerationStructureData: source_gpu,
                    ScratchAccelerationStructureData: 0,
                },
                k,
                at,
            ));
            let counter = match (rehydrate, job.top, updating) {
                (true, ..) => C_REHYDRATES,
                (_, true, _) => C_TOPS,
                (_, _, true) => C_UPDATES,
                _ => C_BUILDS,
            };
            C[counter].fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            if job.top {
                let described = Arc::new(std::mem::take(&mut job.described));
                with_diag(&TOPS, |t| {
                    let builds = t.entry(job.dest).or_default();
                    builds.push_front(described);
                    builds.truncate(KEPT_BUILDS);
                });
            } else {
                let how = match (rehydrate, updating, job.flags & 0x20 != 0) {
                    (true, ..) => "rehydrated",
                    (_, true, _) => "updated",
                    (_, false, true) => "built (update without structure)",
                    _ => "built",
                };
                let geometries = job
                    .geometries
                    .iter()
                    .enumerate()
                    .map(|(g, d)| {
                        // SAFETY: triangle descriptions (`geometry` makes only those).
                        let t = unsafe { d.Anonymous.Triangles };
                        Geometry {
                            vertex_format: t.VertexFormat.0 as u32,
                            stride: t.VertexBuffer.StrideInBytes,
                            vertices: t.VertexCount,
                            index_format: t.IndexFormat.0 as u32,
                            indices: t.IndexCount,
                            transform: t.Transform3x4 != 0,
                            packed: job.decodes.iter().any(|x| x.0 == g),
                            quantised: job.positions.iter().any(|x| x.0 == g),
                            opaque: d.Flags.0 & 1 != 0,
                            source: job.sources[g],
                        }
                    })
                    .collect();
                with_diag(&MADE, |md| {
                    md.insert(
                        job.dest,
                        Made {
                            how: how.to_owned(),
                            geometries,
                        },
                    );
                });
            }
        }
    }
    drop(dropped_structures);
    let post = post.into_inner().flatten();
    if descs.is_empty() {
        return passes;
    }
    SCRATCH_MOST.fetch_max(scratch_len, Ordering::Relaxed);
    let Some(scratch) = buffer(scratch_len.max(256), D3D12_RESOURCE_STATE_UNORDERED_ACCESS) else {
        let mut dropped = Vec::new();
        {
            let mut m = map();
            for (_, k, _) in &descs {
                if let Some(old) = m.as_mut().and_then(|m| gone(m, jobs[*k].dest)) {
                    dropped.push(old);
                }
            }
        }
        drop(dropped);
        return passes;
    };
    crate::host::name(&scratch, || "host ray tracing: build scratch".into());
    // SAFETY: live scratch buffer.
    let base = unsafe { scratch.GetGPUVirtualAddress() };
    let mut before = uav_barriers_or_global(build_resources.iter().chain(std::iter::once(&scratch)));
    if let Some(p) = &post {
        before.push(transition(
            &p.resource,
            D3D12_RESOURCE_STATE_COMMON,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        ));
    }
    // SAFETY: open list; post-build buffer is freshly created in COMMON.
    unsafe { l4.ResourceBarrier(&before) };
    // SAFETY: open list; all structures, inputs, transforms, scratch, and post-build
    // buffers remain alive on `l` until reset; `jobs` lives through the call.
    unsafe {
        let post_gpu = post.as_ref().map_or(0, |p| p.resource.GetGPUVirtualAddress());
        let mut batch = (descs.len() > 1).then(BuildBatch::default);
        for ((desc, k, slot), &(offset, scratch_size, result_size)) in descs.iter_mut().zip(&build_memory) {
            desc.ScratchAccelerationStructureData = base + offset;
            if batch.as_mut().is_some_and(|batch| {
                batch.push(
                    jobs[*k].top,
                    desc.DestAccelerationStructureData,
                    result_size,
                    desc.ScratchAccelerationStructureData,
                    scratch_size,
                )
            }) {
                l4.ResourceBarrier(&uav_barriers_or_global(
                    build_resources.iter().chain(std::iter::once(&scratch)),
                ));
            }
            let info = slot.map(|s| D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_DESC {
                DestBuffer: post_gpu + 8 * u64::from(s),
                InfoType: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_COMPACTED_SIZE,
            });
            l4.BuildRaytracingAccelerationStructure(desc, info.as_ref().map(std::slice::from_ref));
        }
        let after = uav_barriers_or_global(
            build_resources
                .iter()
                .chain(std::iter::once(&scratch))
                .chain(post.iter().map(|p| &p.resource)),
        );
        l4.ResourceBarrier(&after);
    }
    give_sizes(l, post.as_ref(), &jobs, &descs);
    l.keep(&scratch);
    drop(jobs);
    passes
}

/// Builds at one level can overlap while both results and scratch are disjoint.
/// A TLAS can read any mapped BLAS, so switching levels flushes the batch with
/// a scoped UAV barrier before TLAS builds begin.
#[derive(Default)]
struct BuildBatch {
    top: Option<bool>,
    results: BTreeMap<u64, u64>,
    scratch: BTreeMap<u64, u64>,
}

impl BuildBatch {
    /// Adds a build and returns `true` when a UAV barrier must precede it.
    fn push(&mut self, top: bool, dest: u64, result_size: u64, scratch: u64, scratch_size: u64) -> bool {
        let dest_end = dest.saturating_add(result_size.max(1));
        let scratch_end = scratch.saturating_add(scratch_size.max(1));
        let overlaps = |ranges: &BTreeMap<u64, u64>, at, end| {
            ranges.range(..end).next_back().is_some_and(|(_, &last_end)| at < last_end)
        };
        let barrier = self.top.is_some_and(|old| old != top)
            || overlaps(&self.results, dest, dest_end)
            || overlaps(&self.scratch, scratch, scratch_end);
        if barrier {
            self.results.clear();
            self.scratch.clear();
        }
        self.top = Some(top);
        self.results.insert(dest, dest_end);
        self.scratch.insert(scratch, scratch_end);
        barrier
    }
}

fn collect_build_resource(resources: &mut Vec<ID3D12Resource>, resource: &ID3D12Resource) {
    if resources.iter().all(|r| r.as_raw() != resource.as_raw()) {
        resources.push(resource.clone());
    }
}

fn scoped_uav_barriers<'a>(resources: impl IntoIterator<Item = &'a ID3D12Resource>) -> Vec<D3D12_RESOURCE_BARRIER> {
    let mut seen: Vec<*mut core::ffi::c_void> = Vec::new();
    let mut barriers = Vec::new();
    for resource in resources {
        let ptr = resource.as_raw();
        if !seen.contains(&ptr) {
            seen.push(ptr);
            barriers.push(uav_barrier(resource));
        }
    }
    barriers
}

fn uav_barriers_or_global<'a>(resources: impl IntoIterator<Item = &'a ID3D12Resource>) -> Vec<D3D12_RESOURCE_BARRIER> {
    let barriers = scoped_uav_barriers(resources);
    if barriers.is_empty() {
        vec![uav_barrier_all()]
    } else {
        barriers
    }
}

const ALLOW_COMPACTION: u32 = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_COMPACTION.0 as u32;

fn post_build(qwords: u64) -> Option<Arc<PostBuild>> {
    let (resource, data) = host()?.shared_buffer(qwords * 8).or_else(|| {
        C[C_NO_MEMORY].fetch_add(1, Ordering::Relaxed);
        None
    })?;
    crate::host::name(&resource, || "host ray tracing: compacted sizes".into());
    // SAFETY: mapping of `qwords * 8` bytes.
    unsafe { std::ptr::write_bytes(data, 0, qwords as usize * 8) };
    Some(Arc::new(PostBuild { resource, data }))
}

/// Defers compacted-size writes into title memory once `l` completes, and remembers
/// each staging slot in [`SLOTS`] so [`size_copied`] intercepts title readback copies.
fn give_sizes(
    l: &HostList,
    post: Option<&Arc<PostBuild>>,
    jobs: &[Job],
    descs: &[(D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC, usize, Option<u32>)],
) {
    if let Some(post) = post {
        l.keep(&post.resource);
    }
    for (_, k, slot) in descs {
        let job = &jobs[*k];
        if job.posts.is_empty() {
            continue;
        }
        let (Some(post), Some(slot)) = (post, slot) else {
            let why = if job.flags & ALLOW_COMPACTION == 0 {
                C_POST_UNFLAGGED
            } else {
                C_POST_NO_BUFFER
            };
            C[why].fetch_add(job.posts.len() as u64, Ordering::Relaxed);
            continue;
        };
        let from = post.data as usize + 8 * *slot as usize;
        for &dest in &job.posts {
            l.defer_write(dest as *mut u8, crate::queue::Written::Mapped(from), 8);
            l.hold(Box::new(post.clone()));
            let mut slots = SLOTS.lock().unwrap_or_else(|e| e.into_inner());
            if slots.len() >= SLOTS_CAP && !slots.contains_key(&dest) {
                slots.pop_first();
            }
            slots.insert(dest, (post.clone(), from));
            C[C_POST_GIVEN].fetch_add(1, Ordering::Relaxed);
        }
    }
}

// ---- precompiled compute passes ----

struct Pass {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
}

impl Pass {
    fn bind(&self, l: &HostList) {
        // SAFETY: open list; objects live for the process lifetime inside `Ready`.
        unsafe {
            l.list.SetComputeRootSignature(&self.root);
            l.list.SetPipelineState(&self.pso);
        }
    }
}

fn pass(device: &ID3D12Device, what: &str, source: &str) -> Option<Pass> {
    let bytes = match crate::host::compile(
        source,
        windows::core::s!("main"),
        windows::core::s!("cs_5_1"),
    ) {
        Ok(bytes) => bytes,
        Err(error) => {
            tracing::warn!(what, %error, "host ray tracing: compute pass failed to compile");
            return None;
        }
    };
    // SAFETY: compiled DXBC blob carries embedded `[RootSignature(RS)]` and lives through calls.
    let made = (|| -> windows::core::Result<Pass> {
        unsafe {
            let root: ID3D12RootSignature = device.CreateRootSignature(0, &bytes)?;
            let pso: ID3D12PipelineState =
                device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: bytes.as_ptr().cast(),
                        BytecodeLength: bytes.len(),
                    },
                    ..Default::default()
                })?;
            Ok(Pass { root, pso })
        }
    })();
    match made {
        Ok(pass) => Some(pass),
        Err(error) => {
            tracing::warn!(what, %error, "host ray tracing: compute pass pipeline creation failed");
            None
        }
    }
}

fn decoded_indices(triangles: u32) -> u64 {
    (u64::from(triangles.div_ceil(2)) * 12).next_multiple_of(256)
}

/// Decodes console packed index format 53 into `R16_UINT` indices (12 bytes per triangle pair).
/// Mirrors `shader_sources::RT_DECODE` byte-for-byte.
pub(crate) const DECODE: &str = r#"
#define RS "RootConstants(num32BitConstants=5, b0), SRV(t0), UAV(u0)"
cbuffer C : register(b0) { uint triangles; uint swap; uint bias; uint vertex_count; uint ib_bytes; };
ByteAddressBuffer ib : register(t0);
RWByteAddressBuffer outb : register(u0);
uint u16at(uint o) {
    uint a = bias + o;
    uint w = ib.Load(a & ~3u);
    return (w >> ((a & 2u) * 8u)) & 0xFFFFu;
}
uint3 corners(uint t, uint first, uint words, uint blocks, uint at) {
    if (t >= triangles || t >= words) return uint3(0u, 0u, 0u);
    uint tri = ib.Load(bias + first + 4u * t);
    uint id = tri >> 21;
    if (id >= blocks) return uint3(0u, 0u, 0u);
    uint2 rec = ib.Load2(bias + 12u + 16u * id);
    uint base = (((rec.x >> 14) & 1u) << 16) | (rec.y & 0xFFFFu);
    uint c0 = tri & 0x7Fu;
    uint c1 = (tri >> 7) & 0x7Fu;
    uint c2 = (tri >> 14) & 0x7Fu;
    if (swap != 0u) { uint c = c0; c0 = c2; c2 = c; }
    uint max_c = max(c0, max(c1, c2));
    uint max_off = 2u * (base + max_c);
    uint stream_bytes = ib_bytes - at;
    if (stream_bytes < 4u || (max_off & ~3u) > stream_bytes - 4u) return uint3(0u, 0u, 0u);
    uint3 v = uint3(u16at(at + 2u * (base + c0)), u16at(at + 2u * (base + c1)), u16at(at + 2u * (base + c2)));
    if (v.x >= vertex_count || v.y >= vertex_count || v.z >= vertex_count) {
        return uint3(0u, 0u, 0u);
    }
    return v;
}
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint p = id.x;
    if (2u * p >= triangles) return;
    uint blocks = ib.Load(bias) & 0x1FFFFu;
    uint words = ib.Load(bias + 4u);
    uint first = 12u + 16u * blocks;
    if (vertex_count == 0u || first > ib_bytes || words > ((ib_bytes - first) >> 2)) {
        outb.Store3(12u * p, uint3(0u, 0u, 0u));
        return;
    }
    uint at = first + 4u * words;
    uint3 a = corners(2u * p, first, words, blocks, at);
    uint3 b = corners(2u * p + 1u, first, words, blocks, at);
    outb.Store3(12u * p, uint3(a.x | (a.y << 16), a.z | (b.x << 16), b.y | (b.z << 16)));
}
"#;

/// Bytes of quantised vertex format 16's header preceding the vertex buffer.
const HEADER: u64 = 32;

#[cfg(feature = "diagnostics")]
fn quantised(header: &[u32; 8], d0: u32, d1: u32) -> [f64; 3] {
    let q = [d0 >> 8, ((d1 & 0xFFFF) << 8) | (d0 & 0xFF), d1 >> 16];
    let p: [f32; 3] =
        std::array::from_fn(|i| q[i] as f32 * f32::from_bits(header[4 + i]) + f32::from_bits(header[i]));
    let p = p.map(f64::from);
    match header[3] {
        0 => [p[2], p[1], p[0]],
        1 => [p[1], p[2], p[0]],
        _ => p,
    }
}

/// Decodes console quantised vertex format 16 into `R32G32B32_FLOAT`.
/// Mirrors `shader_sources::RT_POSITIONS` byte-for-byte.
pub(crate) const POSITIONS: &str = r#"
#define RS "RootConstants(num32BitConstants=4, b0), SRV(t0), UAV(u0)"
cbuffer C : register(b0) { uint vertices; uint stride; uint bias; uint unused; };
ByteAddressBuffer vb : register(t0);
RWByteAddressBuffer outb : register(u0);
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint v = id.x;
    if (v >= vertices) return;
    uint4 head = vb.Load4(bias);
    float3 offset = asfloat(head.xyz);
    float3 scale = asfloat(vb.Load3(bias + 16u));
    uint2 d = vb.Load2(bias + 32u + stride * v);
    float3 q = float3(float(d.x >> 8), float(((d.y & 0xFFFFu) << 8) | (d.x & 0xFFu)), float(d.y >> 16));
    float3 p = q * scale + offset;
    float3 o = head.w == 0u ? p.zyx : (head.w == 1u ? p.yzx : p);
    uint3 u = asuint(o);
    uint3 m = u & 0x7FFFFFFFu;
    // Map NaN, +/-Inf, or |coord| > 1e10 (0x501502F9) to quiet NaN (DXR inactive triangle).
    if (m.x > 0x501502F9u || m.y > 0x501502F9u || m.z > 0x501502F9u) {
        u = uint3(0x7FC00000u, 0x7FC00000u, 0x7FC00000u);
    }
    outb.Store3(12u * v, u);
}
"#;

/// Rewrites 64-byte TLAS instance descriptions: replaces title BLAS addresses with
/// host BLAS GPU virtual addresses, masks non-D3D12 instance flag bits, and zeroes
/// masks of instances naming missing BLASes (counting misses in `u1`).
/// Mirrors `shader_sources::RT_INSTANCES` byte-for-byte.
pub(crate) const INSTANCES: &str = r#"
#define RS "RootConstants(num32BitConstants=4, b0), SRV(t0), SRV(t1), UAV(u0), UAV(u1)"
cbuffer C : register(b0) { uint count; uint entries; uint bias; uint unused; };
ByteAddressBuffer src : register(t0);
ByteAddressBuffer table : register(t1);
RWByteAddressBuffer outb : register(u0);
RWByteAddressBuffer misses : register(u1);
bool before(uint2 a, uint2 b) { return a.y < b.y || (a.y == b.y && a.x < b.x); }
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint i = id.x;
    if (i >= count) return;
    uint at = bias + 64u * i;
    uint4 d0 = src.Load4(at);
    uint4 d1 = src.Load4(at + 16u);
    uint4 d2 = src.Load4(at + 32u);
    uint4 d3 = src.Load4(at + 48u);
    // Of the flags byte only the four D3D12 instance flags: the title's can hold 0xC0.
    d3.y &= 0x0FFFFFFFu;
    uint2 blas = d3.zw;
    if (blas.x != 0u || blas.y != 0u) {
        uint lo = 0u;
        uint hi = entries;
        while (lo < hi) {
            uint mid = (lo + hi) / 2u;
            if (before(table.Load2(16u * mid), blas)) lo = mid + 1u; else hi = mid;
        }
        bool found = false;
        uint2 found_gpu = uint2(0u, 0u);
        if (lo < entries) {
            uint4 entry = table.Load4(16u * lo);
            found = entry.x == blas.x && entry.y == blas.y;
            found_gpu = entry.zw;
        }
        if (found) {
            d3.zw = found_gpu;
        } else {
            d3.x &= 0x00FFFFFFu;
            d3.zw = uint2(0u, 0u);
            uint was;
            misses.InterlockedAdd(0, 1u, was);
        }
    }
    outb.Store4(64u * i, d0);
    outb.Store4(64u * i + 16u, d1);
    outb.Store4(64u * i + 32u, d2);
    outb.Store4(64u * i + 48u, d3);
}
"#;

// ---- diagnostics: hit sample verification & reporting ----

#[cfg(feature = "diagnostics")]
#[derive(Clone)]
struct Geometry {
    vertex_format: u32,
    stride: u64,
    vertices: u32,
    index_format: u32,
    indices: u32,
    transform: bool,
    packed: bool,
    quantised: bool,
    opaque: bool,
    source: Source,
}

#[cfg(feature = "diagnostics")]
#[derive(Clone, Copy)]
struct Source {
    vertices_at: u64,
    indices_at: u64,
    transform_at: u64,
    stride: u64,
    vertex_format: u32,
    index_format: u32,
    swap: bool,
    vertices: u32,
    indices: u32,
}

#[cfg(feature = "diagnostics")]
struct Made {
    how: String,
    geometries: Vec<Geometry>,
}

#[cfg(feature = "diagnostics")]
static MADE: Mutex<Option<HashMap<u64, Made>>> = Mutex::new(None);
#[cfg(feature = "diagnostics")]
static ENDED: Mutex<Option<HashMap<u64, ()>>> = Mutex::new(None);
#[cfg(feature = "diagnostics")]
static TOPS: Mutex<Option<HashMap<u64, std::collections::VecDeque<Arc<Vec<[u32; 16]>>>>>> = Mutex::new(None);
#[cfg(feature = "diagnostics")]
const KEPT_BUILDS: usize = 192;
#[cfg(feature = "diagnostics")]
static BOUND_TOPS: Mutex<Option<HashMap<(usize, u32), u64>>> = Mutex::new(None);
#[cfg(feature = "diagnostics")]
static NAMED_ENDED: AtomicU64 = AtomicU64::new(0);

#[cfg(feature = "diagnostics")]
const L_STRUCTURES: usize = 0;
#[cfg(feature = "diagnostics")]
const L_LEAVES: usize = 1;
#[cfg(feature = "diagnostics")]
const L_OPAQUE: usize = 2;
#[cfg(feature = "diagnostics")]
const L_LEAF_ONLY: usize = 3;
#[cfg(feature = "diagnostics")]
const L_GEOMETRY_ONLY: usize = 4;
#[cfg(feature = "diagnostics")]
const L_NO_GEOMETRY: usize = 5;
#[cfg(feature = "diagnostics")]
const L_UNREADABLE: usize = 6;
#[cfg(feature = "diagnostics")]
static LEAVES: [[AtomicU64; 7]; 2] = [const { [const { AtomicU64::new(0) }; 7] }; 2];
#[cfg(feature = "diagnostics")]
const MOST_LEAVES: u32 = 1 << 22;

#[cfg(feature = "diagnostics")]
fn with_diag<K, V, R>(m: &Mutex<Option<HashMap<K, V>>>, f: impl FnOnce(&mut HashMap<K, V>) -> R) -> R {
    f(m.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new))
}

#[cfg(feature = "diagnostics")]
fn count_instances(described: &[[u32; 16]], table: &[u64]) {
    let entries = table.len() / 2;
    let mut unnamed = Vec::new();
    for d in described {
        let bottom = u64::from(d[14]) | u64::from(d[15]) << 32;
        if bottom == 0 {
            continue;
        }
        let (mut lo, mut hi) = (0, entries);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if table[2 * mid] < bottom {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo >= entries || table[2 * lo] != bottom {
            unnamed.push(bottom);
        }
    }
    if !unnamed.is_empty() {
        let n = with_diag(&ENDED, |e| unnamed.iter().filter(|a| e.contains_key(a)).count());
        NAMED_ENDED.fetch_add(n as u64, Ordering::Relaxed);
    }
}

#[cfg(feature = "diagnostics")]
fn leaf_flags(job: &Job, desc: u64, cpu: u64, i: u64) {
    let add = |k: usize, v: u64| {
        for c in &LEAVES {
            c[k].fetch_add(v, Ordering::Relaxed);
        }
    };
    let geometry_opaque: Vec<bool> = job.geometries.iter().map(|g| g.Flags.0 & 1 != 0).collect();
    let source = read::<u64>(desc + 0x20).unwrap_or(0);
    let hdr = if cpu != 0 {
        read::<u64>(cpu + 8 * i).unwrap_or(0)
    } else {
        source
    };
    let Some(h) = read::<[u32; 14]>(hdr) else {
        add(L_UNREADABLE, 1);
        return;
    };
    let (leaves, base) = (h[3], h[13]);
    if source == 0 || leaves > MOST_LEAVES {
        add(L_UNREADABLE, 1);
        return;
    }
    let mut bytes = Vec::new();
    let (mut opaque, mut leaf_only, mut geometry_only, mut none) = (0u64, 0u64, 0u64, 0u64);
    for g in 0..leaves.div_ceil(2048) {
        let n = (leaves - g * 2048).min(2048) as usize;
        let at = source + u64::from(base) + u64::from(g) * 0x20000;
        bytes.resize(4 * n, 0);
        if !crate::host::read_into(at as *const u8, &mut bytes) {
            add(L_UNREADABLE, 1);
            return;
        }
        for l in 0..n {
            let geometry = u32::from_le_bytes([bytes[3 * l], bytes[3 * l + 1], bytes[3 * l + 2], 0]);
            let leaf = bytes[3 * n + l] & 1 != 0;
            opaque += u64::from(leaf);
            match geometry_opaque.get(geometry as usize) {
                None => none += 1,
                Some(&g) if g != leaf => {
                    if leaf {
                        leaf_only += 1;
                    } else {
                        geometry_only += 1;
                    }
                }
                Some(_) => {}
            }
        }
    }
    add(L_STRUCTURES, 1);
    add(L_LEAVES, u64::from(leaves));
    add(L_OPAQUE, opaque);
    add(L_LEAF_ONLY, leaf_only);
    add(L_GEOMETRY_ONLY, geometry_only);
    add(L_NO_GEOMETRY, none);
}

#[cfg(feature = "diagnostics")]
struct Found {
    top: u64,
    back: usize,
    with_id: usize,
    alike: bool,
    kept: usize,
    index: u32,
    bound: bool,
    d: [u32; 16],
}

#[cfg(feature = "diagnostics")]
impl Found {
    fn at(&self) -> String {
        format!(
            "{} of top level {:#x}{} ({} of its {} kept builds have that ID there{})",
            if self.back == 0 {
                "the last build".to_owned()
            } else {
                format!("{} builds before the last", self.back)
            },
            self.top,
            if self.bound { "" } else { ", not the one last bound to this view" },
            self.with_id,
            self.kept,
            if self.with_id < 2 {
                ""
            } else if self.alike {
                ", all with the same description"
            } else {
                ", not all with the same description"
            },
        )
    }
}

#[cfg(feature = "diagnostics")]
fn find(bound: Option<u64>, index: u32, id: u32) -> Option<Found> {
    with_diag(&TOPS, |m| {
        let mut others: Vec<u64> = m.keys().copied().filter(|&t| Some(t) != bound).collect();
        others.sort_unstable();
        bound.into_iter().chain(others).find_map(|top| {
            let builds = m.get(&top)?;
            let at = |b: &Arc<Vec<[u32; 16]>>| {
                b.get(index as usize)
                    .filter(|d| d[12] & 0xFF_FFFF == id)
                    .copied()
            };
            let (back, d) = builds.iter().enumerate().find_map(|(i, b)| at(b).map(|d| (i, d)))?;
            Some(Found {
                top,
                back,
                with_id: builds.iter().filter(|b| at(b).is_some()).count(),
                alike: builds.iter().filter_map(at).all(|other| other == d),
                kept: builds.len(),
                index,
                bound: Some(top) == bound,
                d,
            })
        })
    })
}

#[cfg(feature = "diagnostics")]
fn samples(counts: *mut u32, program: usize, hash: u64, n: usize, k: usize, label: &str) -> Vec<String> {
    use victory_shader::emit::sites::{SAMPLE_DWORDS, SAMPLE_SITES, SAMPLES_AT, SAMPLES_KEPT, SITE_SAMPLES};
    if n as u32 >= SAMPLE_SITES {
        return Vec::new();
    }
    let area = (SAMPLES_AT + n as u32 * SITE_SAMPLES) as usize;
    // SAFETY: `counts` maps `COUNTS_DWORDS` dwords; `area` lies within it.
    let dword = |i: usize| unsafe { counts.add(i).read_volatile() };
    let f = f32::from_bits;
    let bound = with_diag(&BOUND_TOPS, |m| m.get(&(program, k as u32)).copied());
    let mut lines = Vec::new();
    let mut named: Vec<(Found, u32)> = Vec::new();
    let first = area + 1;
    let seen = dword(area);
    let records = seen.min(SAMPLES_KEPT) as usize;
    if seen > 0 {
        lines.push(format!("    {hash:016x} {label}, committed hit: {seen} lanes, the first {records}:"));
    }
    for r in 0..records {
        let w: Vec<u32> = (0..SAMPLE_DWORDS as usize)
            .map(|i| dword(first + r * SAMPLE_DWORDS as usize + i))
            .collect();
        lines.push(format!(
            "      origin ({}, {}, {}) direction ({}, {}, {}) t min {} t max {}; query: t {} instance index {} ID {} \
             geometry {} primitive {} {} face",
            f(w[0]),
            f(w[1]),
            f(w[2]),
            f(w[3]),
            f(w[4]),
            f(w[5]),
            f(w[6]),
            f(w[7]),
            f(w[8]),
            w[9],
            w[10],
            w[11],
            w[12],
            if w[13] != 0 { "front" } else { "back" }
        ));
        let (index, id, geometry) = (w[9], w[10], w[11]);
        let Some(found) = find(bound, index, id) else {
            lines.push(format!(
                "        instance index {index} ID {id}: no kept build of a top level has that ID at that index"
            ));
            continue;
        };
        lines.push(format!("        instance index {index} ID {id}: {}; {}", found.at(), check(&found, &w)));
        if !named
            .iter()
            .any(|(n, g)| n.top == found.top && n.back == found.back && n.index == index && *g == geometry)
        {
            named.push((found, geometry));
        }
    }
    // SAFETY: reset sample counter for the next interval.
    unsafe { counts.add(area).write_volatile(0) };
    if named.is_empty() {
        return lines;
    }
    for (found, geometry) in named {
        let d = found.d;
        let bottom = u64::from(d[14]) | u64::from(d[15]) << 32;
        let Some(m) = with_diag(&MADE, |m| m.get(&bottom).map(|m| (m.how.clone(), m.geometries.clone()))) else {
            continue;
        };
        if let Some(g) = m.1.get(geometry as usize) {
            lines.push(format!(
                "        bottom level {bottom:#x} ({}, {} geoms) geom {geometry}: vf {} (q={}) stride {} verts {}, \
                 if {} (packed={}) indices {}, tf={}, opaque={}",
                m.0,
                m.1.len(),
                g.vertex_format,
                g.quantised,
                g.stride,
                g.vertices,
                g.index_format,
                g.packed,
                g.indices,
                g.transform,
                g.opaque,
            ));
        }
    }
    lines
}

#[cfg(feature = "diagnostics")]
fn check(found: &Found, w: &[u32]) -> String {
    let f = |i: usize| f64::from(f32::from_bits(w[i]));
    let (geometry, primitive) = (w[11], w[12]);
    let bottom = u64::from(found.d[14]) | u64::from(found.d[15]) << 32;
    let source = with_diag(&MADE, |m| {
        m.get(&bottom)
            .map(|m| m.geometries.get(geometry as usize).map(|g| g.source))
    });
    let source = match source {
        None => return format!("triangle: no host structure at {bottom:#x}"),
        Some(None) => return format!("triangle: geometry {geometry} out of range"),
        Some(Some(s)) => s,
    };
    let (indices, v) = match triangle(&source, primitive) {
        Ok(t) => t,
        Err(e) => return format!("triangle ({geometry}, {primitive}): {e}"),
    };
    let instance: [f64; 12] = std::array::from_fn(|i| f64::from(f32::from_bits(found.d[i])));
    let world = v.map(|p| apply(&instance, p));
    let (o, d, t_min, t_max) = ([f(0), f(1), f(2)], [f(3), f(4), f(5)], f(6), f(7));
    let cpu = match intersect(o, d, world) {
        None => "no intersection".to_owned(),
        Some((t, b1, b2, clockwise)) => {
            let front = clockwise ^ (det3(&instance) < 0.0) ^ (found.d[13] >> 24 & 2 != 0);
            format!(
                "t {t:.6}{} (bary {b1:.4}, {b2:.4}) {} face",
                if t < t_min || t > t_max { ", outside tmin..tmax" } else { "" },
                if front { "front" } else { "back" }
            )
        }
    };
    format!("indices {indices:?}; CPU: {cpu}; query: t {}", f32::from_bits(w[8]))
}

#[cfg(feature = "diagnostics")]
fn triangle(s: &Source, p: u32) -> Result<([u32; 3], [[f64; 3]; 3]), String> {
    let triangles = if s.index_format == 0 { s.vertices / 3 } else { s.indices / 3 };
    if p >= triangles {
        return Err(format!("primitive {p} >= {triangles}"));
    }
    let i: [u32; 3] = match s.index_format {
        0 => [3 * p, 3 * p + 1, 3 * p + 2],
        57 => read::<[u16; 3]>(s.indices_at + 6 * u64::from(p))
            .ok_or_else(|| "R16 indices unreadable".to_owned())?
            .map(u32::from),
        42 => read::<[u32; 3]>(s.indices_at + 12 * u64::from(p))
            .ok_or_else(|| "R32 indices unreadable".to_owned())?,
        53 => packed_tri(s, p)?,
        other => return Err(format!("index format {other} unsupported")),
    };
    let hdr = if s.vertex_format == 16 {
        let at = s.vertices_at.saturating_sub(HEADER);
        Some(read::<[u32; 8]>(at).ok_or_else(|| "format 16 header unreadable".to_owned())?)
    } else {
        None
    };
    let mut v = [[0.0; 3]; 3];
    for (c, &x) in i.iter().enumerate() {
        if x >= s.vertices {
            return Err(format!("vertex {x} >= {}", s.vertices));
        }
        let at = s.vertices_at + s.stride * u64::from(x);
        let mut b = [0u8; 12];
        if at == 0 || !crate::host::read_into(at as *const u8, &mut b[..vertex_bytes(s.vertex_format) as usize]) {
            return Err(format!("vertex {x} unreadable"));
        }
        v[c] = match &hdr {
            Some(h) => {
                let d0 = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                let d1 = u32::from_le_bytes([b[4], b[5], b[6], b[7]]);
                quantised(h, d0, d1)
            }
            None => position(s.vertex_format, &b).ok_or_else(|| format!("vertex format {}", s.vertex_format))?,
        };
    }
    if s.transform_at != 0 {
        let t = read::<[f32; 12]>(s.transform_at).ok_or_else(|| "transform unreadable".to_owned())?;
        let m = t.map(f64::from);
        v = v.map(|x| apply(&m, x));
    }
    Ok((i, v))
}

#[cfg(feature = "diagnostics")]
fn packed_tri(s: &Source, p: u32) -> Result<[u32; 3], String> {
    let ib = s.indices_at;
    let [head, words] = read::<[u32; 2]>(ib).ok_or_else(|| "packed header unreadable".to_owned())?;
    if p >= words {
        return Err(format!("primitive {p} >= {words}"));
    }
    let first = ib + 12 + 16 * u64::from(head & 0x1_FFFF);
    let tri = read::<u32>(first + 4 * u64::from(p)).ok_or_else(|| "packed tri unreadable".to_owned())?;
    let record = read::<[u32; 2]>(ib + 12 + 16 * u64::from(tri >> 21))
        .ok_or_else(|| "packed record unreadable".to_owned())?;
    let base = u64::from((((record[0] >> 14) & 1) << 16) | (record[1] & 0xFFFF));
    let at = first + 4 * u64::from(words);
    let mut c = [tri & 0x7F, (tri >> 7) & 0x7F, (tri >> 14) & 0x7F];
    if s.swap {
        c.swap(0, 2);
    }
    let mut out = [0u32; 3];
    for (k, corner) in c.into_iter().enumerate() {
        out[k] = u32::from(
            read::<u16>(at + 2 * (base + u64::from(corner)))
                .ok_or_else(|| "packed corner unreadable".to_owned())?,
        );
    }
    Ok(out)
}

#[cfg(feature = "diagnostics")]
fn position(format: u32, b: &[u8; 12]) -> Option<[f64; 3]> {
    let u16at = |i: usize| u16::from_le_bytes([b[2 * i], b[2 * i + 1]]);
    let float = |i: usize| f64::from(f32::from_le_bytes([b[4 * i], b[4 * i + 1], b[4 * i + 2], b[4 * i + 3]]));
    let float16 = |i: usize| half(u16at(i));
    let unorm16 = |i: usize| f64::from(u16at(i)) / 65535.0;
    let snorm16 = |i: usize| (f64::from(u16at(i) as i16) / 32767.0).max(-1.0);
    let unorm8 = |i: usize| f64::from(b[i]) / 255.0;
    let snorm8 = |i: usize| (f64::from(b[i] as i8) / 127.0).max(-1.0);
    let (n, c): (usize, &dyn Fn(usize) -> f64) = match format {
        6 => (3, &float),
        10 => (3, &float16),
        34 => (2, &float16),
        13 => (3, &snorm16),
        37 => (2, &snorm16),
        11 => (3, &unorm16),
        35 => (2, &unorm16),
        28 => (3, &unorm8),
        49 => (2, &unorm8),
        31 => (3, &snorm8),
        51 => (2, &snorm8),
        24 => {
            let w = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
            return Some([0, 10, 20].map(|s| f64::from((w >> s) & 0x3FF) / 1023.0));
        }
        _ => return None,
    };
    Some(std::array::from_fn(|i| if i < n { c(i) } else { 0.0 }))
}

#[cfg(feature = "diagnostics")]
fn half(h: u16) -> f64 {
    let sign = if h & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exponent = i32::from((h >> 10) & 0x1F);
    let mantissa = f64::from(h & 0x3FF);
    sign * match exponent {
        0 => mantissa * 2f64.powi(-24),
        31 if mantissa == 0.0 => f64::INFINITY,
        31 => f64::NAN,
        e => (1.0 + mantissa / 1024.0) * 2f64.powi(e - 15),
    }
}

#[cfg(feature = "diagnostics")]
fn apply(m: &[f64; 12], p: [f64; 3]) -> [f64; 3] {
    std::array::from_fn(|r| m[4 * r] * p[0] + m[4 * r + 1] * p[1] + m[4 * r + 2] * p[2] + m[4 * r + 3])
}

#[cfg(feature = "diagnostics")]
fn det3(m: &[f64; 12]) -> f64 {
    dot([m[0], m[1], m[2]], cross([m[4], m[5], m[6]], [m[8], m[9], m[10]]))
}

#[cfg(feature = "diagnostics")]
fn sub(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

#[cfg(feature = "diagnostics")]
fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

#[cfg(feature = "diagnostics")]
fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

#[cfg(feature = "diagnostics")]
fn intersect(o: [f64; 3], d: [f64; 3], v: [[f64; 3]; 3]) -> Option<(f64, f64, f64, bool)> {
    let (e1, e2) = (sub(v[1], v[0]), sub(v[2], v[0]));
    let p = cross(d, e2);
    let det = dot(e1, p);
    if det == 0.0 {
        return None;
    }
    let s = sub(o, v[0]);
    let b1 = dot(s, p) / det;
    let q = cross(s, e1);
    let b2 = dot(d, q) / det;
    if !(0.0..=1.0).contains(&b1) || b2 < 0.0 || b1 + b2 > 1.0 {
        return None;
    }
    Some((dot(e2, q) / det, b1, b2, det > 0.0))
}

#[cfg(feature = "diagnostics")]
static LAST: Mutex<Vec<u32>> = Mutex::new(Vec::new());
#[cfg(feature = "diagnostics")]
static FAILURES_SEEN: AtomicU64 = AtomicU64::new(0);

/// Periodic diagnostics report for host ray tracing (called from `copystat::log` when hooked).
#[cfg(feature = "diagnostics")]
pub(crate) fn report(frames: f64) {
    let c: Vec<u64> = C.iter().map(|v| v.swap(0, Ordering::Relaxed)).collect();
    let pc: Vec<Vec<u64>> = P
        .iter()
        .map(|p| p.iter().map(|v| v.swap(0, Ordering::Relaxed)).collect())
        .collect();
    let per = |i: usize| c[i] as f64 / frames;
    let tier = TIER.load(Ordering::Relaxed);
    let Some(ready) = made() else {
        tracing::debug!(
            "  host ray tracing: not running (hooked {}, tier {}.{}); console prebuilds/frame {:.2}",
            crate::bvh::hooked(),
            tier / 10,
            tier % 10,
            per(C_PREBUILD_CONSOLE),
        );
        return;
    };
    let (alive, bytes, tops) = map_read().as_ref().map_or((0, 0, 0), |m| {
        (
            m.len(),
            m.values().map(|s| s.size).sum::<u64>(),
            m.values().filter(|s| s.top).count(),
        )
    });
    let refused: Vec<String> = Refusal::ALL
        .iter()
        .enumerate()
        .filter(|(i, _)| c[C_REFUSED + i] > 0)
        .map(|(i, r)| format!("{} {:.2}", r.name(), per(C_REFUSED + i)))
        .collect();
    // SAFETY: `counts_data` maps `COUNTS_DWORDS` dwords for the process lifetime.
    let now: Vec<u32> = unsafe {
        std::slice::from_raw_parts(ready.counts_data as *const u32, COUNTS_DWORDS as usize).to_vec()
    };
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if last.len() != now.len() {
        *last = vec![0; now.len()];
    }
    let delta: Vec<u32> = now.iter().zip(last.iter()).map(|(n, l)| n.wrapping_sub(*l)).collect();
    *last = now;
    let misses = delta[victory_shader::emit::sites::RT_COUNTS as usize];
    let leaves: Vec<u64> = LEAVES[0].iter().map(|v| v.swap(0, Ordering::Relaxed)).collect();
    let all: Vec<u64> = LEAVES[1].iter().map(|v| v.load(Ordering::Relaxed)).collect();
    let (leases, leased, slabs, slab_bytes, own) = slab_counts();
    let (arena_b, arena_bytes, other_b, other_bytes) = block_counts();
    let mb = |b: u64| b as f64 / (1 << 20) as f64;
    let t: [u64; 3] = std::array::from_fn(|i| TRANSFORM_CHECK[i].swap(0, Ordering::Relaxed));
    let failed = crate::bvh::alloc_failures();
    let failed_delta = failed.map(|n| n.saturating_sub(FAILURES_SEEN.swap(n, Ordering::Relaxed)));
    let named_ended = NAMED_ENDED.swap(0, Ordering::Relaxed) as f64 / frames;
    let mut unbuilt = std::mem::take(&mut *UNBUILT.lock().unwrap_or_else(|e| e.into_inner()));
    unbuilt.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let zero: Vec<String> = Refusal::ALL
        .iter()
        .enumerate()
        .filter(|(i, _)| c[C_PREBUILD_ZERO + i] > 0)
        .map(|(i, r)| format!("{} {:.2}", r.name(), per(C_PREBUILD_ZERO + i)))
        .collect();
    tracing::debug!(
        "  host ray tracing (tier {}.{}), per frame: builds {:.2}, updates {:.2}, tops {:.2} (tables {:.2}), \
         rehydrates {:.2} (over {:.2}), copies {:.2} (compacted {:.2}: {:.2}->{:.2} MB, unflagged {:.2}, unread {:.2}, \
         other {:.2}), in-place {:.2}, overlap-evicted {:.2}; decoded idx {:.2} (kept {:.2}), pos {:.2} ({:.0} verts); \
         update-without {:.2}, copy-without {:.2}, update-resized {:.2}, refused: {}, misses {:.1}; \
         alive {alive} ({tops} tops, {:.1} MB), slabs {slabs} ({leases} leases, {:.1}/{:.1} MB, {own} own, \
         made {:.2}, freed {:.2}), blocks arena {arena_b} ({:.1} MB) other {other_b} ({:.1} MB, made {:.2}, \
         freed {:.2}, title {:.2}, larger {:.2}, unplaced {:.2}, neither {:.2}, title-fail {:?}/{:?}); \
         scratch peak {:.1} MB; prebuilds bottom {:.2} top {:.2} zero [{}] console {:.2} stream {:.2}; \
         posts asked {:.2} given {:.2} unflagged {:.2} no-buf {:.2} other {:.2}; \
         transforms {:.1} (same {:.1} changed {:.1} unread {:.1}); frees {:.2}/{:.2}, mem-ended {:.2} (named {:.2}); \
         no-mem {:.2}, no-list {:.2}; leaves {}/{} opaque {}/{} diff {}+{}; unbuilt {}",
        tier / 10,
        tier % 10,
        per(C_BUILDS),
        per(C_UPDATES),
        per(C_TOPS),
        TABLES.swap(0, Ordering::Relaxed) as f64 / frames,
        per(C_REHYDRATES),
        per(C_REHYDRATE_OVER),
        per(C_COPIES),
        per(C_COMPACTED),
        mb(c[C_COMPACTED_FROM]),
        mb(c[C_COMPACTED_TO]),
        per(C_COMPACT_UNFLAGGED),
        per(C_COMPACT_UNREAD),
        per(C_COPY_OTHER_MODE),
        per(C_IN_PLACE),
        per(C_OVERLAP_EVICTED),
        per(C_DECODED),
        per(C_DECODES_KEPT),
        per(C_POSITIONS),
        per(C_POSITION_VERTICES),
        per(C_UPDATE_WITHOUT),
        per(C_COPY_WITHOUT),
        per(C_UPDATE_RESIZED),
        if refused.is_empty() { "none".to_owned() } else { refused.join(", ") },
        f64::from(misses) / frames,
        mb(bytes),
        mb(leased),
        mb(slab_bytes),
        per(C_SLABS_MADE),
        per(C_SLABS_RELEASED),
        mb(arena_bytes),
        mb(other_bytes),
        per(C_BLOCKS_MADE),
        per(C_BLOCKS_RELEASED),
        per(C_BLOCKS_TITLE),
        per(C_LARGER),
        per(C_UNPLACED),
        per(C_FREED_NEITHER),
        failed,
        failed_delta,
        mb(SCRATCH_MOST.load(Ordering::Relaxed)),
        per(C_PREBUILD_BOTTOM),
        per(C_PREBUILD_TOP),
        zero.join(", "),
        per(C_PREBUILD_CONSOLE),
        per(C_PREBUILD_STREAM),
        per(C_POST_ASKED),
        per(C_POST_GIVEN),
        per(C_POST_UNFLAGGED),
        per(C_POST_NO_BUFFER),
        per(C_POST_OTHER_TYPE),
        per(C_TRANSFORMS),
        t[T_SAME] as f64 / frames,
        t[T_CHANGED] as f64 / frames,
        t[T_UNREADABLE] as f64 / frames,
        per(C_FREED),
        per(C_FREED_OTHER),
        per(C_ENDED_WITH_MEMORY),
        named_ended,
        per(C_NO_MEMORY),
        per(C_NO_LIST),
        leaves[L_STRUCTURES],
        all[L_LEAVES],
        leaves[L_OPAQUE],
        all[L_OPAQUE],
        all[L_LEAF_ONLY],
        all[L_GEOMETRY_ONLY],
        unbuilt.len(),
    );
    let mut programs = Vec::new();
    let mut examples = Vec::new();
    for (k, n) in pc.iter().enumerate() {
        let Some(hash) = victory_shader::emit::sites::program_hash(k) else { break };
        let mut sites = Vec::new();
        for s in 0..victory_shader::emit::sites::sites_listed() {
            let Some((h, site, of, entry)) = victory_shader::emit::sites::counter_site(s) else { break };
            if h != hash || !victory_shader::emit::sites::has_body(s) {
                continue;
            }
            let label = format!("site {} of {of} (E {entry:#x})", site + 1);
            let cell = |i: usize| delta.get(4 * s + i).copied().unwrap_or(0);
            let lanes = cell(0);
            if lanes == 0 {
                continue;
            }
            let view = victory_shader::emit::sites::view_slot(s as u32).unwrap_or(0) as usize;
            let frac = |i: usize| f64::from(cell(i)) / f64::from(lanes);
            sites.push(format!(
                "{label}: {lanes} lanes, {} cands ({:.2}/lane), {} commits ({:.2}/lane), hits {:.2}%",
                cell(1),
                frac(1),
                cell(2),
                frac(2),
                100.0 * frac(3),
            ));
            examples.extend(samples(ready.counts_data as *mut u32, k, hash, s, view, &label));
        }
        if n.iter().all(|&v| v == 0) && sites.is_empty() {
            continue;
        }
        let f = |i: usize| n[i] as f64 / frames;
        programs.push(format!(
            "{hash:016x}: host {:.2} empty {:.2} dropped {:.2} walks {:.2}; {}",
            f(P_BOUND_HOST),
            f(P_BOUND_EMPTY),
            f(P_DROPPED),
            f(P_WALKS_BOUND),
            if sites.is_empty() { "no bodies".to_owned() } else { sites.join("; ") }
        ));
    }
    if !programs.is_empty() {
        tracing::debug!("  host ray tracing, query programs/frame: {}", programs.join(" | "));
    }
    if !examples.is_empty() {
        tracing::debug!("  host ray tracing, hit samples:\n{}", examples.join("\n"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_allocates_first_fit_and_coalesces_neighbors() {
        let mut r = Runs::new(1024);
        assert_eq!(r.take(256), Some(0));
        assert_eq!(r.take(512), Some(256));
        assert_eq!(r.take(512), None);
        assert_eq!(r.take(256), Some(768));
        assert_eq!(r.take(256), None);
        // Free left and right, then middle: coalesces back to one 1024-byte run.
        r.give(0, 256);
        r.give(768, 256);
        assert_eq!(r.take(512), None);
        r.give(256, 512);
        assert_eq!(r.0.len(), 1);
        assert_eq!(r.take(1024), Some(0));
    }

    #[test]
    fn overlapping_keys_evicts_arena_overlaps_but_not_rehydrates() {
        let mut map = BTreeMap::new();
        map.insert(0x1000, 0x400); // [0x1000, 0x1400)
        map.insert(0x1400, 0x400); // [0x1400, 0x1800)
        map.insert(0x1800, 0x400); // [0x1800, 0x1c00)
        map.insert(0x2000, 1); // rehydrate blob at 0x2000
        map.insert(0x2010, 1); // adjacent rehydrate blob at 0x2010

        // Rehydrate never evicts neighbors.
        assert_eq!(overlapping_entries(&map, 0x2000, 1, |&e| e), Vec::<u64>::new());
        // Coalesced arena block covering [0x1000, 0x1800) evicts 0x1400 (and leaves 0x1000 for replace, 0x1800 intact).
        assert_eq!(overlapping_entries(&map, 0x1000, 0x800, |&e| e), vec![0x1400]);
        // Split arena block starting inside [0x1000, 0x1400) evicts predecessor 0x1000.
        assert_eq!(overlapping_entries(&map, 0x1200, 0x200, |&e| e), vec![0x1000]);
        // Span crossing predecessor and successor evicts both.
        assert_eq!(overlapping_entries(&map, 0x1200, 0x400, |&e| e), vec![0x1000, 0x1400]);
    }

    #[test]
    fn live_parts_keeps_entry_arrays_aligned_and_filters_optional_holds() {
        let buffers = [1u8, 2, 3, 4];
        let leases = [10u8];
        let items = [
            (true, 0x01, 0x101, &buffers[0], Some(&leases[0])),
            (false, 0x10, 0x110, &buffers[1], None),
            (false, 0x20, 0x220, &buffers[2], Some(&leases[0])),
            (false, 0x30, 0x330, &buffers[3], None),
        ];
        let (table, buffers, leases) = live_parts(items, 3);
        assert_eq!(table, [0x10, 0x110, 0x20, 0x220, 0x30, 0x330]);
        assert_eq!(buffers, [2, 3, 4]);
        assert_eq!(leases, [10]);
    }

    #[test]
    fn sorted_cursor_matches_linear_lookup_for_sparse_indices() {
        let tables = [(1usize, 10usize), (4, 40), (7, 70)];
        let mut cursor = 0;
        for index in 0..9 {
            let expected = tables.iter().find(|(at, _)| *at == index).map(|(_, v)| v);
            assert_eq!(next_indexed(&tables, &mut cursor, index), expected);
        }
        assert_eq!(cursor, tables.len());
    }

    #[test]
    fn vertex_and_index_format_helpers_match_dxr_tier_1_1() {
        assert_eq!(component(6), Some(4)); // R32G32B32_FLOAT
        assert_eq!(component(16), Some(4)); // console quantised format 16
        assert_eq!(component(10), Some(2)); // R16G16B16A16_FLOAT
        assert_eq!(component(28), Some(1)); // R8G8B8A8_UNORM
        assert_eq!(component(999), None);
        assert_eq!(vertex_bytes(6), 12);
        assert_eq!(vertex_bytes(16), 8);
        assert_eq!(decoded_indices(0), 0);
        assert_eq!(decoded_indices(1), 256);
        assert_eq!(decoded_indices(42), 256);
        assert_eq!(decoded_indices(44), 512);
    }

    #[test]
    fn rt_compute_passes_compile_and_match_precompiled_sources() {
        assert_eq!(DECODE, crate::shader_sources::RT_DECODE);
        assert_eq!(POSITIONS, crate::shader_sources::RT_POSITIONS);
        assert_eq!(INSTANCES, crate::shader_sources::RT_INSTANCES);
        for (name, source) in [
            ("DECODE", DECODE),
            ("POSITIONS", POSITIONS),
            ("INSTANCES", INSTANCES),
        ] {
            let compiled = crate::host::compile(
                source,
                windows::core::s!("main"),
                windows::core::s!("cs_5_1"),
            )
            .unwrap_or_else(|e| panic!("{name} failed to compile: {e}"));
            assert!(!compiled.is_empty(), "{name} produced empty bytecode");
        }
    }

    #[test]
    fn in_place_update_preserves_prior_compactability() {
        assert!(compactable_after_build(ALLOW_COMPACTION, false, false));
        assert!(compactable_after_build(0, true, true));
        assert!(!compactable_after_build(0, true, false));
        assert!(!compactable_after_build(0, false, true));
    }

    #[test]
    fn update_compatible_checks_level_updatable_flags_and_signature() {
        let allow_update = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_UPDATE.0 as u32;
        let fast_trace = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0 as u32;
        let perform_update = 0x20u32;
        let sig = geom_signature(false, 2, &[]);
        // Compatible: same level, updatable, flags differ only in PERFORM_UPDATE / ALLOW_COMPACTION, same sig.
        assert!(update_compatible(
            (false, true, allow_update | ALLOW_COMPACTION, sig),
            false,
            allow_update | perform_update,
            sig
        ));
        // Incompatible: not updatable.
        assert!(!update_compatible((false, false, allow_update, sig), false, allow_update | perform_update, sig));
        // Incompatible: level mismatch (BLAS vs TLAS).
        assert!(!update_compatible((true, true, allow_update, sig), false, allow_update | perform_update, sig));
        // Incompatible: build preference flag changed.
        assert!(!update_compatible(
            (false, true, allow_update, sig),
            false,
            allow_update | fast_trace | perform_update,
            sig
        ));
        // Incompatible: geometry signature changed.
        assert!(!update_compatible((false, true, allow_update, sig), false, allow_update | perform_update, sig ^ 1));
    }

    #[test]
    fn fast_trace_flags_default_promotes_tlas_only() {
        let fast_build = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_BUILD.0 as u32;
        let fast_trace = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_PREFER_FAST_TRACE.0 as u32;
        let allow_update = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAG_ALLOW_UPDATE.0 as u32;
        // Default mode (unless env var overrides) is TlasOnly.
        if std::env::var_os("VICTORY_RT_FAST_TRACE").is_none() {
            assert_eq!(fast_trace_flags(true, fast_build | allow_update), fast_trace | allow_update);
            assert_eq!(fast_trace_flags(false, fast_build), fast_build);
        }
    }

    #[test]
    fn build_batch_overlaps_disjoint_same_level_and_flushes_on_conflict_or_level_switch() {
        let mut b = BuildBatch::default();
        // First BLAS: no barrier needed.
        assert!(!b.push(false, 0x1000, 0x400, 0x8000, 0x200));
        // Disjoint second BLAS: overlaps cleanly, no barrier needed.
        assert!(!b.push(false, 0x1400, 0x400, 0x8200, 0x200));
        // Overlapping scratch on third BLAS: requires barrier and resets ranges.
        assert!(b.push(false, 0x2000, 0x400, 0x8100, 0x200));
        // Disjoint fourth BLAS after flush: no barrier needed.
        assert!(!b.push(false, 0x1000, 0x400, 0x8400, 0x200));
        // Switching to TLAS: requires barrier so BLAS writes complete first.
        assert!(b.push(true, 0x9000, 0x400, 0xA000, 0x200));
        // Overlapping result on second TLAS: requires barrier.
        assert!(b.push(true, 0x9200, 0x400, 0xB000, 0x200));
    }

    #[test]
    fn uav_barriers_or_global_falls_back_to_global_when_empty() {
        let empty: [&ID3D12Resource; 0] = [];
        let barriers = uav_barriers_or_global(empty);
        assert_eq!(barriers.len(), 1);
        assert_eq!(barriers[0].Type, D3D12_RESOURCE_BARRIER_TYPE_UAV);
        // SAFETY: barrier type is UAV.
        assert!(unsafe { barriers[0].Anonymous.UAV.pResource.is_none() });
    }

    #[test]
    fn refits_skip_compaction_storage_and_full_builds_share_it() {
        let post = std::cell::OnceCell::new();
        let flags = ALLOW_COMPACTION | 0x20;
        assert_eq!(compaction_buffer(&post, flags & !ALLOW_COMPACTION, || panic!()), None);
        assert!(post.get().is_none());
        // Incompatible refit promoted to a full build.
        assert_eq!(compaction_buffer(&post, flags & !0x20, || Some(42)), Some(&42));
        assert_eq!(compaction_buffer(&post, 0, || panic!()), None);
        assert_eq!(compaction_buffer(&post, ALLOW_COMPACTION, || panic!()), Some(&42));
    }

    #[test]
    fn compaction_allocation_failure_is_not_retried_per_job() {
        let post = std::cell::OnceCell::<Option<u32>>::new();
        assert_eq!(compaction_buffer(&post, ALLOW_COMPACTION, || None), None);
        assert_eq!(compaction_buffer(&post, ALLOW_COMPACTION, || panic!()), None);
    }

    #[test]
    fn same_decodes_matches_geometry_triangles_and_swap() {
        let kept = [(0usize, 0x1000u64, 128u32, false), (2, 0x2000, 64, true)];
        let matching = [
            (0usize, (0x8000u64, 0u64), 128u32, false, 90u32, 512u32),
            (2, (0x9000, 4), 64, true, 50, 256),
        ];
        assert!(same_decodes(&kept, &matching));
        let wrong_tris = [
            (0usize, (0x8000u64, 0u64), 129u32, false, 90u32, 512u32),
            (2, (0x9000, 4), 64, true, 50, 256),
        ];
        assert!(!same_decodes(&kept, &wrong_tris));
        let wrong_swap = [
            (0usize, (0x8000u64, 0u64), 128u32, true, 90u32, 512u32),
            (2, (0x9000, 4), 64, true, 50, 256),
        ];
        assert!(!same_decodes(&kept, &wrong_swap));
        assert!(!same_decodes(&kept, &matching[..1]));
    }
}
