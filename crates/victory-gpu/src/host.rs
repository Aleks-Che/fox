//! The host GPU: one D3D12 device and direct queue (decision 0007), and a
//! window to present on.
//!
//! shortcut: every submission is waited for, so CPU and GPU never overlap
//! (unless `VICTORY_LATE_WAIT=1`, see [`late`]);
//! overlap them with per-submission fences once more than clears run.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

/// The host is an AMD card of RDNA 2 or older ([`relay`]).
static HOST_IS_OLD_AMD: AtomicBool = AtomicBool::new(false);

/// Whether the host card is an AMD one of RDNA 2 or older (makes the host
/// first if there is none yet).
pub(crate) fn old_amd() -> bool {
    host().is_some() && HOST_IS_OLD_AMD.load(Ordering::Relaxed)
}

use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateEventW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Interface, PCWSTR, w};

/// Resource states without the console's own bits (compression hints from
/// bit 25 up), which the host rejects.
pub(crate) fn pc_state(state: u32) -> u32 {
    state & 0x01ff_ffff
}

/// A console state as a host texture state: PC bits only, and none of the
/// buffer-only ones the console allows on textures (vertex, constant and
/// index buffer, stream out, indirect arguments, as in "generic read").
pub(crate) fn texture_state(state: u32) -> u32 {
    const BUFFER_ONLY: u32 = 0x1 | 0x2 | 0x100 | 0x200;
    pc_state(state) & !BUFFER_ONLY
}

/// Render target views live only until their command is recorded, so a
/// ring of host descriptors is enough.
const RTV_RING: u32 = 1024;

pub(crate) struct Host {
    pub(crate) device: ID3D12Device,
    queue: ID3D12CommandQueue,
    fence: ID3D12Fence,
    /// The last value signalled on `fence`, behind the submission lock.
    submitted: Mutex<u64>,
    event: HANDLE,
    rtvs: ID3D12DescriptorHeap,
    rtv_start: D3D12_CPU_DESCRIPTOR_HANDLE,
    rtv_size: u32,
    /// A ring of depth views, used as `rtvs`.
    dsvs: ID3D12DescriptorHeap,
    dsv_start: D3D12_CPU_DESCRIPTOR_HANDLE,
    dsv_size: u32,
    next_dsv: AtomicU32,
    /// With `VICTORY_D3D12_DEBUG` set (diagnostics builds): the debug
    /// layer's messages.
    messages: Option<ID3D12InfoQueue>,
    next_rtv: AtomicU32,
    presenter: Mutex<Option<Presenter>>,
    /// The adapter the device is on, for its memory budget
    /// ([`Host::video_memory`]); `None` if the system does not name it.
    adapter: Option<IDXGIAdapter3>,
    /// Cached `QueryVideoMemoryInfo` snapshot `(timestamp_ms, [local_budget,
    /// local_used, shared_budget, shared_used])` with a short TTL.
    video_memory_cache: Mutex<Option<(u64, [u64; 4])>>,
    /// Deduplicated root signatures keyed by their serialized DXBC blob so
    /// pipelines with identical layouts share one COM object and skip
    /// redundant `Set*RootSignature` calls.
    root_signatures: Mutex<std::collections::HashMap<Vec<u8>, ID3D12RootSignature>>,
    /// Cached `D3D12_FEATURE_D3D12_OPTIONS19::AnisoFilterWithPointMipSupported`.
    aniso_point_mip: OnceLock<bool>,
    /// 1-descriptor shader-visible fallback heaps bound when a command list
    /// omits a view or sampler heap while using directly-indexed root signatures.
    fallback_view: OnceLock<Option<ID3D12DescriptorHeap>>,
    fallback_sampler: OnceLock<Option<ID3D12DescriptorHeap>>,
    texture_readbacks: ReadbackPool<ID3D12Resource>,
    shared_uploads: ReadbackPool<Chunk>,
    /// Reusable prelude command lists that copy dirty 4 KiB pages of
    /// `DEFAULT` VRAM metadata tables (`SLOT_STRIDES`, `SLOT_VIEW_ADDRESSES`)
    /// ahead of submissions.
    card_table_preludes: Mutex<Vec<(u64, Prelude, Vec<std::sync::Arc<crate::descriptor::host::CardTable>>)>>,
    /// Reusable single-allocator prelude bundles recorded on [`sender`] for
    /// published submissions (`VICTORY_SPLIT_SEND=1`), kept through their GPU
    /// fence along with the `PreludePlan`s whose COM resources they reference.
    send_preludes: Mutex<Vec<SendPreludeBundle>>,
    /// Dedicated fence/event for lightweight synchronous internal upload lists
    /// (`Host::execute_sync_internal`) so bake texture uploads wait for their own
    /// GPU copies without holding `self.submitted` or running full title-submit prep.
    bake_sync: OnceLock<Option<Mutex<BakeSyncFence>>>,
}

struct BakeSyncFence {
    fence: ID3D12Fence,
    event: HANDLE,
    next: u64,
}

// SAFETY: D3D12 fences and Win32 manual-reset events are thread-safe when synchronized by `Mutex`.
unsafe impl Send for BakeSyncFence {}

impl Drop for BakeSyncFence {
    fn drop(&mut self) {
        if !self.event.is_invalid() {
            // SAFETY: owned Win32 event handle created by `CreateEventW`.
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(self.event);
            }
        }
    }
}

/// Deferred command list recorded on [`sender`] inside [`SendPreludeBundle`].
enum SendWork {
    Prelude(PreludePlan),
    CardSteps(card_steps::RecordPlan),
}

/// One submission's prelude allocator, command lists, and live plans retired
/// behind a GPU fence on [`sender`].
struct SendPreludeBundle {
    fence: u64,
    allocator: ID3D12CommandAllocator,
    lists: Vec<ID3D12GraphicsCommandList>,
    plans: Vec<SendWork>,
}

// SAFETY: D3D12 command allocators and command lists are free-threaded; each
// bundle is owned exclusively by `sender` while recording and retired behind
// its GPU fence before reuse.
unsafe impl Send for SendPreludeBundle {}

// SAFETY: D3D12 devices, queues, fences and descriptor heaps are
// free-threaded; the event handle is only waited on under `submitted`.
unsafe impl Send for Host {}
// SAFETY: as above.
unsafe impl Sync for Host {}

/// Host objects the title let go of while a submission may still use them
/// (a texture its descriptors name, a descriptor slot's old resource), by
/// the submission count they wait for. The title's descriptor writes and
/// releases reach the host at once, from its own threads, while the host
/// runs a submission: freeing there is a GPU page fault on the freed
/// texture (a device hang).
static RETIRED: Mutex<std::collections::VecDeque<(u64, Retired)>> = Mutex::new(std::collections::VecDeque::new());
/// Submissions started and finished (waited for).
static STARTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static FINISHED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A retired object, dropped on whatever thread finishes the submission.
#[allow(dead_code)]
enum Retired {
    Any(Box<dyn std::any::Any>),
    /// What a descriptor slot showed: 20,000 a frame, without a box each.
    /// The bytes it keeps held, for the reaper budget ([`REAPER_BYTES`]):
    /// 0 when the budget is off or the size is not known.
    Resource(ID3D12Resource, usize),
}

impl Retired {
    /// The bytes this object keeps held, as far as they are known: a boxed
    /// object of unknown size counts 0 (the count cap [`BURY_MOST`] is the
    /// backstop for those).
    fn bytes(&self) -> usize {
        match self {
            Retired::Any(_) => 0,
            Retired::Resource(_, bytes) => *bytes,
        }
    }
}
// SAFETY: what is retired is D3D12 objects (free-threaded) and the
// reference-counted wrappers holding them, dropped once.
unsafe impl Send for Retired {}

/// Milliseconds since the first call.
pub(crate) fn now_ms() -> u64 {
    static EPOCH: OnceLock<std::time::Instant> = OnceLock::new();
    EPOCH.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

/// [`now_ms`] to the system's tick (16 ms): a few nanoseconds, where the
/// performance counter's are 25. For what is noted tens of thousands of
/// times a frame and read in tenths of a second.
pub(crate) fn coarse_ms() -> u64 {
    use windows_sys::Win32::System::SystemInformation::GetTickCount64;
    // The same beginning as `now_ms`.
    static BEGAN: OnceLock<u64> = OnceLock::new();
    // SAFETY: a plain query.
    let now = unsafe { GetTickCount64() };
    now.saturating_sub(*BEGAN.get_or_init(|| now.saturating_sub(now_ms())))
}

/// This moment, for telling later how long ago it was ([`long_ago`]): the
/// frames begun so far (high half, `crate::frame::current`) and tenths of a
/// second since the start. Host copies of title memory, staging buffers and
/// host textures note when they were last used with it.
pub(crate) fn moment() -> u64 {
    (crate::frame::current() << 32) | ((coarse_ms() / 100) & 0xffff_ffff)
}

/// Whether `moment` lies at least `ms` milliseconds and `frames` frames
/// back. Both: at seconds per frame, what every frame uses is not touched
/// for seconds, and at many frames per second not for many frames. (A title
/// that never waits for frames has no frame count: nothing is then idle.)
pub(crate) fn long_ago(moment: u64, ms: u64, frames: u64) -> bool {
    let now = self::moment();
    let tenths = (now & 0xffff_ffff).saturating_sub(moment & 0xffff_ffff);
    (now >> 32).saturating_sub(moment >> 32) >= frames && tenths * 100 >= ms
}

/// Available physical RAM on the host in bytes, from `GlobalMemoryStatusEx`.
pub(crate) fn available_physical_ram() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: plain data the call fills in.
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: a sized structure.
    let ok = unsafe { GlobalMemoryStatusEx(&mut m) } != 0;
    ok.then_some(m.ullAvailPhys)
}

/// How long host copies of textures the title fills must have been idle to
/// be let go, in milliseconds, and how many bytes of them go at most (the
/// longest idle first): none but those of ten minutes while what is in use
/// of the card (`used`: without what our own blocks have free, with what is
/// kept free for others) is under 88 % of its budget, else enough to come
/// down to 85 %. `VICTORY_TEXTURE_KEEP=0`: [`vram_idle_ms`]' older rule,
/// all that are idle; `=1`: that rule with its two longer times.
///
/// (By those times everything idle for 2.5 s went from 75 % of the budget
/// on: 61,000 of them in the first 300 s of session play-1125-0203, at 78 to
/// 80 %, of which 13,000 were made and uploaded again.)
pub(crate) fn vram_keep(budget: u64, used: u64) -> (u64, u64) {
    const KEPT_MS: u64 = 600_000;
    const IDLE_MS: u64 = 5_000;
    const SHORT_MS: u64 = 1_500;
    const GIB: u64 = 1 << 30;
    if budget == 0 {
        return (IDLE_MS, u64::MAX);
    }
    // A share of the budget, but never more than `free` bytes below it.
    let line = |percent: u64, free: u64| (budget / 100 * percent).max(budget.saturating_sub(free));
    let keep_under = line(88, 2 * GIB);
    let short_from = line(95, GIB);
    // (Never above `keep_under`: both its share and its cap are lower.)
    let down_to = line(85, 3 * GIB);
    if used < keep_under {
        (KEPT_MS, u64::MAX)
    } else if used < short_from {
        (IDLE_MS, used - down_to)
    } else {
        (SHORT_MS, used - down_to)
    }
}

/// Effective idle timeout (in milliseconds) for VRAM-backed host textures,
/// scaled down under VRAM pressure. Never returns less than 1,000 ms so
/// handles not yet recorded into a list or slot remain protected.
///
/// With room on the card nothing has to go: in session play-1125-0127 88,000
/// of them (31 GB) went after 5 s with 7 GB of the card free, and 24,700
/// (12 GB) had to be made and uploaded again.
/// `VICTORY_TEXTURE_KEEP=0`: 5 s there too, as before.
pub(crate) fn vram_idle_ms(video_memory: Option<[u64; 4]>) -> u64 {
    static KEEP: OnceLock<bool> = OnceLock::new();
    let keep = *KEEP.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_KEEP").is_none_or(|v| v != "0"));
    vram_idle_for(video_memory, keep)
}

fn vram_idle_for(video_memory: Option<[u64; 4]>, keep: bool) -> u64 {
    const KEPT_MS: u64 = 600_000;
    const LONG_MS: u64 = 30_000;
    const NORMAL_MS: u64 = 5_000;
    const MODERATE_MS: u64 = 2_500;
    const HIGH_MS: u64 = 1_000;
    let Some([budget, used, ..]) = video_memory else {
        return NORMAL_MS;
    };
    if budget == 0 {
        return NORMAL_MS;
    }
    let used_pct = (u128::from(used) * 100) / u128::from(budget);
    if used_pct >= 85 {
        HIGH_MS
    } else if used_pct >= 75 {
        MODERATE_MS
    } else if !keep {
        NORMAL_MS
    } else if used_pct >= 68 {
        LONG_MS
    } else {
        KEPT_MS
    }
}

/// Whether new memory is made resident, and waited for, before anything can
/// name it (on by default; `VICTORY_WAIT_RESIDENT=0`: as before). A heap or
/// resource of the default kind is resident once it is made, but its
/// mapping into the card's address space is work of the system's that runs
/// later: only lists sent after it wait for it. Lists sent before run on,
/// and read our descriptor heaps as they are: a slot that shows a texture
/// in a new block is a page fault for them until the block is mapped. The
/// device losses of the night of 2026-11-25 were that (run n08: the fault
/// lay in a texture made in the same tenth of a second, in a new block).
fn wait_resident() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WAIT_RESIDENT").is_none_or(|v| v != "0"))
}

/// The flag memory is made with that [`resident`] waits for.
pub(crate) fn not_resident() -> D3D12_HEAP_FLAGS {
    if wait_resident() { D3D12_HEAP_FLAG_CREATE_NOT_RESIDENT } else { D3D12_HEAP_FLAG_NONE }
}

/// A queue of its own that new memory is waited for with ([`mapped`]).
struct Aside {
    queue: ID3D12CommandQueue,
    list: ID3D12CommandList,
    fence: ID3D12Fence,
    event: windows::Win32::Foundation::HANDLE,
    value: u64,
    _keep: (ID3D12CommandAllocator, [ID3D12Resource; 2]),
}
// SAFETY: D3D12 objects are free-threaded, the event is waited on by one
// thread at a time (the lock).
unsafe impl Send for Aside {}

/// New memory of the card is mapped into its address space when this
/// returns: a copy of a few bytes is sent to a queue of ours after the
/// memory was made, which the system starts only when all mappings asked
/// for so far are done, and waited for. (`MakeResident` came back before
/// that: run n11 was lost as n08 was with it alone.) Best done off a hot
/// path: a tenth of a millisecond to some.
pub(crate) fn mapped(device: &ID3D12Device) -> windows::core::Result<()> {
    static ASIDE: Mutex<Option<Aside>> = Mutex::new(None);
    static TICK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    static DONE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if !wait_resident() {
        return Ok(());
    }
    // Caller's `MakeResident` has already returned before this ticket is drawn,
    // so any copy submission initiated after `want` was issued is guaranteed by
    // WDDM residency ordering to wait for this caller's VA mapping too.
    let want = TICK.fetch_add(1, Ordering::AcqRel) + 1;
    let started = std::time::Instant::now();
    let mut aside = ASIDE.lock().unwrap_or_else(|e| e.into_inner());
    if DONE.load(Ordering::Acquire) >= want {
        return Ok(());
    }
    let cover = TICK.load(Ordering::Acquire);
    // SAFETY: plain object creation; the objects the list names are kept.
    unsafe {
        if aside.is_none() {
            let buffer = |kind: D3D12_HEAP_TYPE, state: D3D12_RESOURCE_STATES| -> windows::core::Result<ID3D12Resource> {
                let mut made: Option<ID3D12Resource> = None;
                device.CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() },
                    D3D12_HEAP_FLAG_NONE,
                    &D3D12_RESOURCE_DESC {
                        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                        Width: 256,
                        Height: 1,
                        DepthOrArraySize: 1,
                        MipLevels: 1,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                        ..Default::default()
                    },
                    state,
                    None,
                    &mut made,
                )?;
                made.ok_or_else(windows::core::Error::empty)
            };
            let from = buffer(D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_STATE_GENERIC_READ)?;
            let to = buffer(D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST)?;
            let queue: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_COPY,
                ..Default::default()
            })?;
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY)?;
            let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &allocator, None)?;
            list.CopyBufferRegion(&to, 0, &from, 0, 16);
            list.Close()?;
            *aside = Some(Aside {
                queue,
                list: list.cast()?,
                fence: device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?,
                event: CreateEventW(None, false, false, None)?,
                value: 0,
                _keep: (allocator, [from, to]),
            });
        }
        let Some(a) = aside.as_mut() else { return Ok(()) };
        a.queue.ExecuteCommandLists(&[Some(a.list.clone())]);
        a.value += 1;
        a.queue.Signal(&a.fence, a.value)?;
        if a.fence.GetCompletedValue() < a.value {
            a.fence.SetEventOnCompletion(a.value, a.event)?;
            cardwait::wait(a.event, "aside copy queue", || {});
        }
    }
    DONE.store(cover, Ordering::Release);
    let us = started.elapsed().as_micros() as u64;
    MAPPED[0].fetch_add(1, Ordering::Relaxed);
    MAPPED[1].fetch_add(us, Ordering::Relaxed);
    MAPPED[2].fetch_max(us, Ordering::Relaxed);
    let n = MAPPED[0].load(Ordering::Relaxed);
    if n == 1 || n.is_multiple_of(200) {
        tracing::info!(
            "new card memory waited for until it is mapped (VICTORY_WAIT_RESIDENT=0: not), since the start: {n} times, {:.1} ms, the longest {:.1} ms",
            MAPPED[1].load(Ordering::Relaxed) as f64 / 1000.0,
            MAPPED[2].load(Ordering::Relaxed) as f64 / 1000.0
        );
    }
    Ok(())
}

/// Times, microseconds and the longest of [`mapped`].
static MAPPED: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// New memory (made with [`not_resident`]) is resident when this returns.
pub(crate) fn resident(device: &ID3D12Device, object: &impl Interface) -> windows::core::Result<()> {
    if !wait_resident() {
        return Ok(());
    }
    let started = std::time::Instant::now();
    let object: ID3D12Pageable = object.cast()?;
    // SAFETY: a live heap or resource of the device's.
    let made = unsafe { device.MakeResident(&[Some(object)]) };
    let us = started.elapsed().as_micros() as u64;
    RESIDENT[0].fetch_add(1, Ordering::Relaxed);
    RESIDENT[1].fetch_add(us, Ordering::Relaxed);
    RESIDENT[2].fetch_max(us, Ordering::Relaxed);
    static SAID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = RESIDENT[0].load(Ordering::Relaxed);
    if n >= 1000 * (SAID.load(Ordering::Relaxed) + 1) {
        SAID.store(n / 1000, Ordering::Relaxed);
        tracing::info!(
            "new memory waited for (VICTORY_WAIT_RESIDENT=0: not), since the start: {n} times, {:.1} ms, the longest {:.1} ms",
            RESIDENT[1].load(Ordering::Relaxed) as f64 / 1000.0,
            RESIDENT[2].load(Ordering::Relaxed) as f64 / 1000.0
        );
    }
    made
}

/// Makes a batch of new resources/heaps resident in a single `MakeResident`
/// call (used by `victory-ahead` so dozens of pre-allocated buffers incur one
/// kernel residency call and one [`mapped`] fence wait instead of one each).
pub(crate) fn resident_batch(device: &ID3D12Device, objects: &[ID3D12Pageable]) -> windows::core::Result<()> {
    if !wait_resident() || objects.is_empty() {
        return Ok(());
    }
    let started = std::time::Instant::now();
    let list: Vec<Option<ID3D12Pageable>> = objects.iter().cloned().map(Some).collect();
    // SAFETY: live heaps or resources of the device's.
    let made = unsafe { device.MakeResident(&list) };
    let us = started.elapsed().as_micros() as u64;
    RESIDENT[0].fetch_add(1, Ordering::Relaxed);
    RESIDENT[1].fetch_add(us, Ordering::Relaxed);
    RESIDENT[2].fetch_max(us, Ordering::Relaxed);
    made
}

/// Whether memory the card touches every frame is marked high priority for
/// residency (`VICTORY_RESIDENCY_PRIORITY=0`: off; gated on at least
/// `VICTORY_RESIDENCY_PRIORITY_MIN_GB` GiB of system RAM, default 24, so
/// 16 GiB laptops do not lose the device when budgets tighten).
///
/// The gate looks at system RAM while the fear is VRAM budgets tightening;
/// kept as it is, conservatively (see [`crate::residency_priority`]): RAM is
/// a proxy for both pools, since Windows caps the card's share of the PC's
/// memory at half the RAM, and the tiered model demotes staging itself.
pub(crate) fn residency_priority() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        if !std::env::var_os("VICTORY_RESIDENCY_PRIORITY").is_none_or(|v| v != "0") {
            return false;
        }
        use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        // SAFETY: plain data the call fills in.
        let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
        m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        // SAFETY: a sized structure.
        let total = if unsafe { GlobalMemoryStatusEx(&mut m) } != 0 {
            m.ullTotalPhys
        } else {
            0
        };
        let min_gb = std::env::var("VICTORY_RESIDENCY_PRIORITY_MIN_GB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(24);
        let on = total >= min_gb << 30;
        tracing::info!(
            on,
            pc_memory_mb = total >> 20,
            min_gb,
            "memory the card uses every frame marked high priority for residency (VICTORY_RESIDENCY_PRIORITY)"
        );
        on
    })
}

/// Memory the card touches every frame (render targets, depth, unordered
/// access): kept on the card before other memory when the system has to
/// move some to the PC's (`ID3D12Device1::SetResidencyPriority`, high).
/// `VICTORY_RESIDENCY_PRIORITY=0`: not asked, as before. Counted ([`PRIORITIZED`]).
/// With `VICTORY_RESIDENCY_TIERS` on (default) the four-tier model of
/// [`crate::residency_priority`] classifies instead: card-local heaps and
/// render-target/depth textures `HIGH`, UAV textures and CPU-visible VRAM
/// `Elevated`, staging `Low`, read-only textures left at WDDM's `NORMAL`.
pub(crate) fn keep_on_card(device: &ID3D12Device, object: &impl Interface) {
    if !residency_priority() {
        return;
    }
    if crate::residency_priority::tiers() {
        // Only committed resources and owning heaps are ever given here
        // (`crate::resource`, `crate::pooled`); never placed resources.
        if let Ok(heap) = object.cast::<ID3D12Heap>() {
            // SAFETY: a plain query of a live heap.
            let properties = unsafe { heap.GetDesc() }.Properties;
            let priority = crate::residency_priority::for_heap_properties(&properties);
            crate::residency_priority::set_heap(device, &heap, priority);
            return;
        }
        if let Ok(resource) = object.cast::<ID3D12Resource>() {
            // SAFETY: a plain query of a live resource.
            let flags = unsafe { resource.GetDesc() }.Flags.0 as u32;
            if let Some(priority) = crate::residency_priority::for_texture_flags(flags) {
                crate::residency_priority::set_resource(device, &resource, priority);
            }
            return;
        }
    }
    let (Ok(device), Ok(object)) = (device.cast::<ID3D12Device1>(), object.cast::<ID3D12Pageable>()) else {
        return;
    };
    // SAFETY: a live resource of the device's; one object, one priority.
    let set = unsafe { device.SetResidencyPriority(1, &Some(object), &D3D12_RESIDENCY_PRIORITY_HIGH) };
    PRIORITIZED[usize::from(set.is_err())].fetch_add(1, Ordering::Relaxed);
}

/// Memory asked to stay on the card ([`keep_on_card`]), and asks refused.
pub(crate) static PRIORITIZED: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Times, microseconds and the longest of [`resident`].
static RESIDENT: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// Whether memory the card was given stays with it while there is room (on
/// by default; `VICTORY_KEEP_FREED=0`: it is given back as before). A shader
/// that reads past a view (a raw load through a typed, structured or
/// constant buffer view has no end on AMD: `indirect::tests::raw_loads_past_views`)
/// or through a slot that shows wrong data reads whatever lies there, and
/// nothing happens; where memory was given back it is a page fault, and the
/// device is lost. Both losses of 2026-11-25 were reads in memory given back
/// seconds before (a block of textures; a list's scratch and a window of
/// title memory). Kept are: empty blocks of textures ([`crate::pool`]) below
/// 85 % of the card's budget, windows of title memory and staging buffers
/// for five minutes with 12 GiB of the PC's memory free, and 1 GiB of
/// scratch chunks.
pub(crate) fn keep_freed() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_KEEP_FREED").is_none_or(|v| v != "0"))
}

/// Effective idle timeout (in milliseconds) for system-RAM caches (staging
/// buffers, loose shadows, and the mapped pipeline library), scaled down
/// when free physical RAM is low. Never returns less than 2,000 ms.
/// With plenty of it five minutes ([`keep_freed`]).
pub(crate) fn ram_idle_ms(avail_phys: Option<u64>) -> u64 {
    let effective = match (avail_phys, crate::residency::headroom()) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    };
    ram_idle_for(effective, keep_freed() && !crate::residency::limited_host_ram())
}

fn ram_idle_for(avail_phys: Option<u64>, keep: bool) -> u64 {
    const GIB: u64 = 1024 * 1024 * 1024;
    const KEPT_MS: u64 = 300_000;
    if keep && avail_phys.is_some_and(|avail| avail >= 12 * GIB) {
        return KEPT_MS;
    }
    const NORMAL_MS: u64 = 10_000;
    const MODERATE_MS: u64 = 5_000;
    const HIGH_MS: u64 = 2_000;
    let Some(avail) = avail_phys else {
        return NORMAL_MS;
    };
    if avail < 2 * GIB {
        HIGH_MS
    } else if avail < 4 * GIB {
        MODERATE_MS
    } else {
        NORMAL_MS
    }
}

/// How many references are held on a host object (its COM count): ours
/// all, since the host's views and commands hold none. A buffer or texture
/// with one is held by its owner alone: no descriptor slot keeps it
/// (`HostHeap::kept`) and no list (`HostList::keep`).
pub(crate) fn references(object: &impl Interface) -> u32 {
    type Method = unsafe extern "system" fn(*mut std::ffi::c_void) -> u32;
    let raw = object.as_raw();
    // SAFETY: a live COM object, whose first three methods are those of
    // `IUnknown` (query, add a reference, release one); the pair leaves the
    // count as it was, and the release returns it. The first is not called.
    unsafe {
        let methods = *raw.cast::<*const [Method; 3]>();
        ((*methods)[1])(raw);
        ((*methods)[2])(raw)
    }
}

/// Once a second, before a submission starts: lets go of what nothing
/// names any more (copies of windows of title memory, staging buffers,
/// host copies of textures the title fills).
/// `VICTORY_SWEEP=0` keeps everything, as before.
fn sweep() {
    // The in-place probe and census, if asked for (`VICTORY_INPLACE_PROBE`).
    crate::inplace::tick();
    // The tiled windows probe, once, if asked for (`VICTORY_TILED_PROBE`).
    crate::tilepool::probe_once();
    static ON: OnceLock<bool> = OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_SWEEP").is_none_or(|v| v != "0")) {
        return;
    }
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now = now_ms();
    let last = LAST.load(Ordering::Relaxed);
    if now < last + 1000
        || LAST
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
    {
        return;
    }
    #[cfg(feature = "diagnostics")]
    crate::book::check();
    crate::residency::refresh();
    crate::residency_priority::log_counts();
    send::tick();
    let pressured = crate::residency::pressured();
    // Release stale COM references in worker threads' `ListViews` buffer caches
    // when under memory pressure or periodically (every 15 s) instead of every
    // second so warm descriptor caches stay hot across frames.
    static LAST_VIEW_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if pressured || now.saturating_sub(LAST_VIEW_EPOCH.load(Ordering::Relaxed)) >= 15_000 {
        LAST_VIEW_EPOCH.store(now, Ordering::Relaxed);
        crate::descriptor::host::bump_buffer_view_epoch();
    }
    if pressured {
        let keep = if crate::residency::critical_commit() { 0 } else { spare_warm() };
        trim_spare_chunks(keep);
        send::trim();
        crate::shadow::trim_snapshot_pool();
        crate::texture::trim_spare_linear();
    }
    crate::pool::room(host().and_then(|h| h.video_memory()));
    crate::pipeline::trim_library();
    crate::shadow::let_go_idle();
    crate::texture::let_go_idle();
    crate::resource::let_go_idle();
    crate::resource::slot_evict_ready();
    crate::descriptor::release_stale_slots();
}

/// The number of the newest submission begun, and of the newest of which all
/// before it have finished too.
pub(crate) fn submissions() -> (u64, u64) {
    (STARTED.load(Ordering::Acquire), FINISHED.load(Ordering::Acquire))
}

/// Drops `object` once every submission running now has finished: at once
/// if none is.
pub(crate) fn retire<T: 'static>(object: T) {
    // (Those the title made and the host has not begun get the next numbers.)
    let queued = crate::queue::queued();
    let started = STARTED.load(Ordering::Acquire) + queued;
    if retire_drops_at_once(bury_lag(), started, FINISHED.load(Ordering::Acquire)) {
        RETIREMENTS[0].fetch_add(1, Ordering::Relaxed);
        drop(object);
        return;
    }
    RETIREMENTS[1].fetch_add(1, Ordering::Relaxed);
    RETIRED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back((started, Retired::Any(Box::new(object))));
}

/// [`retire`] for a resource.
pub(crate) fn retire_resource(object: ID3D12Resource) {
    let queued = crate::queue::queued();
    let started = STARTED.load(Ordering::Acquire) + queued;
    if retire_drops_at_once(bury_lag(), started, FINISHED.load(Ordering::Acquire)) {
        RETIREMENTS[0].fetch_add(1, Ordering::Relaxed);
        drop(object);
        return;
    }
    let bytes = if opt_release_held() { retired_resource_bytes(&object) } else { 0 };
    RETIREMENTS[1].fetch_add(1, Ordering::Relaxed);
    RETIRED.lock().unwrap_or_else(|e| e.into_inner()).push_back((started, Retired::Resource(object, bytes)));
}

/// Batched [`retire_resource`]: acquires `RETIRED` once for the whole batch.
pub(crate) fn retire_resources(mut objects: Vec<ID3D12Resource>) {
    if objects.is_empty() {
        return;
    }
    let queued = crate::queue::queued();
    let started = STARTED.load(Ordering::Acquire) + queued;
    if retire_drops_at_once(bury_lag(), started, FINISHED.load(Ordering::Acquire)) {
        RETIREMENTS[0].fetch_add(objects.len() as u64, Ordering::Relaxed);
        drop(objects);
        return;
    }
    // Asked before the lock: the description of each resource takes a moment,
    // and the batch amortizes the lock, not the asking.
    let bytes: Vec<usize> = if opt_release_held() {
        objects.iter().map(retired_resource_bytes).collect()
    } else {
        Vec::new()
    };
    RETIREMENTS[1].fetch_add(objects.len() as u64, Ordering::Relaxed);
    let mut retired = RETIRED.lock().unwrap_or_else(|e| e.into_inner());
    retired.reserve(objects.len());
    for (i, object) in objects.drain(..).enumerate() {
        retired.push_back((started, Retired::Resource(object, bytes.get(i).copied().unwrap_or(0))));
    }
}

/// Thread-local staging buffer for dynamic descriptor slot COM retirements,
/// amortizing the global `RETIRED` mutex across hundreds of fresh tables on
/// `victory-thin` worker threads. Flushing slightly later stamps an equal or
/// higher submission number (strictly more conservative), and `Drop` flushes
/// any remaining resources when a thread exits.
struct ThreadRetired(Vec<ID3D12Resource>);

impl Drop for ThreadRetired {
    fn drop(&mut self) {
        if !self.0.is_empty() {
            retire_resources(std::mem::take(&mut self.0));
        }
    }
}

thread_local! {
    static THREAD_RETIRED: std::cell::RefCell<ThreadRetired> =
        const { std::cell::RefCell::new(ThreadRetired(Vec::new())) };
}

const THREAD_RETIRED_FLUSH: usize = 256;

/// Appends a single replaced COM resource to this thread's local retirement
/// buffer, amortizing the global `RETIRED` mutex across root SRV/UAV slot
/// writes on `victory-thin` worker threads.
pub(crate) fn retire_resource_batched(object: ID3D12Resource) {
    let mut leftover = Some(object);
    let _ = THREAD_RETIRED.try_with(|buf| {
        if let Some(obj) = leftover.take() {
            let mut guard = buf.borrow_mut();
            guard.0.push(obj);
            if guard.0.len() >= THREAD_RETIRED_FLUSH {
                retire_resources(std::mem::take(&mut guard.0));
            }
        }
    });
    if let Some(obj) = leftover {
        retire_resource(obj);
    }
}

/// Appends `objects` to this thread's local retirement buffer and flushes to
/// global `RETIRED` once [`THREAD_RETIRED_FLUSH`] entries accumulate.
pub(crate) fn retire_resources_batched(objects: &mut Vec<ID3D12Resource>) {
    if objects.is_empty() {
        return;
    }
    let _ = THREAD_RETIRED.try_with(|buf| {
        let mut guard = buf.borrow_mut();
        guard.0.append(objects);
        if guard.0.len() >= THREAD_RETIRED_FLUSH {
            retire_resources(std::mem::take(&mut guard.0));
        }
    });
    if !objects.is_empty() {
        retire_resources(std::mem::take(objects));
    }
}

/// Flushes this thread's buffered COM resource retirements into global `RETIRED`.
pub(crate) fn flush_thread_retired() {
    let _ = THREAD_RETIRED.try_with(|buf| {
        let mut guard = buf.borrow_mut();
        if !guard.0.is_empty() {
            retire_resources(std::mem::take(&mut guard.0));
        }
    });
}

/// How many submissions later than it could (the last one that may use it
/// has finished) an object let go is dropped, and a host list that has run
/// is reset, about two frames: the device losses of the night of 2026-11-25
/// were page faults in memory nothing of ours named any more, at no command
/// in particular. Objects let go while nothing runs wait as well: lists
/// recorded and not yet sent may name them. `VICTORY_BURY_LAG=0`: not.
fn bury_lag() -> u64 {
    static LAG: OnceLock<u64> = OnceLock::new();
    *LAG.get_or_init(|| {
        let default = if crate::residency::limited_host_ram() { 16 } else { 64 };
        std::env::var("VICTORY_BURY_LAG").ok().and_then(|v| v.parse().ok()).unwrap_or(default)
    })
}

/// Whether an object let go at submission `started` may drop at once: only
/// with no bury lag ([`bury_lag`]) and once every submission that may name
/// it has finished. With the default lag nothing drops here, ever.
fn retire_drops_at_once(lag: u64, started: u64, finished: u64) -> bool {
    lag == 0 && started <= finished
}

/// Whether the reaper hygiene is on (`VICTORY_OPT_RELEASE_HELD`, on by
/// default): a bounded channel, a byte budget and a below-normal worker.
/// `=0` or `=off` restores the old unbounded count-capped `victory-bury`.
fn opt_release_held() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| release_held_flag_on(std::env::var_os("VICTORY_OPT_RELEASE_HELD").as_deref()))
}

/// Whether a flag's value leaves its optimization on: unset, or anything but
/// `0` / `off`. The value is trimmed first: `set VICTORY_OPT_RELEASE_HELD=0 `
/// in a `.cmd` keeps the space, and the switch must still turn the path off.
fn release_held_flag_on(value: Option<&std::ffi::OsStr>) -> bool {
    value
        .and_then(|v| v.to_str())
        .map(str::trim)
        .is_none_or(|v| v != "0" && !v.eq_ignore_ascii_case("off"))
}

/// Retired objects queued for `victory-bury` and not dropped yet ([`bury`]).
static BURY_WAITING: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static BURY_SEEN: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];
/// Cap (~50 frames of retired slot refs) before falling back to caller drop.
const BURY_MOST: u64 = 1_000_000;
/// Approximate bytes currently queued for `victory-bury`; batches that would
/// push retained memory over [`REAPER_BYTE_BUDGET`] drop on the caller instead.
static REAPER_BYTES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
const REAPER_BYTE_BUDGET: usize = 64 * 1024 * 1024;

/// One batch handed to `victory-bury`: its approximate bytes and the objects.
type BuryBatch = (usize, Vec<(u64, Retired)>);

/// The sending end of `victory-bury`: bounded with the reaper hygiene on
/// ([`opt_release_held`]), the old unbounded channel with it off.
enum BuryTx {
    Legacy(Mutex<std::sync::mpsc::Sender<BuryBatch>>),
    Bounded(std::sync::mpsc::SyncSender<BuryBatch>),
}

/// The receiving end, matching [`BuryTx`].
enum BuryRx {
    Legacy(std::sync::mpsc::Receiver<BuryBatch>),
    Bounded(std::sync::mpsc::Receiver<BuryBatch>),
}

/// Approximate bytes a retired resource keeps held: a buffer its width, a
/// texture a packed estimate of its mip chain (as [`crate::resource::element`]
/// sizes formats; unknown formats count 0). Only asked with the reaper byte
/// budget on; the count cap [`BURY_MOST`] backstops what is not counted.
fn retired_resource_bytes(object: &ID3D12Resource) -> usize {
    // SAFETY: a live resource the caller holds a reference to.
    let desc = unsafe { object.GetDesc() };
    if desc.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER {
        return desc.Width as usize;
    }
    let Some((element, block)) = crate::resource::element(desc.Format.0 as u32) else {
        return 0;
    };
    let (depth, slices) = if desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D {
        (u64::from(desc.DepthOrArraySize), 1)
    } else {
        (1, u64::from(desc.DepthOrArraySize))
    };
    let mips = u64::from(desc.MipLevels).max(1);
    let mut chain = 0u64;
    for mip in 0..mips.min(64) {
        let w = (desc.Width >> mip).max(1).div_ceil(block);
        let h = (u64::from(desc.Height) >> mip).max(1).div_ceil(block);
        let d = (depth >> mip).max(1);
        chain = chain.saturating_add(w.saturating_mul(h).saturating_mul(d).saturating_mul(element));
    }
    chain
        .saturating_mul(slices)
        .saturating_mul(u64::from(desc.SampleDesc.Count).max(1)) as usize
}

/// Hands a batch to the bounded reaper when its bytes fit the budget: `None`
/// when the worker took it, `Some(batch)` when the caller must drop it (a
/// batch over the budget on its own, retained bytes over the budget, or the
/// channel full or gone). The byte count is paired on every path: added
/// before the send, taken back on each fallback, and taken off by the worker
/// after it drops the batch.
fn reaper_try_offload<T>(
    batch_bytes: usize,
    batch: T,
    send: impl FnOnce((usize, T)) -> Result<(), std::sync::mpsc::TrySendError<(usize, T)>>,
) -> Option<T> {
    if batch_bytes > REAPER_BYTE_BUDGET {
        return Some(batch);
    }
    let prev = REAPER_BYTES.fetch_add(batch_bytes, Ordering::Relaxed);
    if prev.saturating_add(batch_bytes) > REAPER_BYTE_BUDGET {
        REAPER_BYTES.fetch_sub(batch_bytes, Ordering::Relaxed);
        return Some(batch);
    }
    match send((batch_bytes, batch)) {
        Ok(()) => None,
        Err(
            std::sync::mpsc::TrySendError::Full((bytes, batch))
            | std::sync::mpsc::TrySendError::Disconnected((bytes, batch)),
        ) => {
            if bytes != 0 {
                REAPER_BYTES.fetch_sub(bytes, Ordering::Relaxed);
            }
            Some(batch)
        }
    }
}

/// Notes, once and then every thousandth time, that the caller dropped
/// retired objects itself ([`bury`]).
fn bury_caller_note(reason: &str) {
    let n = BURY_SEEN[1].fetch_add(1, Ordering::Relaxed) + 1;
    if n == 1 || n.is_multiple_of(1000) {
        tracing::info!(
            times = n,
            waiting = BURY_WAITING.load(Ordering::Relaxed),
            most_waiting = BURY_SEEN[0].load(Ordering::Relaxed),
            "retired objects dropped by the caller: {reason}"
        );
    }
}

/// Drops what waited for submissions up to `finished` ([`bury_lag`]). The
/// numbers come in order, but for threads that overtake each other: one of
/// those is dropped a little later than it could be.
fn bury(finished: u64) {
    uav_pool::drain_retired_uavs(finished);
    let finished = finished.saturating_sub(bury_lag());
    let done: Vec<(u64, Retired)> = {
        let mut retired = RETIRED.lock().unwrap_or_else(|e| e.into_inner());
        let n = retired.iter().take_while(|(at, _)| *at <= finished).count();
        if n == 0 {
            return;
        }
        retired.drain(..n).collect()
    };
    // Dropped by a dedicated thread (`VICTORY_BURY_ASIDE=0` restores inline
    // drops). Avoids 10–27 ms stalls on the landing thread when thousands of
    // retired COM objects and descriptor refs drop together. With the reaper
    // hygiene on (`VICTORY_OPT_RELEASE_HELD`, the default) the channel holds
    // at most 64 batches, the worker runs below normal so it does not take
    // cycles from the submit threads, and retained bytes stay under
    // [`REAPER_BYTE_BUDGET`]: a batch that does not fit drops on the caller,
    // as when the count cap is reached. `=0` restores the old unbounded
    // channel at normal priority.
    static ASIDE: OnceLock<Option<BuryTx>> = OnceLock::new();
    let aside = ASIDE.get_or_init(|| {
        if std::env::var_os("VICTORY_BURY_ASIDE").is_some_and(|v| v == "0") {
            return None;
        }
        let (sender, receiver) = if opt_release_held() {
            let (tx, rx) = std::sync::mpsc::sync_channel::<BuryBatch>(64);
            (BuryTx::Bounded(tx), BuryRx::Bounded(rx))
        } else {
            let (tx, rx) = std::sync::mpsc::channel::<BuryBatch>();
            (BuryTx::Legacy(Mutex::new(tx)), BuryRx::Legacy(rx))
        };
        std::thread::Builder::new()
            .name("victory-bury".into())
            .spawn(move || {
                if matches!(receiver, BuryRx::Bounded(_)) {
                    use windows_sys::Win32::System::Threading::{
                        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
                    };
                    // SAFETY: the pseudo-handle of this thread only.
                    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
                }
                loop {
                    let got = match &receiver {
                        BuryRx::Legacy(rx) => rx.recv(),
                        BuryRx::Bounded(rx) => rx.recv(),
                    };
                    let Ok((bytes, gone)) = got else { break };
                    let _dropping = crate::timeline::span("retired objects dropped");
                    let n = gone.len() as u64;
                    drop(gone);
                    BURY_WAITING.fetch_sub(n, Ordering::Relaxed);
                    if bytes != 0 {
                        REAPER_BYTES.fetch_sub(bytes, Ordering::Relaxed);
                    }
                }
            })
            .ok()
            .map(|_| sender)
    });
    match aside {
        Some(tx) if BURY_WAITING.load(Ordering::Relaxed) < BURY_MOST => {
            let n = done.len() as u64;
            let waiting = BURY_WAITING.fetch_add(n, Ordering::Relaxed) + n;
            BURY_SEEN[0].fetch_max(waiting, Ordering::Relaxed);
            let batch_bytes = done.iter().fold(0usize, |acc, (_, r)| acc.saturating_add(r.bytes()));
            let caller_drops = match tx {
                BuryTx::Bounded(sync) => {
                    reaper_try_offload(batch_bytes, done, |batch| sync.try_send(batch)).map(|batch| {
                        drop(batch);
                        "the reaper is full or over its byte budget (VICTORY_OPT_RELEASE_HELD)"
                    })
                }
                BuryTx::Legacy(sender) => {
                    match sender.lock().unwrap_or_else(|e| e.into_inner()).send((0, done)) {
                        Ok(()) => None,
                        Err(back) => {
                            drop(back.0);
                            Some("the thread that drops them is gone (VICTORY_BURY_ASIDE)")
                        }
                    }
                }
            };
            if let Some(reason) = caller_drops {
                BURY_WAITING.fetch_sub(n, Ordering::Relaxed);
                bury_caller_note(reason);
            }
        }
        _ => {
            if aside.is_some() {
                bury_caller_note("the thread that drops them is behind (VICTORY_BURY_ASIDE)");
            }
            drop(done);
        }
    }
}

#[cfg(test)]
mod reaper_hygiene_tests {
    use super::{
        BURY_MOST, BURY_SEEN, BURY_WAITING, REAPER_BYTES, REAPER_BYTE_BUDGET, RETIRED, RETIREMENTS,
        Retired, bury, bury_lag, reaper_try_offload, release_held_flag_on, retire, retire_drops_at_once,
    };
    use std::sync::atomic::Ordering;

    #[test]
    fn release_held_flag_unset_or_other_values_leave_the_hygiene_on() {
        use std::ffi::OsStr;
        assert!(release_held_flag_on(None));
        for v in ["1", "on", ""] {
            assert!(release_held_flag_on(Some(OsStr::new(v))), "{v:?} should leave it on");
        }
    }

    #[test]
    fn release_held_flag_zero_or_off_turns_it_off_even_with_spaces() {
        use std::ffi::OsStr;
        for v in ["0", "off", "OFF", "Off", "0 ", " 0", "off ", "\t0\r\n"] {
            assert!(!release_held_flag_on(Some(OsStr::new(v))), "{v:?} should turn it off");
        }
    }

    #[test]
    fn an_object_drops_at_once_only_without_lag_and_settled() {
        // With a lag nothing drops at once, even long-settled objects: the
        // page-fault device losses of 2026-11-25 are why the lag is there.
        for lag in [1u64, 16, 64] {
            for (started, finished) in [(0u64, 0u64), (5, 100), (100, 100), (u64::MAX, u64::MAX)] {
                assert!(!retire_drops_at_once(lag, started, finished));
            }
        }
        assert!(retire_drops_at_once(0, 0, 0));
        assert!(retire_drops_at_once(0, 5, 100));
        assert!(retire_drops_at_once(0, 100, 100));
        assert!(!retire_drops_at_once(0, 101, 100));
    }

    #[test]
    fn retire_waits_while_the_bury_lag_holds() {
        if bury_lag() == 0 {
            return; // VICTORY_BURY_LAG=0 in the environment: nothing to hold.
        }
        let before = RETIRED.lock().unwrap_or_else(|e| e.into_inner()).len();
        let at_once = RETIREMENTS[0].load(Ordering::Relaxed);
        retire(0x517eu64); // a marker with no COM inside
        let mut retired = RETIRED.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(retired.len(), before + 1);
        assert_eq!(RETIREMENTS[0].load(Ordering::Relaxed), at_once);
        // Take the marker back out so other tests see a clean queue.
        let (_, last) = retired.pop_back().expect("the retired marker");
        assert!(matches!(&last, Retired::Any(b) if b.downcast_ref::<u64>() == Some(&0x517e)));
    }

    #[test]
    fn reaper_bytes_pair_on_over_budget_fallbacks() {
        let base = REAPER_BYTES.load(Ordering::Relaxed);
        // A batch over the budget on its own never touches the count.
        let back = reaper_try_offload(REAPER_BYTE_BUDGET + 1, vec![1u64], |_| panic!("must not send"));
        assert_eq!(back, Some(vec![1u64]));
        assert_eq!(REAPER_BYTES.load(Ordering::Relaxed), base);
        // Retained bytes near the budget: the add is taken back.
        REAPER_BYTES.fetch_add(REAPER_BYTE_BUDGET - 1, Ordering::Relaxed);
        let back = reaper_try_offload(2, vec![2u64], |_| panic!("must not send"));
        assert_eq!(back, Some(vec![2u64]));
        assert_eq!(REAPER_BYTES.load(Ordering::Relaxed), base + REAPER_BYTE_BUDGET - 1);
        REAPER_BYTES.fetch_sub(REAPER_BYTE_BUDGET - 1, Ordering::Relaxed);
        assert_eq!(REAPER_BYTES.load(Ordering::Relaxed), base);
    }

    #[test]
    fn reaper_bytes_pair_on_full_and_disconnected() {
        let base = REAPER_BYTES.load(Ordering::Relaxed);
        for full in [true, false] {
            let back = reaper_try_offload(4096, vec![3u64], |(bytes, batch)| {
                Err(if full {
                    std::sync::mpsc::TrySendError::Full((bytes, batch))
                } else {
                    std::sync::mpsc::TrySendError::Disconnected((bytes, batch))
                })
            });
            assert_eq!(back, Some(vec![3u64]));
            assert_eq!(REAPER_BYTES.load(Ordering::Relaxed), base);
        }
        // Taken by the worker: the count stays until the worker drops it.
        assert!(reaper_try_offload(4096, vec![4u64], |_| Ok(())).is_none());
        assert_eq!(REAPER_BYTES.load(Ordering::Relaxed), base + 4096);
        REAPER_BYTES.fetch_sub(4096, Ordering::Relaxed); // the worker's part
        assert_eq!(REAPER_BYTES.load(Ordering::Relaxed), base);
    }

    #[test]
    fn a_full_bounded_channel_falls_back_without_blocking() {
        let base = REAPER_BYTES.load(Ordering::Relaxed);
        let (tx, rx) = std::sync::mpsc::sync_channel::<super::BuryBatch>(64);
        // Fill every slot; nothing receives, as a worker that fell behind.
        for i in 0..64u64 {
            let batch = vec![(i, Retired::Any(Box::new(i)))];
            assert!(reaper_try_offload(1024, batch, |m| tx.try_send(m)).is_none());
        }
        assert_eq!(REAPER_BYTES.load(Ordering::Relaxed), base + 64 * 1024);
        // The 65th finds the channel full: it comes back to the caller at
        // once, with its bytes taken off the count.
        let batch = vec![(64u64, Retired::Any(Box::new(64u64)))];
        let back = reaper_try_offload(1024, batch, |m| tx.try_send(m));
        assert!(back.is_some());
        assert_eq!(REAPER_BYTES.load(Ordering::Relaxed), base + 64 * 1024);
        drop(back);
        // The worker's part: drain and take the bytes off.
        drop(tx);
        while let Ok((bytes, batch)) = rx.recv() {
            drop(batch);
            REAPER_BYTES.fetch_sub(bytes, Ordering::Relaxed);
        }
        assert_eq!(REAPER_BYTES.load(Ordering::Relaxed), base);
    }

    #[test]
    fn reaper_bytes_stay_paired_across_random_steps() {
        let base = REAPER_BYTES.load(Ordering::Relaxed);
        let (tx, rx) = std::sync::mpsc::sync_channel::<(usize, Vec<u64>)>(4);
        let mut inflight = 0usize;
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for step in 0..500u64 {
            let bytes = (next() % (REAPER_BYTE_BUDGET as u64 * 2)) as usize;
            match reaper_try_offload(bytes, vec![step], |m| tx.try_send(m)) {
                None => inflight += bytes,
                Some(back) => drop(back),
            }
            assert_eq!(REAPER_BYTES.load(Ordering::Relaxed), base + inflight, "step {step}");
            // The worker drains now and then.
            if next() % 3 == 0 {
                while let Ok((bytes, batch)) = rx.try_recv() {
                    drop(batch);
                    inflight -= bytes;
                    REAPER_BYTES.fetch_sub(bytes, Ordering::Relaxed);
                }
                assert_eq!(REAPER_BYTES.load(Ordering::Relaxed), base + inflight);
            }
        }
        drop(tx);
        while let Ok((bytes, batch)) = rx.recv() {
            drop(batch);
            inflight -= bytes;
            REAPER_BYTES.fetch_sub(bytes, Ordering::Relaxed);
        }
        assert_eq!(inflight, 0);
        assert_eq!(REAPER_BYTES.load(Ordering::Relaxed), base);
    }

    #[test]
    fn the_count_cap_still_drops_on_the_caller() {
        let aside_on = !std::env::var_os("VICTORY_BURY_ASIDE").is_some_and(|v| v == "0");
        // A settled entry of ours, with no COM inside.
        RETIRED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back((0, Retired::Any(Box::new(0xC0FFEEu64))));
        let waiting = BURY_WAITING.swap(BURY_MOST, Ordering::Relaxed);
        let notes = BURY_SEEN[1].load(Ordering::Relaxed);
        bury(u64::MAX);
        assert!(RETIRED.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
        assert_eq!(BURY_WAITING.load(Ordering::Relaxed), BURY_MOST);
        if aside_on {
            assert!(BURY_SEEN[1].load(Ordering::Relaxed) > notes);
        }
        BURY_WAITING.store(waiting, Ordering::Relaxed);
    }

    #[test]
    fn bury_offloads_and_the_worker_drains() {
        let waiting = BURY_WAITING.load(Ordering::Relaxed);
        let bytes = REAPER_BYTES.load(Ordering::Relaxed);
        RETIRED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back((0, Retired::Any(Box::new(vec![0u8; 4096]))));
        bury(u64::MAX);
        assert!(RETIRED.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
        // Inline (`VICTORY_BURY_ASIDE=0`) or by the worker: the counts come
        // back to what they were.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while BURY_WAITING.load(Ordering::Relaxed) != waiting {
            assert!(std::time::Instant::now() < deadline, "victory-bury did not drain");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(REAPER_BYTES.load(Ordering::Relaxed), bytes);
    }
}

/// Objects [`retire`] dropped at once (no submission was running) and
/// kept until a running submission finished, since the start.
static RETIREMENTS: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// What the layer did to the host's objects lately, newest last (sweeps
/// that let host copies go, pipeline library calls, saves and trims): said
/// once when the host device is removed ([`log_removal_context`]), with
/// what the submitting thread and the pipeline workers were doing at that
/// moment. A device the driver removes "internally" names no command, and
/// the pass that happens to notice first names only the view it was at:
/// the three such losses of runs 72, 73 and 82 each came within 5 ms of a
/// pipeline library call that no line of the log tied to them.
/// `VICTORY_TRAIL=0`: nothing is kept and nothing is said.
static TRAIL: Mutex<std::collections::VecDeque<(u64, u32, String)>> = Mutex::new(std::collections::VecDeque::new());
/// The entries kept.
const TRAIL_MOST: usize = 96;

fn trail_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TRAIL").is_none_or(|v| v != "0"))
}

/// Microseconds since the first call.
pub(crate) fn now_us() -> u64 {
    static EPOCH: OnceLock<std::time::Instant> = OnceLock::new();
    EPOCH.get_or_init(std::time::Instant::now).elapsed().as_micros() as u64
}

/// The calling thread, as the log's other lines name threads.
pub(crate) fn thread_id() -> u32 {
    // SAFETY: a plain query.
    unsafe { windows::Win32::System::Threading::GetCurrentThreadId() }
}

/// Notes something done to the host's objects ([`TRAIL`]); `what` is only
/// run when the trail is kept.
pub(crate) fn trail(what: impl FnOnce() -> String) {
    if !trail_on() {
        return;
    }
    let entry = (now_us(), thread_id(), what());
    let mut trail = TRAIL.lock().unwrap_or_else(|e| e.into_inner());
    if trail.len() >= TRAIL_MOST {
        trail.pop_front();
    }
    trail.push_back(entry);
}

/// What the submitting thread is doing (0 nothing: between submissions,
/// 1 preparing one, 2 waiting for the card to run it, 3 copying back what
/// it wrote), the lists of that submission, and since when ([`now_us`]).
static SUBMITTING: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

fn submitting(phase: u64, lists: usize) {
    SUBMITTING[1].store(lists as u64, Ordering::Relaxed);
    SUBMITTING[2].store(now_us(), Ordering::Relaxed);
    SUBMITTING[0].store(phase, Ordering::Relaxed);
}

/// Lock-free one-line summary of the submitting thread for `crate::stall::say`.
pub(crate) fn submitting_now() -> String {
    let phase = match SUBMITTING[0].load(Ordering::Relaxed) {
        0 => "between submissions",
        1 => "preparing a submission",
        2 => "waiting for the card",
        _ => "copying back",
    };
    let lists = SUBMITTING[1].load(Ordering::Relaxed);
    let since = SUBMITTING[2].load(Ordering::Relaxed);
    let elapsed_ms = if since == 0 {
        0.0
    } else {
        now_us().saturating_sub(since) as f64 / 1000.0
    };
    format!(
        "submitting thread: {phase} ({lists} lists, {elapsed_ms:.1} ms); submissions started {} finished {}",
        STARTED.load(Ordering::Relaxed),
        FINISHED.load(Ordering::Relaxed),
    )
}

/// Per-frame microsecond breakdown slots for hitch diagnostics (`VICTORY_HITCH_MS`).
/// Ported from VODKA (`crates/larp-gpu/src/host.rs`, GPL-3.0-or-later).
pub(crate) const HITCH_PRESENT: usize = 0;
pub(crate) const HITCH_DLSSFG: usize = 1;
pub(crate) const HITCH_PREP: usize = 2;
#[allow(dead_code)]
pub(crate) const HITCH_PRE_PREP: usize = 3;
pub(crate) const HITCH_GPU_WAIT: usize = 4;
pub(crate) const HITCH_THIN_WAIT: usize = 5;
pub(crate) const HITCH_REFLEX: usize = 6;
pub(crate) const HITCH_FRAME_WAIT: usize = 7;
#[allow(dead_code)]
pub(crate) const HITCH_HEAPFEED: usize = 8;
pub(crate) const HITCH_PSO_WAIT: usize = 9;
static HITCH_US: [std::sync::atomic::AtomicU64; 10] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 10];
static HITCH_DRAWN_PREV: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[inline]
pub(crate) fn note_hitch_us(slot: usize, us: u64) {
    if us > 0 && hitch_threshold_us() != 0 {
        HITCH_US[slot].fetch_add(us, Ordering::Relaxed);
    }
}

fn parse_hitch_ms(raw: Option<&str>) -> u64 {
    raw.and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(65)
        .saturating_mul(1000)
}

fn hitch_threshold_us() -> u64 {
    static THRESH: OnceLock<u64> = OnceLock::new();
    *THRESH.get_or_init(|| parse_hitch_ms(std::env::var("VICTORY_HITCH_MS").ok().as_deref()))
}

/// What was going on when the host device went: whether a submission was
/// on the card, the pipeline library's state and the calls running in it,
/// and the trail.
pub(crate) fn removal_context() -> String {
    use std::fmt::Write;
    let now = now_us();
    let ms = |at: u64| now.saturating_sub(at) as f64 / 1000.0;
    let phase = match SUBMITTING[0].load(Ordering::Relaxed) {
        0 => "between submissions (nothing of ours was running on the card)",
        1 => "preparing a submission (nothing of ours was running on the card)",
        2 => "waiting for the card to run a submission",
        _ => "copying back what a submission wrote (nothing of ours was running on the card)",
    };
    let mut text = format!(
        "the submitting thread was {phase}, of {} lists, for {:.1} ms; {}; objects let go at once {} and after a running submission {}; submissions started {} finished {}",
        SUBMITTING[1].load(Ordering::Relaxed),
        ms(SUBMITTING[2].load(Ordering::Relaxed)),
        crate::pipeline::library_removal_note(),
        RETIREMENTS[0].load(Ordering::Relaxed),
        RETIREMENTS[1].load(Ordering::Relaxed),
        STARTED.load(Ordering::Relaxed),
        FINISHED.load(Ordering::Relaxed),
    );
    let trail = TRAIL.lock().unwrap_or_else(|e| e.into_inner());
    let _ = write!(text, "; the last {} things done, newest last:", trail.len());
    for (at, thread, what) in trail.iter() {
        let _ = write!(text, "\n  {:.1} ms before, thread {thread}: {what}", ms(*at));
    }
    text
}

/// Says [`removal_context`] in the log, once: called by whoever finds the
/// host device removed.
pub(crate) fn log_removal_context() {
    static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !(trail_on() || dred_any()) || SAID.swap(true, Ordering::Relaxed) {
        return;
    }
    tracing::error!("when the host device went: {}", removal_context());
    if dred_any() {
        let data = host().map(|h| h.removal_data(&[])).unwrap_or_default();
        tracing::error!("device-removed data{}", if data.is_empty() { "; none" } else { &data });
    }
}

/// Time spent in submissions since the last frame-rate line, in
/// microseconds: preparing them on the CPU (title memory copies, texture
/// detiling), then waiting for the GPU.
static SUBMISSION_US: [std::sync::atomic::AtomicU64; 2] =
    [std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0)];

/// After submissions: shader-written ranges compared and copied back into
/// title memory (microseconds, bytes that differed), since the last
/// frame-rate line.
static COPY_BACK: [std::sync::atomic::AtomicU64; 2] =
    [std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0)];

/// The card's clock, for the frame line of every run, in microseconds since
/// the last one: how long the card had nothing of ours queued; how much of
/// that while the thread that holds the submission lock was working (the
/// card idle behind us: preparing and copying back are done with the card
/// standing); and how long that thread stood waiting for the card.
///
/// Every send of lists to the queue is followed by a signal on a fence of
/// the clock's own ([`Host::card_sent`]). A thread of the clock waits for
/// the newest signal and notes the moment the card reached it with nothing
/// newer sent; the next send ends that idle stretch.
static CARD_CLOCK_US: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// Of the thread that holds the submission lock: the microseconds it has
/// worked so far (preparing, copying back; not its waits for the card), and
/// since when it works now ([`now_us`] plus one; 0: it does not).
static WORKING: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// The thread that holds the submission lock starts (`on`) or stops
/// working; whether it worked until now.
fn working(on: bool) -> bool {
    let now = now_us() + 1;
    let since = WORKING[1].swap(if on { now } else { 0 }, Ordering::Relaxed);
    if since != 0 {
        WORKING[0].fetch_add(now.saturating_sub(since), Ordering::Relaxed);
    }
    since != 0
}

/// [`WORKING`] as of now: microseconds worked so far.
fn worked() -> u64 {
    let since = WORKING[1].load(Ordering::Relaxed);
    let now = if since != 0 { (now_us() + 1).saturating_sub(since) } else { 0 };
    WORKING[0].load(Ordering::Relaxed) + now
}

/// The thread that holds the submission lock stood waiting for the card
/// from `since` until now ([`CARD_CLOCK_US`]).
fn stood(since: std::time::Instant) {
    CARD_CLOCK_US[2].fetch_add(since.elapsed().as_micros() as u64, Ordering::Relaxed);
}

/// What [`CARD_CLOCK_US`] is measured with.
struct CardClock {
    fence: ID3D12Fence,
    /// Signals sent so far; and, while the card has reached the last of
    /// them, since when and what [`worked`] said then.
    state: Mutex<(u64, Option<(std::time::Instant, u64)>)>,
    sent: std::sync::Condvar,
}

// SAFETY: a fence (free-threaded) behind a lock.
unsafe impl Send for CardClock {}
// SAFETY: as above.
unsafe impl Sync for CardClock {}

/// The clock's thread: waits for the newest signal sent and notes when the
/// card got there with nothing newer behind it.
fn card_clock_watch(clock: &'static CardClock) {
    // SAFETY: a plain event of our own.
    let Ok(event) = (unsafe { CreateEventW(None, false, false, None) }) else {
        return;
    };
    let mut seen = 0;
    loop {
        let target = {
            let mut state = clock.state.lock().unwrap_or_else(|e| e.into_inner());
            while state.0 == seen {
                state = clock.sent.wait(state).unwrap_or_else(|e| e.into_inner());
            }
            state.0
        };
        // SAFETY: the clock's fence and this thread's event.
        if unsafe { clock.fence.SetEventOnCompletion(target, event) }.is_ok() {
            cardwait::wait(event, "card clock", || {});
        }
        seen = target;
        let mut state = clock.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.0 == target && state.1.is_none() {
            state.1 = Some((std::time::Instant::now(), worked()));
        }
    }
}

/// For the frame-rate line: [`CARD_CLOCK_US`] per frame, `ms` being the
/// frame's time. Returns the estimated GPU busy percentage (`0.0..=100.0`).
fn card_clock_line(frames: f64, ms: f64) -> f64 {
    let [idle, behind, stood] = [0, 1, 2].map(|i| CARD_CLOCK_US[i].swap(0, Ordering::Relaxed) as f64 / 1000.0 / frames);
    let busy = if ms > 0.0 {
        (100.0 * (1.0 - idle / ms)).clamp(0.0, 100.0)
    } else {
        0.0
    };
    tracing::info!(
        "the card's clock per frame: nothing of ours queued {idle:.1} ms (the card about {busy:.0}% busy by this count), \
         {behind:.1} ms of that while the submitting thread was working (the card idle behind us), the rest while the title \
         had not submitted; the submitting thread stood waiting for the card {stood:.1} ms"
    );
    busy
}

/// Of the preparing: title memory copies (microseconds, bytes) and texture
/// refreshes (microseconds, bytes hashed), since the last frame-rate line.
pub(crate) static PREPARING: [std::sync::atomic::AtomicU64; 4] = [
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
];

/// Host buffers made since the start, as (count, bytes): in the upload heap
/// (staging, list scratch), shared with the processor (host copies of title
/// memory) and the graphics card's own (indirect arguments, twins' copies).
/// For the memory line: against what is alive, they show what was let go.
pub(crate) static MADE: [std::sync::atomic::AtomicU64; 6] = [const { std::sync::atomic::AtomicU64::new(0) }; 6];

/// What of that is alive now, for the memory line (`MADE` counts what was
/// ever made: 42,607 upload buffers, 77.9 GB, in five minutes of run 60,
/// and nothing said how many were alive): host lists; the lists' scratch
/// chunks and their bytes; of those, the chunks no list holds (kept for the
/// next list, [`Spare`]) and their bytes; chunks taken from those kept
/// instead of made, since the start; and the lists' other upload buffers
/// (texture data copied from buffers, scratch too big for a chunk) and
/// their bytes.
pub(crate) static ALIVE: [std::sync::atomic::AtomicU64; 8] = [const { std::sync::atomic::AtomicU64::new(0) }; 8];

/// About host lists, for the memory line: lists made by the host since the
/// start; preludes made (a list's second allocator and list, made when it
/// first needs one, [`lazy_prelude`]); and, in diagnostics builds, the
/// bytes the process's private memory grew by while lists were being made
/// (what a list costs: host objects with the driver's command memory; 631
/// lists were alive in run 65, each with a prelude it may never use).
/// Then the lists alive that were never reset since they were made: the
/// host sides of title lists the title made and has not used (a host list
/// cost 0.68 MB of private memory in run 69: 431 MB for the 632 the title
/// makes at its start).
pub(crate) static LISTS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// The process's private bytes (diagnostics: around the making of lists).
#[cfg(feature = "diagnostics")]
fn private_bytes() -> u64 {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: our own process and a sized structure.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    c.PagefileUsage as u64
}

/// What the runtime does when the host GPU fails for good: report it like a
/// crash and end the run. The console has no such state, and carrying on
/// draws nothing at seconds per frame.
static ON_FAILURE: OnceLock<fn(&str) -> !> = OnceLock::new();

/// Sets what a host GPU failure does (the runtime's crash report).
pub fn on_failure(report: fn(&str) -> !) {
    let _ = ON_FAILURE.set(report);
}

/// Ends the run on a host GPU failure: what failed, the removal reason and
/// the debug layer's first error, if any (`VICTORY_D3D12_DEBUG=1` in a
/// diagnostics build names the command).
pub(crate) fn fail(what: std::fmt::Arguments) -> ! {
    let mut text = what.to_string();
    // Whether the device was found removed: Aftermath waits for its dump.
    #[cfg(feature = "aftermath")]
    let mut removed = false;
    if let Some(host) = host() {
        // SAFETY: a plain query.
        if let Err(e) = unsafe { host.device.GetDeviceRemovedReason() } {
            #[cfg(feature = "aftermath")]
            {
                removed = true;
            }
            text.push_str(&format!("; device removed: {e}"));
            log_removal_context();
            crate::tdr::note_removal();
        }
        match host.log_messages() {
            Some(first) => text.push_str(&format!("; debug layer: {first}")),
            None if host.messages.is_none() => text.push_str(
                "; a diagnostics build with VICTORY_D3D12_DEBUG=1 names the command",
            ),
            None => {}
        }
    }
    tracing::error!("{text}");
    // Tests have no log: the reason goes to their output.
    #[cfg(test)]
    eprintln!("host GPU failure: {text}");
    // The card driver's dump of the fault, if Aftermath is on: written by
    // a thread of the driver's, which the end of the process would cut off.
    #[cfg(feature = "aftermath")]
    if removed {
        crate::aftermath::wait_dump();
    }
    match ON_FAILURE.get() {
        Some(report) => report(&text),
        None => std::process::abort(),
    }
}

static HOST: OnceLock<Option<Host>> = OnceLock::new();

/// The host GPU if it has already been initialized, without triggering lazy
/// device creation.
pub(crate) fn host_if_initialized() -> Option<&'static Host> {
    HOST.get()?.as_ref()
}

/// The host GPU if it is made already.
#[cfg(feature = "diagnostics")]
pub(crate) fn made_host() -> Option<&'static Host> {
    host_if_initialized()
}

/// `D3D12_ERROR_INVALID_REDIST` (`0x887E0003`): the executable exported
/// `D3D12SDKVersion` for the DirectX 12 Agility SDK, but `D3D12\D3D12Core.dll`
/// next to it is missing or does not match the requested SDK version.
pub(crate) const D3D12_ERROR_INVALID_REDIST: windows::core::HRESULT =
    windows::core::HRESULT(0x887E_0003_u32 as i32);

pub(crate) fn invalid_redist_message() -> String {
    let expected = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("D3D12").join("D3D12Core.dll")))
        .map_or_else(
            || ".\\D3D12\\D3D12Core.dll".to_owned(),
            |p| p.display().to_string(),
        );
    format!(
        "D3D12_ERROR_INVALID_REDIST (0x887E0003): DirectX 12 Agility SDK runtime \
         not found or version mismatch (expected `{expected}`). \
         Run `cargo xtask agility` (or copy `D3D12Core.dll` from \
         `Microsoft.Direct3D.D3D12` 1.620.2 into the `D3D12\\` folder next to \
         the executable)."
    )
}

#[cfg(test)]
fn has_shader_model_6_6(device: &ID3D12Device) -> bool {
    let mut sm = D3D12_FEATURE_DATA_SHADER_MODEL {
        HighestShaderModel: D3D_SHADER_MODEL_6_6,
    };
    // SAFETY: writes `sm` of the given size.
    let ok = unsafe {
        device
            .CheckFeatureSupport(
                D3D12_FEATURE_SHADER_MODEL,
                (&raw mut sm).cast(),
                size_of_val(&sm) as u32,
            )
            .is_ok()
    };
    ok && sm.HighestShaderModel.0 >= D3D_SHADER_MODEL_6_6.0
}

#[cfg(test)]
fn test_agility_device() -> Option<ID3D12Device> {
    use std::ffi::CString;
    use windows::core::PCSTR;

    const AGILITY_SDK_VERSION: u32 = 620;
    struct Factory(ID3D12DeviceFactory);
    // SAFETY: `ID3D12DeviceFactory` is free-threaded per the D3D12 Agility SDK spec.
    unsafe impl Send for Factory {}
    // SAFETY: as above.
    unsafe impl Sync for Factory {}

    static FACTORY: OnceLock<Option<Factory>> = OnceLock::new();
    let factory = FACTORY
        .get_or_init(|| {
            let exe = std::env::current_exe().ok()?;
            let exe_dir = exe.parent()?;
            let mut candidates: Vec<CString> = Vec::new();
            for (rel, dir) in [
                (".\\D3D12\\", Some(exe_dir.join("D3D12"))),
                ("..\\D3D12\\", exe_dir.parent().map(|p| p.join("D3D12"))),
            ] {
                if let Some(dir) = dir
                    && dir.join("D3D12Core.dll").is_file()
                {
                    if let Some(abs) = dir.to_str()
                        && let Ok(c) = CString::new(format!("{abs}\\"))
                    {
                        candidates.push(c);
                    }
                    if let Ok(c) = CString::new(rel) {
                        candidates.push(c);
                    }
                }
            }
            if candidates.is_empty() {
                return None;
            }
            // SAFETY: plain D3D12 Agility SDK factory creation with NUL-terminated ASCII paths.
            unsafe {
                let mut config: Option<ID3D12SDKConfiguration1> = None;
                D3D12GetInterface(&CLSID_D3D12SDKConfiguration, &mut config).ok()?;
                let config = config?;
                for path in candidates {
                    if let Ok(factory) = config.CreateDeviceFactory::<_, ID3D12DeviceFactory>(
                        AGILITY_SDK_VERSION,
                        PCSTR(path.as_ptr().cast()),
                    ) {
                        return Some(Factory(factory));
                    }
                }
            }
            None
        })
        .as_ref()?
        .0
        .clone();

    let mut device: Option<ID3D12Device> = None;
    // SAFETY: creates a default hardware device from the Agility SDK factory.
    unsafe {
        factory
            .CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut device)
            .ok()?;
    }
    device.filter(has_shader_model_6_6)
}

/// The host GPU, created on first use; `None` without one (a run then
/// behaves as before: nothing executes).
pub(crate) fn host() -> Option<&'static Host> {
    HOST.get_or_init(|| match create() {
        Ok(host) => {
            #[cfg(not(test))]
            crate::drivercache::start();
            Some(host)
        }
        Err(e) if e.code() == D3D12_ERROR_INVALID_REDIST => {
            tracing::error!(error = %e, "{}", invalid_redist_message());
            None
        }
        Err(e) => {
            tracing::warn!(error = %e, "no host D3D12 device; command lists will not run");
            None
        }
    })
    .as_ref()
}

/// The host GPU if already created, without initializing it.
pub(crate) fn host_made() -> Option<&'static Host> {
    HOST.get().and_then(|o| o.as_ref())
}

/// Returns the host device-removed `HRESULT` if a host D3D12 device exists and
/// has been removed (TDR / driver reset), without initializing the host.
pub(crate) fn device_removed_reason() -> Option<crate::object::HRESULT> {
    let host = host_made()?;
    // SAFETY: plain COM call on our live host D3D12 device.
    unsafe { host.device.GetDeviceRemovedReason() }.err().map(|e| e.code().0)
}

fn create() -> windows::core::Result<Host> {
    // SAFETY: plain D3D12 object creation with valid descriptions.
    unsafe {
        // The debug layer only in builds with diagnostics.
        let debug = cfg!(feature = "diagnostics") && crate::switch::on("VICTORY_D3D12_DEBUG");
        if debug {
            let mut layer: Option<ID3D12Debug> = None;
            match D3D12GetDebugInterface(&mut layer) {
                Ok(()) => layer.iter().for_each(|l| l.EnableDebugLayer()),
                Err(e) => tracing::warn!(error = %e, "no D3D12 debug layer"),
            }
            // GPU-based validation (`VICTORY_D3D12_GBV`): out-of-range
            // descriptor heap indices and the like become messages naming
            // the command instead of page faults. Without state tracking
            // (directly indexed textures are not transitioned).
            if crate::switch::on("VICTORY_D3D12_GBV")
                && let Some(l) = &layer
            {
                if let Ok(d1) = l.cast::<ID3D12Debug1>() {
                    d1.SetEnableGPUBasedValidation(true);
                }
                if let Ok(d2) = l.cast::<ID3D12Debug2>() {
                    d2.SetGPUBasedValidationFlags(
                        D3D12_GPU_BASED_VALIDATION_FLAGS_DISABLE_STATE_TRACKING,
                    );
                }
                tracing::info!("GPU-based validation on");
            }
        }
        // Diagnostics: device-removed data (the command that faulted, the
        // faulting address), read when the device is removed.
        if dred_any() {
            let mut dred: Option<ID3D12DeviceRemovedExtendedDataSettings> = None;
            if D3D12GetDebugInterface(&mut dred).is_ok()
                && let Some(dred) = dred
            {
                if dred_on() || dred_light() {
                    dred.SetAutoBreadcrumbsEnablement(D3D12_DRED_ENABLEMENT_FORCED_ON);
                }
                dred.SetPageFaultEnablement(D3D12_DRED_ENABLEMENT_FORCED_ON);
                tracing::info!(
                    breadcrumbs = dred_on() || dred_light(),
                    markers = dred_on(),
                    "crash tracing on (device-removed data)"
                );
            } else {
                tracing::warn!("crash tracing asked for and not there: no device-removed data settings");
            }
        }
        // NVIDIA's Aftermath takes no device made before it was enabled
        // (`VICTORY_AFTERMATH=<folder>`, the `aftermath` feature).
        #[cfg(feature = "aftermath")]
        crate::aftermath::enable();
        let mut device: Option<ID3D12Device> = None;
        // Diagnostics: the software adapter, on which a shader's wild access
        // is an access violation in this process (a crash report with the
        // address and instruction) instead of a GPU fault and driver reset.
        if cfg!(feature = "diagnostics") && crate::switch::on("VICTORY_D3D12_WARP") {
            let adapter = warp_adapter()?;
            D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device)?;
            tracing::info!("host device on the software adapter (WARP)");
        } else {
            D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut device)?;
            // Whether a GPU hang ends the run or freezes the PC (#1054).
            crate::tdr::log();
        }
        let device = device.ok_or_else(windows::core::Error::empty)?;
        #[cfg(test)]
        let device = if !has_shader_model_6_6(&device)
            && !(cfg!(feature = "diagnostics") && crate::switch::on("VICTORY_D3D12_WARP"))
            && let Some(agility) = test_agility_device()
        {
            agility
        } else {
            device
        };
        // The driver tracks the resources made after this (Aftermath).
        #[cfg(feature = "aftermath")]
        crate::aftermath::initialize(&device);
        // Before anything is made with it (`VICTORY_RECORD`).
        #[cfg(feature = "diagnostics")]
        crate::replay::record::from_env(&device);
        // Static samplers in one deterministic order across every process so
        // the NVIDIA driver's pipeline cache finds them on every launch.
        crate::pipeline::samplers::prime(&device);
        // `VICTORY_D3D12_BACKGROUND=0`: the runtime's background work (the
        // driver compiling shaders again on the "D3D Background Thread"s,
        // for minutes after pipelines were made or loaded) is switched off.
        // An experiment: while those threads ran, the same shot took
        // 1,000-1,200 ms a frame, and 830-950 ms from the moment they
        // stopped (run 54, 08:32:01 to 08:32:06). Left as it is by default:
        // whether the card is slower with the shaders it then keeps is not
        // known.
        if std::env::var_os("VICTORY_D3D12_BACKGROUND").is_some_and(|v| v == "0")
            && let Ok(device6) = device.cast::<ID3D12Device6>()
        {
            let set = device6.SetBackgroundProcessingMode(
                D3D12_BACKGROUND_PROCESSING_MODE_DISABLE_BACKGROUND_WORK,
                D3D12_MEASUREMENTS_ACTION_KEEP_ALL,
                None,
                None,
            );
            tracing::info!(ok = set.is_ok(), "the host's background shader work is switched off (VICTORY_D3D12_BACKGROUND=0)");
        }
        let amd_id = crate::indirect::amd_device(&device);
        let amd = amd_id.is_some();
        HOST_IS_OLD_AMD.store(
            amd_id.is_some_and(crate::indirect::amd_rdna2_or_older),
            Ordering::Relaxed,
        );
        victory_shader::emit::set_host_nvidia(crate::indirect::vendor_id(&device) == Some(0x10DE));
        // the widest wave the GPU runs: 32 (NVIDIA) gets console wave64 compute programs whose
        // cross-lane code stays in 32-lane halves translated for waves of 32
        let mut o1 = D3D12_FEATURE_DATA_D3D12_OPTIONS1::default();
        if device
            .CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS1, (&raw mut o1).cast(), size_of_val(&o1) as u32)
            .is_ok()
        {
            tracing::info!(min = o1.WaveLaneCountMin, max = o1.WaveLaneCountMax, "host wave lanes");
            victory_shader::emit::set_host_max_wave(o1.WaveLaneCountMax);
            // (RDNA has waves of 32 and 64, the vendor's older cards of 64 alone.)
            victory_shader::emit::set_host_rdna(amd && o1.WaveLaneCountMin == 32 && o1.WaveLaneCountMax == 64);
        }
        // C2 HWRT: query D3D12 Raytracing Tier 1.1 support and gate inline hardware
        // ray queries cleanly (falls back to software BVH when unsupported).
        let rt_tier = raytracing_tier(&device);
        let hw_rt_supported = raytracing_supported(rt_tier);
        victory_shader::emit::set_host_hw_rt(hw_rt_supported);
        if std::env::var("VICTORY_HW_RT").is_ok_and(|v| v.trim() == "1") {
            let tier = tier_text(rt_tier.unwrap_or(D3D12_RAYTRACING_TIER_NOT_SUPPORTED.0));
            if hw_rt_supported {
                tracing::info!(tier, "VICTORY_HW_RT=1: host GPU supports DXR tier 1.1+ inline ray queries");
            } else {
                tracing::warn!(
                    tier,
                    "VICTORY_HW_RT=1 requested, but host GPU is below D3D12 Raytracing Tier 1.1; falling back to software BVH"
                );
            }
        }
        let messages = debug
            .then(|| device.cast::<ID3D12InfoQueue>().ok())
            .flatten();
        // Streamline is given the device (DLSS, `VICTORY_DLSS`); for frame
        // generation (`VICTORY_FRAMEGEN`) the direct queue is made through
        // its device proxy.
        let queue: ID3D12CommandQueue = match crate::streamline::device_made(&device) {
            Some(queue) => queue,
            None => device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                ..Default::default()
            })?,
        };
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
        let event = CreateEventW(None, false, false, None)?;
        let rtvs: ID3D12DescriptorHeap =
            device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                NumDescriptors: RTV_RING,
                ..Default::default()
            })?;
        let rtv_start = rtvs.GetCPUDescriptorHandleForHeapStart();
        let rtv_size = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV);
        let dsvs: ID3D12DescriptorHeap =
            device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_DSV,
                NumDescriptors: RTV_RING,
                ..Default::default()
            })?;
        let dsv_start = dsvs.GetCPUDescriptorHandleForHeapStart();
        let dsv_size = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_DSV);
        let adapter = CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))
            .and_then(|factory| factory.EnumAdapterByLuid::<IDXGIAdapter3>(device.GetAdapterLuid()))
            .ok();
        let hardware = adapter.as_ref().is_some_and(|a| {
            a.GetDesc1()
                .is_ok_and(|d| d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 == 0)
        });
        tracing::info!(
            allocator = crate::heap::name(),
            "the allocator of our own code (VICTORY_ALLOCATOR=system: the system's heap)"
        );
        tracing::info!(hardware, "host D3D12 device ready");
        let host = Host {
            device,
            queue,
            fence,
            submitted: Mutex::new(0),
            event,
            rtvs,
            rtv_start,
            rtv_size,
            dsvs,
            dsv_start,
            dsv_size,
            next_dsv: AtomicU32::new(0),
            messages,
            next_rtv: AtomicU32::new(0),
            presenter: Mutex::new(None),
            adapter,
            video_memory_cache: Mutex::new(None),
            root_signatures: Mutex::default(),
            aniso_point_mip: OnceLock::new(),
            fallback_view: OnceLock::new(),
            fallback_sampler: OnceLock::new(),
            texture_readbacks: ReadbackPool::new(),
            shared_uploads: ReadbackPool::new(),
            card_table_preludes: Mutex::default(),
            send_preludes: Mutex::default(),
            bake_sync: OnceLock::new(),
        };
        // B12: the host facts the per-hash NVIDIA shadow policy keys by.
        // Only the one matched program's cache entry takes them (its
        // `rules_for`), so a driver update invalidates that entry alone,
        // never the whole shader cache.
        victory_shader::emit::set_host_nvidia_shadow(host.is_nvidia_blackwell(), host.nvidia_driver_version());
        Ok(host)
    }
}

impl Host {
    /// The driver's version, as the system counts it (0: not known).
    pub(crate) fn driver(&self) -> i64 {
        let adapter = self.adapter.as_ref();
        // SAFETY: a plain query.
        adapter.map_or(0, |a| unsafe { a.CheckInterfaceSupport(&IDXGIDevice::IID) }.unwrap_or(0))
    }

    /// Whether the active adapter is an NVIDIA Blackwell GPU (RTX 50xx), by
    /// its DXGI description: scopes the B12 shadow policy's passes-off form
    /// to the cards whose `ptxas` ran out of memory, away from Ada/Ampere/
    /// Turing, where unoptimised code draws blocky shadows.
    pub(crate) fn is_nvidia_blackwell(&self) -> bool {
        let Some(adapter) = self.adapter.as_ref() else {
            return false;
        };
        // SAFETY: a plain DXGI descriptor query on the live adapter.
        let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
            return false;
        };
        if desc.VendorId != 0x10DE {
            return false;
        }
        let len = desc
            .Description
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(desc.Description.len());
        let name = String::from_utf16_lossy(&desc.Description[..len]);
        is_nvidia_blackwell_description(&name)
    }

    /// Converts the UMD version DXGI reports ([`Self::driver`]'s query) to
    /// NVIDIA's public driver version (e.g. `61742` for `617.42`).
    fn nvidia_driver_version_from_umd(umd: u64) -> u32 {
        let build = ((umd >> 16) & 0xffff) as u32;
        let revision = (umd & 0xffff) as u32;
        (build % 10) * 10_000 + revision
    }

    /// The NVIDIA display driver version in its public form (e.g. `61742`
    /// for `617.42`), via the same UMD query [`Self::driver`] makes;
    /// `None` on a non-NVIDIA adapter or when the query fails.
    pub(crate) fn nvidia_driver_version(&self) -> Option<u32> {
        let adapter = self.adapter.as_ref()?;
        // SAFETY: a plain DXGI descriptor query on the live adapter.
        let desc = unsafe { adapter.GetDesc1() }.ok()?;
        if desc.VendorId != 0x10DE {
            return None;
        }
        // SAFETY: the UMD version query for IDXGIDevice on this adapter.
        let umd = unsafe { adapter.CheckInterfaceSupport(&IDXGIDevice::IID) }.ok()? as u64;
        (umd != 0).then(|| Self::nvidia_driver_version_from_umd(umd))
    }
}

/// Whether an adapter's description names an NVIDIA Blackwell GPU (a port
/// of larp's `is_nvidia_blackwell_description`): the architecture's own
/// name, or the GeForce RTX 50xx series. The RTX 5000 Quadro/Ada cards are
/// not Blackwell despite the number. Pure, for testing.
pub(crate) fn is_nvidia_blackwell_description(description: &str) -> bool {
    let upper = description.to_ascii_uppercase();
    if upper.contains("BLACKWELL") {
        return true;
    }
    if upper.contains("QUADRO")
        || upper.contains("RTX 5000")
        || upper
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|w| w == "ADA")
    {
        return false;
    }
    upper.contains("RTX 50")
}

/// DXGI may return hardware for `EnumWarpAdapter` (notably under Proton).
/// Reject it before creating a device in diagnostics' software-only mode.
pub(crate) fn warp_adapter() -> windows::core::Result<IDXGIAdapter> {
    // SAFETY: plain DXGI adapter queries.
    unsafe {
        let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
        let adapter: IDXGIAdapter = factory.EnumWarpAdapter()?;
        let desc = adapter.cast::<IDXGIAdapter1>()?.GetDesc1()?;
        if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 == 0 {
            tracing::warn!(
                vendor = format_args!("{:#x}", desc.VendorId),
                flags = format_args!("{:#x}", desc.Flags),
                "DXGI did not identify the WARP adapter as software; refusing device"
            );
            return Err(windows::core::Error::from_hresult(
                windows::Win32::Foundation::E_FAIL,
            ));
        }
        Ok(adapter)
    }
}

#[cfg(test)]
mod tests {
    /// A list of ours is found by its name, with the debug layer's note or not.
    #[cfg(feature = "diagnostics")]
    #[test]
    fn a_list_is_found_by_the_number_in_its_name() {
        assert_eq!(super::list_number("victory host list 7"), Some(7));
        assert_eq!(super::list_number("victory host list 158 (debug layer indirect)"), Some(158));
        assert_eq!(super::list_number("victory host list 7x"), None);
        assert_eq!(super::list_number("victory host list 7 x"), None);
        assert_eq!(super::list_number("another list 7"), None);
        assert_eq!(super::list_number(""), None);
    }

    /// B12: Blackwell is named by the adapter's description; the RTX 5000
    /// Quadro/Ada cards are not Blackwell despite the number.
    #[test]
    fn blackwell_is_named_by_the_description() {
        use super::is_nvidia_blackwell_description as blackwell;
        assert!(blackwell("NVIDIA GeForce RTX 5090"));
        assert!(blackwell("NVIDIA GeForce RTX 5080"));
        assert!(blackwell("NVIDIA GeForce RTX 5060 Ti"));
        assert!(blackwell("NVIDIA Blackwell RTX PRO 6000"));
        assert!(blackwell("nvidia geforce rtx 5070"));
        assert!(!blackwell("NVIDIA GeForce RTX 4090"));
        assert!(!blackwell("NVIDIA GeForce RTX 3080"));
        assert!(!blackwell("NVIDIA GeForce GTX 1080 Ti"));
        assert!(!blackwell("NVIDIA RTX 5000 Ada Generation"));
        assert!(!blackwell("NVIDIA Quadro RTX 5000"));
        assert!(!blackwell("AMD Radeon RX 7900 XTX"));
        assert!(!blackwell(""));
    }

    /// B12: the UMD version DXGI reports becomes NVIDIA's public driver
    /// version by `(build % 10) * 10000 + revision` (617.42 → 61742, in the
    /// policy's 61600..62100 range).
    #[test]
    fn nvidia_driver_version_from_umd_formula() {
        use super::Host;
        let umd = |build: u64, revision: u64| (build << 16) | revision;
        assert_eq!(Host::nvidia_driver_version_from_umd(umd(26, 1664)), 61664);
        assert_eq!(Host::nvidia_driver_version_from_umd(umd(26, 1742)), 61742);
        assert_eq!(Host::nvidia_driver_version_from_umd(umd(26, 1600)), 61600);
        assert_eq!(Host::nvidia_driver_version_from_umd(umd(26, 2100)), 62100);
        assert_eq!(Host::nvidia_driver_version_from_umd(umd(25, 1742)), 51742);
        assert_eq!(Host::nvidia_driver_version_from_umd(0), 0);
    }

    /// What is there of a range some of whose pages are not: those bytes,
    /// counted, and zeros for the rest, whatever the buffer held.
    #[test]
    fn what_is_there_is_read_and_the_rest_is_zeros() {
        use windows_sys::Win32::System::Memory::*;
        const SIZE: usize = 0x8_0000;
        // SAFETY: a reservation of ours; only committed pages are written.
        unsafe {
            let at = VirtualAlloc(std::ptr::null(), SIZE, MEM_RESERVE, PAGE_NOACCESS).cast::<u8>();
            assert!(!at.is_null());
            // 0-0x1_1000 and 0x3_0000-0x4_0000 are there.
            for (from, len) in [(0, 0x1_1000), (0x3_0000, 0x1_0000)] {
                assert!(!VirtualAlloc(at.add(from).cast(), len, MEM_COMMIT, PAGE_READWRITE).is_null());
                at.add(from).write_bytes(0x5a, len);
            }
            // From an address inside a page, as textures are packed.
            let mut out = vec![0x77u8; SIZE - 0x300];
            assert_eq!(super::read_there(at.add(0x300), &mut out), 0x1_1000 - 0x300 + 0x1_0000);
            for (i, &b) in out.iter().enumerate() {
                let from = i + 0x300;
                let there = from < 0x1_1000 || (0x3_0000..0x4_0000).contains(&from);
                assert_eq!(b, if there { 0x5a } else { 0 }, "byte {from:#x}");
            }
            // All there: one read.
            let mut out = vec![0x77u8; 0x1_0000];
            assert_eq!(super::read_there(at.add(0x1000), &mut out), 0x1_0000);
            assert!(out.iter().all(|&b| b == 0x5a));
            // Nothing there.
            let mut out = vec![0x77u8; 0x1_0000];
            assert_eq!(super::read_there(at.add(0x5_0000), &mut out), 0);
            assert!(out.iter().all(|&b| b == 0));
            assert_ne!(VirtualFree(at.cast(), 0, MEM_RELEASE), 0);
        }
    }

    /// Zeros for a title destination that went meanwhile are no fault.
    #[test]
    fn zeros_where_nothing_is_are_lost() {
        use windows_sys::Win32::System::Memory::*;
        // SAFETY: a reservation of ours, its first page committed.
        unsafe {
            let at = VirtualAlloc(std::ptr::null(), 1 << 16, MEM_RESERVE, PAGE_NOACCESS).cast::<u8>();
            assert!(!VirtualAlloc(at.cast(), 4096, MEM_COMMIT, PAGE_READWRITE).is_null());
            at.write_bytes(7, 4096);
            super::zero(at, 4096);
            assert!(std::slice::from_raw_parts(at, 4096).iter().all(|&b| b == 0));
            super::zero(at.add(4096), 4096);
            VirtualFree(at.cast(), 0, MEM_RELEASE);
        }
    }

    #[test]
    fn sparse_copies_preserve_islands_and_observe_remaps() {
        use windows_sys::Win32::System::Memory::*;
        const N: usize = 5 << 16;
        // SAFETY: we reserve a private region, commit selected pages inside it,
        // and only directly access the pages while they are writable.
        unsafe {
            let base = VirtualAlloc(std::ptr::null(), N, MEM_RESERVE, PAGE_NOACCESS).cast::<u8>();
            assert!(!base.is_null());
            let mut expected = vec![0; N];
            for (offset, value) in [(0, 9), (2 << 16, 37), (N - 4096, 85)] {
                let at = base.add(offset);
                assert_eq!(VirtualAlloc(at.cast(), 4096, MEM_COMMIT, PAGE_READWRITE), at.cast());
                at.write_bytes(value, 4096);
                expected[offset..offset + 4096].fill(value);
            }
            for remap in [false, true] {
                if remap {
                    let mut old = 0;
                    assert_ne!(VirtualProtect(base.cast(), 4096, PAGE_NOACCESS, &mut old), 0);
                    expected[..4096].fill(0);
                    let at = base.add(1 << 16);
                    assert_eq!(VirtualAlloc(at.cast(), 4096, MEM_COMMIT, PAGE_READWRITE), at.cast());
                    at.write_bytes(0xc7, 4096);
                    expected[1 << 16..(1 << 16) + 4096].fill(0xc7);
                }
                let mut out = vec![0xee; N];
                super::copy_mapped(out.as_mut_ptr().add(27), base.add(27), N - 54, false);
                assert_eq!(out[27..N - 27], expected[27..N - 27]);
                assert!(out[..27].iter().chain(&out[N - 27..]).all(|&v| v == 0xee));
            }
            assert_ne!(VirtualFree(base.cast(), 0, MEM_RELEASE), 0);
        }
    }

    use super::*;

    #[test]
    fn warp_adapter_accepts_only_software() {
        // This probes DXGI without creating a D3D12 device or running a title.
        // SAFETY: plain DXGI adapter queries.
        let raw = unsafe {
            let Ok(factory) = CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))
            else {
                return;
            };
            factory.EnumWarpAdapter::<IDXGIAdapter>()
        };
        let Ok(raw) = raw else { return };
        // SAFETY: EnumWarpAdapter returns a DXGI adapter, which implements
        // IDXGIAdapter1; `raw` owns that interface.
        let desc = unsafe { raw.cast::<IDXGIAdapter1>().unwrap().GetDesc1().unwrap() };
        eprintln!(
            "EnumWarpAdapter: vendor={:#x}, flags={:#x}",
            desc.VendorId, desc.Flags
        );
        assert_eq!(
            warp_adapter().is_ok(),
            desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0,
        );
    }
}

/// The batches of clamped records in one scratch buffer
/// ([`HostList::batch_place`]).
/// Batched indirect clamp slots per 64 KiB scratch buffer (`4 * 512 * 32 == 64 KiB`).
const BATCHES: u32 = 4;

/// Maps the `idx`-th batched indirect clamp in a list onto `(buffer_index, slot_in_buffer)`,
/// ping-ponging across pairs of 64 KiB scratch buffers (`0, 1, 0, 1, ...`) so consecutive
/// clamp passes avoid back-to-back `INDIRECT_ARGUMENT -> UNORDERED_ACCESS` drains.
fn batch_ping_pong_slot(idx: u32) -> (usize, u32) {
    let pair_cap = 2 * BATCHES;
    let pair = (idx / pair_cap) as usize;
    let in_pair = idx % pair_cap;
    (pair * 2 + (in_pair & 1) as usize, in_pair / 2)
}

/// Number of `batch_args` buffers touched after `count` batches were opened via
/// [`batch_ping_pong_slot`], for transitioning them back to `COMMON` at list close.
fn batch_buffers_used(count: u32) -> usize {
    let pair_cap = (2 * BATCHES) as usize;
    let n = count as usize;
    (n / pair_cap) * 2 + (n % pair_cap).min(2)
}

#[cfg(test)]
mod batch_ping_pong_tests {
    use super::{BATCHES, batch_buffers_used, batch_ping_pong_slot};
    use std::collections::BTreeSet;

    #[test]
    fn ping_pong_alternates_buffers_and_counts_used_exactly() {
        let mut seen = BTreeSet::new();
        assert_eq!(batch_buffers_used(0), 0);
        for count in 1..=(4 * BATCHES + 3) {
            let idx = count - 1;
            let (buf, slot) = batch_ping_pong_slot(idx);
            assert!(slot < BATCHES);
            if idx > 0 {
                let (prev_buf, _) = batch_ping_pong_slot(idx - 1);
                assert_ne!(buf, prev_buf, "consecutive batches {idx} and {} must use distinct buffers", idx - 1);
            }
            seen.insert(buf);
            assert_eq!(batch_buffers_used(count), seen.len(), "count={count}");
            assert_eq!(*seen.last().unwrap() + 1, seen.len(), "buffers allocated contiguously");
        }
    }
}

/// A host command list and its allocator, always used together.
/// Result of attempting to narrow an Enhanced `D3D12_TEXTURE_BARRIER` onto
/// `HostList`'s legacy per-texture state tracker.
pub(crate) enum BarrierTexTransition {
    /// Texture was tracked in a state matching `AccessBefore` (`before != after`)
    /// and updated to `after`.
    Transition(&'static ID3D12Resource, u32, u32),
    /// Texture was already tracked in `state == after`.
    Same(&'static ID3D12Resource, u32),
    /// Cannot safely narrow (untracked, mismatched state, aliased, depth twin, or partial mip).
    Fallback,
}

/// Per-subsystem dirty flags on [`HostList`] so [`HostList::reset`] skips
/// locking mutexes that were never touched during the recording.
const DIRTY_INDIRECT_RUN: u16 = 1 << 0;
const DIRTY_COMING: u16 = 1 << 1;
const DIRTY_STATES: u16 = 1 << 2;
const DIRTY_TWINS: u16 = 1 << 3;
const DIRTY_PIPELINES: u16 = 1 << 4;
const DIRTY_INDIRECTS: u16 = 1 << 5;
const DIRTY_NOTES: u16 = 1 << 6;
const DIRTY_SCRATCH: u16 = 1 << 7;
const DIRTY_CARD_SCRATCH: u16 = 1 << 8;
const DIRTY_DEFERRED: u16 = 1 << 9;

pub(crate) struct HostList {
    /// Bitmask of `DIRTY_*` flags tracking which mutex-guarded containers were
    /// touched since creation or last [`HostList::reset`].
    dirty: std::sync::atomic::AtomicU16,
    /// Its command allocator and when it was made ([`now_ms`]): with
    /// [`allocator_trim`] a reset now and then takes a new one, and the old
    /// one, which keeps the most memory its list ever recorded into it, goes.
    allocator: Mutex<(ID3D12CommandAllocator, u64)>,
    pub(crate) list: ID3D12GraphicsCommandList,
    /// Cached newer list interfaces (avoids per-call `QueryInterface` on
    /// `OMSetDepthBounds`, `WriteBufferImmediate`, `DispatchMesh`, `Barrier`).
    pub(crate) list1: Option<ID3D12GraphicsCommandList1>,
    list2: Option<ID3D12GraphicsCommandList2>,
    pub(crate) list6: Option<ID3D12GraphicsCommandList6>,
    pub(crate) list7: Option<ID3D12GraphicsCommandList7>,
    /// Its occlusion queries while it is recorded (`VICTORY_QUERIES=1`, `crate::query::occlusion`).
    pub(crate) queries: Mutex<crate::query::occlusion::Recording>,
    /// Work for submission time, in recorded order.
    deferred: Mutex<Deferred>,
    /// Upload memory for data the list's draws make (expanded vertices),
    /// reused after a reset.
    scratch: Mutex<Scratch>,
    /// Device-local CBV scratch chunks for snapshotting constant buffers behind
    /// in-list placed copies (`HostList::placed_card_cbv`), reused after reset.
    card_scratch: Mutex<CardScratch>,
    /// Host texture states the list assumes, by host copy: at its start and
    /// at its end. Lists are recorded on many threads and run in submission
    /// order, so the transitions from a texture's real state are made at
    /// submission, in `prelude`. Holding the copies keeps every texture the
    /// list names alive until it is reset, even if the title releases the
    /// resource first.
    states: Mutex<States>,
    /// What the list does with depth textures that have a colour twin, by
    /// twin ([`TwinUse`]).
    twins: Mutex<std::collections::HashMap<usize, TwinUse>>,
    /// Fast-path flag: true only when at least one `TwinUse` has `writing == true`,
    /// avoiding a `twins` mutex lock on every draw/dispatch.
    twins_writing: AtomicBool,
    /// Set once `self.twins` becomes non-empty so `prelude` skips locking `twins`
    /// and avoids allocating twin-copy scratch containers on lists without twins.
    has_twins: AtomicBool,
    /// Set once `deferred.prelude_uploads` is non-empty so `prelude_uploads`
    /// skips locking `deferred` on lists with none.
    has_prelude_uploads: AtomicBool,
    /// Set once a `Step::Placed` is recorded in `deferred.copies`, allowing
    /// `placed_card_cbv` and `forward_fill` to return lock-free in O(1) on
    /// lists with no placed copies.
    has_placed: AtomicBool,
    /// Set once a barrier (legacy `ResourceBarrier` or Enhanced `Barrier`) is
    /// recorded straight into the native list, outside the deferred steps
    /// (`settle`, `placed_card_cbv`, the indirect/budget scratch moves). Such
    /// a list does real GPU work even when `untouched()` holds, so it must
    /// never be left out of its submission (`skippable_for_submit`, A8).
    has_direct_barrier: AtomicBool,
    /// The list that runs those transitions just before this one, taken from
    /// [`PRELUDES`] when needed and returned at reset (`VICTORY_PRELUDE_POOL`).
    prelude: Mutex<Option<Prelude>>,
    /// The pipelines the list binds, for reports of slow submissions.
    pipelines: std::sync::Arc<Mutex<std::collections::BTreeSet<String>>>,
    /// What its indirect executions ran, for the report of a removed device.
    #[cfg(feature = "diagnostics")]
    indirects: indirects::Shared,
    /// The work its indirect executions may still do (`indirect`): a
    /// shader-writable word, zeroed when the list is submitted, and after
    /// it what the clamp notes about mesh records. In memory the CPU maps.
    budget: OnceLock<Option<(ID3D12Resource, usize)>>,
    /// The same words in the card's own memory ([`card_budget`]), which the
    /// clamp uses instead when there is one: zeroed in the list before its
    /// first clamp, its notes copied to `budget` when the list closes.
    card_budget: OnceLock<Option<ID3D12Resource>>,
    /// Device-local scratch buffer for clamped indirect arguments (`indirect`),
    /// grown to the largest indirect execution recorded on the list.
    indirect_args: Mutex<Option<(ID3D12Resource, u64)>>,
    /// Scratch buffers of the batched clamps (`crate::indirect::batch`), and
    /// how many batches of this recording have a place in them.
    batch_args: Mutex<(Vec<ID3D12Resource>, u32)>,
    /// Refreshes of host copies that a thread of ours is still finding, and
    /// where among the list's steps they belong ([`aside`]).
    coming: Mutex<Option<(usize, std::sync::Arc<aside::Coming>)>>,
    /// Another number each time something changes that what a draw reads
    /// depends on ([`HostList::changed_something`]); no two lists have the
    /// same.
    epoch: std::sync::atomic::AtomicU64,
    /// Another number each time buffer contents or deferred GPU buffer writes
    /// change in this list ([`HostList::changed_buffers`]); read-only texture
    /// transitions do not advance this, letting buffer caches stay warm.
    buf_epoch: std::sync::atomic::AtomicU64,
    /// Monotonic reset counter bumped only by [`HostList::reset`], letting
    /// `draw::State` cache list-lifetime metadata bindings across `epoch` bumps.
    reset_gen: std::sync::atomic::AtomicU64,
    /// The upscaling (`crate::streamline`) recorded in the list, noted for
    /// the present after its submission; 0 for none.
    upscale: std::sync::atomic::AtomicU64,
    /// The copy of the colour without the interface (`crate::streamline`)
    /// recorded in the list, noted likewise; 0 for none.
    hudless: std::sync::atomic::AtomicU64,
    /// The title calls that may record into the list ([`HostList::title_call`]).
    title_calls: std::sync::atomic::AtomicU64,
    /// The list's last indirect executions, and one held back for the next
    /// to join ([`crate::indirect::merge`]).
    indirect_run: Mutex<Option<(crate::indirect::merge::Run, Option<crate::indirect::merge::Held>)>>,
    /// Timestamp pair for the card meter (`crate::cardmeter`), or `u32::MAX` for none.
    meter: AtomicU32,
    /// Active per-pipeline timestamp pair when `VICTORY_CARD_METER_PIPELINES=1`.
    pipeline_meter: AtomicU32,
    /// Fast check for whether [`HostList::indirect_run`] holds an execution back.
    holding: AtomicBool,
    /// Left open and empty by [`HostList::leave_open`]: stores
    /// `[title_calls + 1, epoch + 1]` (zeros when not left open) so the title's
    /// next reset skips redundant `allocator.Reset` + `list.Reset` calls
    /// (`VICTORY_FRESH_OPEN`).
    left_open: [std::sync::atomic::AtomicU64; 2],
    /// Counts the list in [`ALIVE`] while it lives.
    _alive: Counted,
    /// The texts of the markers `note_op` set, in order (for device-removed
    /// data without marker texts), with the host GPU range a copy reads.
    #[cfg(feature = "diagnostics")]
    notes: std::sync::Arc<Mutex<Vec<Note>>>,
    /// With `VICTORY_GPU_TIMING`: a GPU timestamp before each noted command
    /// and at the end, and where they are read back.
    #[cfg(feature = "diagnostics")]
    stamps: OnceLock<Option<(ID3D12QueryHeap, ID3D12Resource)>>,
}

impl Drop for HostList {
    fn drop(&mut self) {
        self.give_prelude();
        let mut uavs = Vec::new();
        if let Some(card) = self.card_budget.take().flatten() {
            uavs.push((card, uav_pool::CARD_BUDGET_BYTES));
        }
        if let Some((buf, cap)) = self.indirect_args.get_mut().unwrap_or_else(|e| e.into_inner()).take() {
            uavs.push((buf, cap));
        }
        let batches = std::mem::take(&mut self.batch_args.get_mut().unwrap_or_else(|e| e.into_inner()).0);
        uavs.extend(batches.into_iter().map(|b| (b, uav_pool::BATCH_ARGS_BYTES)));
        let card_chunks = std::mem::take(&mut self.card_scratch.get_mut().unwrap_or_else(|e| e.into_inner()).chunks);
        uavs.extend(card_chunks.into_iter().map(|(b, sz, _)| (b, sz)));
        uav_pool::retire_uavs(uavs);
    }
}

/// A list's prelude: an allocator and a closed list.
type Prelude = (ID3D12CommandAllocator, ID3D12GraphicsCommandList);

/// Shared pool of idle prelude command list/allocator pairs
/// (`VICTORY_PRELUDE_POOL=0`: each list keeps its own, as before).
static PRELUDES: Mutex<Vec<Prelude>> = Mutex::new(Vec::new());
const PRELUDES_KEPT: usize = 256;

fn prelude_pool() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PRELUDE_POOL").is_none_or(|v| v != "0"))
}

/// Whether newly attached host lists after a submission stay open and empty
/// for the title's next reset (`VICTORY_FRESH_OPEN=0`: close & reset every time).
fn fresh_open() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_FRESH_OPEN").is_none_or(|v| v != "0"))
}

/// Whether a host list's prelude is made when the list first needs one. A
/// prelude runs the texture transitions and twin copies a list needs before
/// it; lists that name no texture never have one, and every host list was
/// made with one all the same: twice the host objects per list, for the
/// title's 630 lists and for every list made anew.
/// `VICTORY_LAZY_PRELUDE=0`: made with the list, as before.
fn lazy_prelude() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LAZY_PRELUDE").is_none_or(|v| v != "0"))
}

/// Timestamps per list (diagnostics); commands past them are not timed.
#[cfg(feature = "diagnostics")]
const STAMPS: u32 = 4096;

/// A marker's text and the host range its command reads (diagnostics).
#[cfg(feature = "diagnostics")]
type Note = (String, Option<(u64, u64)>);

type States = std::collections::HashMap<
    usize,
    (u32, u32, std::sync::Arc<crate::resource::HostTexture>),
>;

/// What a list does with a depth texture that has a colour twin
/// ([`crate::resource::Twin`]). Lists are recorded on many threads and run
/// in submission order, so a list cannot know which side an earlier list
/// leaves behind: it notes which sides it uses as it finds them, and its
/// prelude copies one side into the other at submission if that side is
/// behind then. From its first use of a side on, the list knows.
struct TwinUse {
    /// The depth texture (the title resource's host copy) and its twin.
    depth: std::sync::Arc<crate::resource::HostTexture>,
    twin: std::sync::Arc<crate::resource::Twin>,
    /// The sides (depth texture, twin) the list uses as it finds them.
    needs: [bool; 2],
    /// Whether each side lacks what the other was written last, where the
    /// list is now; `None`: as the list found it.
    behind: [Option<bool>; 2],
    /// The draw or dispatch being prepared writes the twin.
    writing: bool,
    /// The depth plane's twin holds what the plane lacks although the list
    /// copied the twins since: the plane's pass waits for the list's close.
    late: bool,
}

/// The pass that draws the twin of a depth plane into the plane: one
/// triangle over each mip of each slice, its pixel shader writing the
/// twin's texel as the depth, with the depth test "always" and no stencil
/// (the stencil plane is copied through a buffer and not touched here).
///
/// A 16-bit twin holds whole steps of 1/65535, and the depth written is
/// the step times the float nearest 1/65535 (0x37800080). That is how
/// The title's tiled lighting computes the depth of the
/// rectangles it then draws with the test "equal", one class of materials
/// a draw (all six of its vertex shaders multiply the class number by that
/// constant), so the pass and the draw give the host the same float, and
/// the host turns the same float into the same 24 bits. The step divided
/// by 65535 is another float for 512 of the 65,536 steps (none under 257),
/// and lands in another 24-bit step for 127 of them (none under 385).
const PLANE_CORNERS: &str = r#"
float4 corner(uint i : SV_VertexID) : SV_Position {
    return float4(float(i & 1) * 4.0 - 1.0, float(i >> 1) * 4.0 - 1.0, 0.0, 1.0);
}
"#;
const PLANE_STEPS: &str = r#"
#define RS "DescriptorTable(SRV(t0), visibility = SHADER_VISIBILITY_PIXEL)"
Texture2DArray<uint> twin : register(t0);
[RootSignature(RS)]
float plane(float4 p : SV_Position) : SV_Depth {
    return float(twin.Load(int4(int2(p.xy), 0, 0))) * asfloat(0x37800080);
}
"#;
const PLANE_FLOATS: &str = r#"
#define RS "DescriptorTable(SRV(t0), visibility = SHADER_VISIBILITY_PIXEL)"
Texture2DArray<float> twin : register(t0);
[RootSignature(RS)]
float plane(float4 p : SV_Position) : SV_Depth {
    return twin.Load(int4(int2(p.xy), 0, 0));
}
"#;

/// Views of twins the pass reads, in a heap of ours used as a ring.
/// shortcut: a view must last until its list has run; with one or two
/// passes a frame the ring is far from coming round.
const PLANE_VIEWS: u32 = 256;

/// What the pass draws with: the heap of its views of twins, and per kind
/// of twin (16-bit steps or floats) and depth format the root signature
/// and pipeline, made when first needed (`None`: the host refused).
struct PlanePass {
    views: ID3D12DescriptorHeap,
    cpu: usize,
    gpu: u64,
    step: u32,
    next: AtomicU32,
    made: Mutex<Vec<(bool, i32, Option<PlanePipeline>)>>,
}

/// The pass's root signature and pipeline for one kind of twin and one
/// depth format.
type PlanePipeline = (ID3D12RootSignature, ID3D12PipelineState);

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for PlanePass {}
// SAFETY: as above.
unsafe impl Sync for PlanePass {}

fn plane_pass() -> Option<&'static PlanePass> {
    static PASS: OnceLock<Option<PlanePass>> = OnceLock::new();
    PASS.get_or_init(|| {
        let host = host()?;
        let kind = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV;
        // SAFETY: plain heap creation and queries.
        unsafe {
            let views: ID3D12DescriptorHeap = host
                .device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: kind,
                    NumDescriptors: PLANE_VIEWS,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
                .ok()?;
            Some(PlanePass {
                cpu: views.GetCPUDescriptorHandleForHeapStart().ptr,
                gpu: views.GetGPUDescriptorHandleForHeapStart().ptr,
                step: host.device.GetDescriptorHandleIncrementSize(kind),
                views,
                next: AtomicU32::new(0),
                made: Mutex::default(),
            })
        }
    })
    .as_ref()
}

/// Whether host lists' command allocators are taken anew now and then
/// (`VICTORY_ALLOCATOR_TRIM=1`; off by default), and after how many
/// seconds (`VICTORY_ALLOCATOR_TRIM_S`, default 30, clamped 5..=3600).
pub(crate) fn allocator_trim() -> Option<u64> {
    static S: OnceLock<Option<u64>> = OnceLock::new();
    *S.get_or_init(|| {
        std::env::var_os("VICTORY_ALLOCATOR_TRIM")
            .is_some_and(|v| v == "1")
            .then(|| {
                std::env::var("VICTORY_ALLOCATOR_TRIM_S")
                    .ok()
                    .and_then(|v| v.trim().parse().ok())
                    .unwrap_or(30u64)
                    .clamp(5, 3600)
            })
    })
}

/// Since the start: host list allocators taken anew ([`allocator_trim`]);
/// the second for preludes, not trimmed yet.
pub(crate) static ALLOCATOR_TRIMS: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// With [`allocator_trim`]: `allocator`, made at `made`, is replaced by a
/// new one if it is old enough, and the old one is retired. Returns whether
/// it was replaced (the new one needs no reset). Caller guarantees the
/// allocator's last commands have finished on the GPU.
fn allocator_refresh(
    allocator: &mut ID3D12CommandAllocator,
    made: &mut u64,
    count: &std::sync::atomic::AtomicU64,
) -> bool {
    let Some(secs) = allocator_trim() else {
        return false;
    };
    let now = now_ms();
    if now.saturating_sub(*made) < secs * 1000 {
        return false;
    }
    let Some(host) = host() else {
        return false;
    };
    // SAFETY: plain object creation.
    let fresh: windows::core::Result<ID3D12CommandAllocator> =
        unsafe { host.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) };
    match fresh {
        Ok(fresh) => {
            retire(std::mem::replace(allocator, fresh));
            *made = now;
            count.fetch_add(1, Ordering::Relaxed);
            true
        }
        Err(_) => {
            *made = now;
            false
        }
    }
}

/// The composer for two planes in `format`, made on a thread of ours so that
/// the present thread never waits in the driver for it ([`composer_aside_on`]):
/// `None` while it is being made (the first plane is shown alone meanwhile),
/// then what was made, once.
fn composer_aside(format: DXGI_FORMAT) -> Option<Result<crate::compose::Composer, String>> {
    type Slot = Option<(i32, Option<Result<crate::compose::Composer, String>>)>;
    static SLOT: Mutex<Slot> = Mutex::new(None);
    let make = move || {
        let made = host()
            .ok_or_else(|| "no host".to_string())
            .and_then(|host| crate::compose::Composer::new(host, format).map_err(|e| e.to_string()));
        let mut slot = SLOT.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((f, kept)) = slot.as_mut()
            && *f == format.0
            && kept.is_none()
        {
            *kept = Some(made);
        }
    };
    let mut slot = SLOT.lock().unwrap_or_else(|e| e.into_inner());
    match slot.as_mut() {
        Some((f, kept)) if *f == format.0 => {
            let made = kept.take();
            if made.is_some() {
                *slot = None;
            }
            made
        }
        _ => {
            *slot = Some((format.0, None));
            drop(slot);
            let _ = std::thread::Builder::new()
                .name("victory-composer".into())
                .spawn(make);
            None
        }
    }
}

/// Whether the two-plane composer is made aside ([`composer_aside`]):
/// `VICTORY_COMPOSER_ASIDE=1` yes, `=0` no; unset: ON with frame generation
/// (`VICTORY_FRAMEGEN=1`), fixing the ~67 ms / 14 fps DLSS-G present stall
/// caused by building the composer PSO on the present thread.
fn composer_aside_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| match std::env::var("VICTORY_COMPOSER_ASIDE").ok().as_deref().map(str::trim) {
        Some("1") => true,
        Some("0") => false,
        _ => std::env::var("VICTORY_FRAMEGEN").is_ok_and(|v| v.trim() == "1"),
    })
}

/// The two-plane composer for `format`: made aside ([`composer_aside_on`],
/// `None` while it is being made) or here.
fn composer_for(host: &Host, format: DXGI_FORMAT) -> Option<Result<crate::compose::Composer, String>> {
    if composer_aside_on() {
        composer_aside(format)
    } else {
        Some(crate::compose::Composer::new(host, format).map_err(|e| e.to_string()))
    }
}

/// One of our HLSL programs: the bytes compiled when the crate was built
/// ([`crate::shaders`]), or compiled at run time with `D3DCompile` if not
/// present among the precompiled forms.
pub(crate) fn compile(
    source: &str,
    entry: windows::core::PCSTR,
    target: windows::core::PCSTR,
) -> windows::core::Result<Vec<u8>> {
    // SAFETY: both are NUL-terminated ASCII strings of ours.
    let (entry_s, target_s) = unsafe {
        (
            entry.to_string().unwrap_or_default(),
            target.to_string().unwrap_or_default(),
        )
    };
    if let Some(bytes) = crate::shaders::find(source, &entry_s, &target_s) {
        return Ok(bytes.to_vec());
    }
    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    use windows::Win32::Graphics::Direct3D::ID3DBlob;
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    // SAFETY: the source and names live through the call; out pointers ours.
    let compiled = unsafe {
        D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            windows::core::s!("victory"),
            None,
            None,
            entry,
            target,
            0,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    if let Err(e) = compiled {
        if let Some(errors) = errors {
            // SAFETY: the blob's own bytes.
            let text = unsafe {
                std::slice::from_raw_parts(
                    errors.GetBufferPointer().cast::<u8>(),
                    errors.GetBufferSize(),
                )
            };
            tracing::warn!("a shader of ours: {}", String::from_utf8_lossy(text));
        }
        return Err(e);
    }
    let code = code.ok_or_else(windows::core::Error::empty)?;
    // SAFETY: the blob's own bytes.
    let bytes = unsafe {
        std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize())
    };
    Ok(bytes.to_vec())
}

impl PlanePass {
    /// The root signature and pipeline for a twin of 16-bit steps (`steps`)
    /// or of floats and the depth format `format`.
    fn pipeline(&self, steps: bool, format: DXGI_FORMAT) -> Option<PlanePipeline> {
        let mut made = self.made.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, _, pipeline)) = made.iter().find(|m| (m.0, m.1) == (steps, format.0)) {
            return pipeline.clone();
        }
        let pipeline = match Self::make(steps, format) {
            Ok(pipeline) => Some(pipeline),
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    steps,
                    format = format.0,
                    "no pipeline to draw a depth plane from its twin: such planes stay as they are"
                );
                None
            }
        };
        made.push((steps, format.0, pipeline.clone()));
        pipeline
    }

    fn make(steps: bool, format: DXGI_FORMAT) -> windows::core::Result<PlanePipeline> {
        use windows::core::s;
        let device = &host().ok_or_else(windows::core::Error::empty)?.device;
        let vs = compile(PLANE_CORNERS, s!("corner"), s!("vs_5_1"))?;
        let source = if steps { PLANE_STEPS } else { PLANE_FLOATS };
        let ps = compile(source, s!("plane"), s!("ps_5_1"))?;
        let code = |bytes: &[u8]| D3D12_SHADER_BYTECODE {
            pShaderBytecode: bytes.as_ptr().cast(),
            BytecodeLength: bytes.len(),
        };
        // SAFETY: the root signature is inside the pixel shader; the
        // description points at live data and never releases its pointer.
        unsafe {
            // As the shader's `RS`, made here: Wine's compiler embeds none.
            let root = crate::rootsig::make(
                device,
                &[crate::rootsig::Param::SrvTable { register: 0, count: 1, visibility: D3D12_SHADER_VISIBILITY_PIXEL }],
                "depth plane",
            )?;
            let desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                VS: code(&vs[..]),
                PS: code(&ps[..]),
                SampleMask: u32::MAX,
                RasterizerState: D3D12_RASTERIZER_DESC {
                    FillMode: D3D12_FILL_MODE_SOLID,
                    CullMode: D3D12_CULL_MODE_NONE,
                    DepthClipEnable: true.into(),
                    ..Default::default()
                },
                // Every texel is written; stencil stays off.
                DepthStencilState: D3D12_DEPTH_STENCIL_DESC {
                    DepthEnable: true.into(),
                    DepthWriteMask: D3D12_DEPTH_WRITE_MASK_ALL,
                    DepthFunc: D3D12_COMPARISON_FUNC_ALWAYS,
                    ..Default::default()
                },
                PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                DSVFormat: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                ..Default::default()
            };
            let pipeline: ID3D12PipelineState = device.CreateGraphicsPipelineState(&desc)?;
            Ok((root, pipeline))
        }
    }
}

/// Records into `list` the pass that draws `plane`, the twin of the depth
/// plane of `depth`, into that plane: `depth` in the depth-write state,
/// `plane` readable by pixel shaders. The pass sets the list's descriptor
/// heap, graphics root signature, pipeline, depth target, viewport,
/// scissor and topology and puts none of them back: it is for a list that
/// records nothing of the title's after it.
fn record_plane_pass(
    list: &ID3D12GraphicsCommandList,
    depth: &ID3D12Resource,
    plane: &ID3D12Resource,
) {
    let (Some(host), Some(pass)) = (host(), plane_pass()) else {
        return;
    };
    // SAFETY: live resources.
    let (of, twin) = unsafe { (depth.GetDesc(), plane.GetDesc()) };
    // An R16 typeless twin (53) holds steps, read as R16_UINT (57); an R32
    // typeless one floats, read as R32_FLOAT (41). The depth view names
    // the depth-stencil format of the texture's family (44: 45, 19: 20).
    let steps = twin.Format.0 == 53;
    let format = DXGI_FORMAT(match of.Format.0 {
        44 => 45,
        19 => 20,
        typed => typed,
    });
    let Some((root, pipeline)) = pass.pipeline(steps, format) else {
        return;
    };
    for slice in 0..u32::from(of.DepthOrArraySize) {
        for mip in 0..u32::from(of.MipLevels) {
            let slot = pass.next.fetch_add(1, Ordering::Relaxed) % PLANE_VIEWS;
            let view = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT(if steps { 57 } else { 41 }),
                ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2DARRAY,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2DArray: D3D12_TEX2D_ARRAY_SRV {
                        MostDetailedMip: mip,
                        MipLevels: 1,
                        FirstArraySlice: slice,
                        ArraySize: 1,
                        ..Default::default()
                    },
                },
            };
            let target = D3D12_DEPTH_STENCIL_VIEW_DESC {
                Format: format,
                ViewDimension: D3D12_DSV_DIMENSION_TEXTURE2DARRAY,
                Anonymous: D3D12_DEPTH_STENCIL_VIEW_DESC_0 {
                    Texture2DArray: D3D12_TEX2D_ARRAY_DSV {
                        MipSlice: mip,
                        FirstArraySlice: slice,
                        ArraySize: 1,
                    },
                },
                ..Default::default()
            };
            let target = host.dsv(depth, Some(&target));
            let (width, height) = ((of.Width >> mip).max(1) as u32, (of.Height >> mip).max(1));
            let cpu = D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: pass.cpu + (slot * pass.step) as usize,
            };
            let gpu = D3D12_GPU_DESCRIPTOR_HANDLE {
                ptr: pass.gpu + u64::from(slot * pass.step),
            };
            // SAFETY: an open list; a slot of our heap; live resources and
            // objects (the pass's own live as long as the process).
            unsafe {
                host.device
                    .CreateShaderResourceView(plane, Some(&view), cpu);
                list.SetDescriptorHeaps(&[Some(pass.views.clone())]);
                list.SetGraphicsRootSignature(&root);
                list.SetPipelineState(&pipeline);
                list.SetGraphicsRootDescriptorTable(0, gpu);
                list.OMSetRenderTargets(0, None, false, Some(&target));
                list.RSSetViewports(&[D3D12_VIEWPORT {
                    TopLeftX: 0.0,
                    TopLeftY: 0.0,
                    Width: width as f32,
                    Height: height as f32,
                    MinDepth: 0.0,
                    MaxDepth: 1.0,
                }]);
                list.RSSetScissorRects(&[RECT {
                    left: 0,
                    top: 0,
                    right: width as i32,
                    bottom: height as i32,
                }]);
                list.IASetPrimitiveTopology(
                    windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY(4),
                );
                list.DrawInstanced(3, 1, 0, 0);
            }
            crate::resource::PLANES[0].fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Records into `list` the copy of a depth texture into its colour twin
/// (`colour`) or of the twin into the depth texture, both already in their
/// copy states: whole textures of one size in one format family, which the
/// host copies as they are; or, for the twin of a stencil plane, that plane
/// alone, through the twin's buffer.
fn record_twin_copy(
    list: &ID3D12GraphicsCommandList,
    depth: &ID3D12Resource,
    twin: &crate::resource::Twin,
    colour: bool,
) {
    let (from, to) = if colour {
        (depth, &twin.colour.texture)
    } else {
        (&twin.colour.texture, depth)
    };
    crate::resource::TWINS[2 + usize::from(colour)].fetch_add(1, Ordering::Relaxed);
    // shortcut: the depth plane's twin is not given the plane (that is a
    // pass the other way: the plane read by a shader, the twin as its
    // target). The twin then lacks what draws and clears wrote to the
    // plane since shaders last wrote the twin. In the title
    // nothing writes that plane but the twin's pass (its 192 draws against
    // it only test, run 29), so the twin lacks nothing. Counted.
    if colour && twin.plane.is_some() {
        crate::resource::PLANES[1].fetch_add(1, Ordering::Relaxed);
    }
    let Some(through) = &twin.through else {
        // SAFETY: an open list and two live textures.
        unsafe { list.CopyResource(to, from) };
        return;
    };
    // A stencil plane and its twin: each mip and slice of the plane goes
    // into the buffer, laid out as the host lays the plane out for copies,
    // and from the buffer into the other texture, whole subresources both
    // times. In the depth texture the stencil plane's subresources follow
    // the depth plane's; the twin has the one plane.
    let Some(host) = host() else { return };
    // SAFETY: a live texture.
    let of = unsafe { depth.GetDesc() };
    let planes = u32::from(of.MipLevels) * u32::from(of.DepthOrArraySize);
    let mut rows = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); planes as usize];
    // SAFETY: a plain query writing `planes` footprints.
    unsafe {
        host.device.GetCopyableFootprints(
            &of,
            planes,
            planes,
            0,
            Some(rows.as_mut_ptr()),
            None,
            None,
            None,
        );
    }
    let (first_from, first_to) = if colour { (planes, 0) } else { (0, planes) };
    let subresource = |texture: &ID3D12Resource, index: u32| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: a borrowed pointer the location never releases.
        pResource: unsafe { std::mem::transmute_copy(texture) },
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            SubresourceIndex: index,
        },
    };
    let placed = |row: &D3D12_PLACED_SUBRESOURCE_FOOTPRINT| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: as above.
        pResource: unsafe { std::mem::transmute_copy(through) },
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: *row,
        },
    };
    let (common, source, dest) = (
        D3D12_RESOURCE_STATE_COMMON,
        D3D12_RESOURCE_STATE_COPY_SOURCE,
        D3D12_RESOURCE_STATE_COPY_DEST,
    );
    // SAFETY: an open list and live resources; the buffer was made as big
    // as these footprints, and rests in the common state between copies.
    unsafe {
        list.ResourceBarrier(&[transition(through, common, dest)]);
        for (i, row) in rows.iter().enumerate() {
            let index = first_from + i as u32;
            list.CopyTextureRegion(&placed(row), 0, 0, 0, &subresource(from, index), None);
        }
        list.ResourceBarrier(&[transition(through, dest, source)]);
        for (i, row) in rows.iter().enumerate() {
            let index = first_to + i as u32;
            list.CopyTextureRegion(&subresource(to, index), 0, 0, 0, &placed(row), None);
        }
        list.ResourceBarrier(&[transition(through, source, common)]);
    }
}

/// Whether device-removed data is on (`VICTORY_D3D12_DRED`, diagnostics
/// builds).
pub(crate) fn dred_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| cfg!(feature = "diagnostics") && crate::switch::on("VICTORY_D3D12_DRED") && !dred_faults() && !dred_light())
}

/// Breadcrumbs and the faulting address, but no markers and no texts
/// (`VICTORY_D3D12_DRED=light`): which list a removed device stopped in, at
/// which of its commands, and the pipelines the list binds; formatting a text
/// for every command is what makes the whole of it slow.
pub(crate) fn dred_light() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        cfg!(feature = "diagnostics") && std::env::var_os("VICTORY_D3D12_DRED").is_some_and(|v| v == "light")
    })
}

/// Any of the three.
pub(crate) fn dred_any() -> bool {
    dred_on() || dred_light() || dred_faults()
}

/// Whether only the faulting address of a removed device is kept
/// (`VICTORY_D3D12_DRED=faults`): no breadcrumbs, no markers and no texts, so
/// it costs next to nothing and can stay on while the title is played.
pub(crate) fn dred_faults() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        cfg!(feature = "diagnostics") && std::env::var_os("VICTORY_D3D12_DRED").is_some_and(|v| v == "faults")
    })
}

/// The lists alive while device-removed data is on, by the number their name
/// ends in, with their marker texts and the pipelines they bind: a report made
/// on another thread than the one that submits has no lists of its own.
#[cfg(feature = "diagnostics")]
#[allow(clippy::type_complexity)]
static LIST_NOTES: Mutex<
    std::collections::BTreeMap<
        u32,
        (
            std::sync::Weak<Mutex<Vec<Note>>>,
            std::sync::Weak<Mutex<std::collections::BTreeSet<String>>>,
            std::sync::Weak<Mutex<indirects::Indirects>>,
        ),
    >,
> = Mutex::new(std::collections::BTreeMap::new());

/// The number in the name of a list of ours ("victory host list 7", which the
/// debug layer ends with a note of its own in brackets).
#[cfg(feature = "diagnostics")]
fn list_number(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("victory host list ")?;
    let digits = rest.split(' ').next()?;
    (rest.len() == digits.len() || rest[digits.len()..].starts_with(" (")).then(|| digits.parse().ok()).flatten()
}

/// Indirect mesh dispatches since the last frame line: the largest group
/// count a record asked for, and the groups asked in all (from the lists'
/// budget buffers, a run late).
static MESH_GROUPS: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Indirect records that ran empty for want of their list's budget, and the
/// largest cost of one (told from 2^22 on), likewise.
static BUDGET_NOTES: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Whether a list's indirect-work budget lives in the card's own memory
/// (`VICTORY_INDIRECT_CARD_BUDGET=0` keeps it in memory the CPU maps, as
/// before). The clamp charges it with atomics, at least two in a row for
/// every clamp; in mapped memory on a card of its own each of them
/// crosses the bus.
fn card_budget() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_INDIRECT_CARD_BUDGET").is_none_or(|v| v != "0"))
}

/// Whether each list of a submission runs and is timed on its own, slow
/// ones logged with their commands (`VICTORY_GPU_TIMING`, diagnostics
/// builds; the commands are noted with `VICTORY_D3D12_DRED` on).
#[cfg(feature = "diagnostics")]
fn timing() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_GPU_TIMING"))
}

/// Names a host object for the device-removed report, which names the
/// allocations a page fault hit (only with device-removed data on), or for
/// the frame recorder (`VICTORY_RECORD`).
pub(crate) fn name(object: &impl Interface, text: impl FnOnce() -> String) {
    #[cfg(feature = "diagnostics")]
    if crate::book::on()
        && let Ok(resource) = object.cast::<ID3D12Resource>()
    {
        let text = text();
        crate::book::made(&resource, || text.clone());
        return name_it(object, || text);
    }
    name_it(object, text);
}

fn name_it(object: &impl Interface, text: impl FnOnce() -> String) {
    #[cfg(feature = "diagnostics")]
    if crate::replay::record::on() {
        let text = text();
        crate::replay::record::name(object, &text);
        if dred_any()
            && let Ok(object) = object.cast::<ID3D12Object>()
        {
            // SAFETY: a plain call on a live object.
            let _ = unsafe { object.SetName(&windows::core::HSTRING::from(text)) };
        }
        return;
    }
    if dred_any()
        && let Ok(object) = object.cast::<ID3D12Object>()
    {
        // SAFETY: a plain call on a live object.
        let _ = unsafe { object.SetName(&windows::core::HSTRING::from(text())) };
    }
}

/// One in [`ALIVE`]`[0]` while it lives (a host list), and one in
/// [`LISTS`]`[3]` until it is first reset.
struct Counted {
    /// Not reset since it was made.
    fresh: std::sync::atomic::AtomicBool,
}

impl Counted {
    fn new() -> Counted {
        ALIVE[0].fetch_add(1, Ordering::Relaxed);
        LISTS[3].fetch_add(1, Ordering::Relaxed);
        Counted {
            fresh: std::sync::atomic::AtomicBool::new(true),
        }
    }

    /// The list is reset: it is in use.
    fn used(&self) {
        if self.fresh.swap(false, Ordering::Relaxed) {
            LISTS[3].fetch_sub(1, Ordering::Relaxed);
        }
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        ALIVE[0].fetch_sub(1, Ordering::Relaxed);
        self.used();
    }
}

/// A chunk of upload memory for lists' scratch data: the buffer, its
/// mapping, and its cached GPU virtual address.
struct Chunk {
    buffer: ID3D12Resource,
    data: usize,
    gpu: u64,
}

// SAFETY: a D3D12 resource (free-threaded) and its persistent mapping,
// written only by the list that holds the chunk.
unsafe impl Send for Chunk {}

/// Upload chunks handed out front to back: the chunks (each with its
/// bytes), the one in use and the bytes used in it.
#[derive(Default)]
struct Scratch {
    chunks: Vec<(Chunk, u64)>,
    current: usize,
    used: u64,
}

/// Device-local (`DEFAULT` VRAM) 256-byte-aligned CBV scratch buffers owned by
/// a `HostList` for `HostList::placed_card_cbv`. Each chunk tracks whether it
/// has already been transitioned to `VERTEX_AND_CONSTANT_BUFFER` during the
/// current recording (buffers in that read-only state decay to `COMMON` when
/// the command list finishes executing).
#[derive(Default)]
struct CardScratch {
    chunks: Vec<(ID3D12Resource, u64, bool)>,
    current: usize,
    used: u64,
}

const CARD_SCRATCH_CHUNK: u64 = 64 << 10;

// SAFETY: the chunk pointers are persistent mappings of upload buffers.
unsafe impl Send for Scratch {}

impl Drop for Scratch {
    fn drop(&mut self) {
        give_chunks(&mut self.chunks);
    }
}

const SCRATCH_CHUNK: u64 = 4 << 20;
/// A list's first chunk when the chunks are shared ([`scratch_pool`]): most
/// lists put a few constants or a rectangle's corners there, and every
/// list that did took 4 MiB of the PC's memory for it.
const SCRATCH_FIRST: u64 = 256 << 10;
/// The most bytes of chunks kept while no list holds them.
const SPARE_MOST: u64 = 128 << 20;
/// The same with [`keep_freed`].
const SPARE_KEPT: u64 = 1 << 30;

/// The most bytes of chunks kept while no list holds them: [`SPARE_KEPT`]
/// with [`keep_freed`] on a PC of more than 32 GB, else [`SPARE_MOST`].
/// `VICTORY_SCRATCH_SPARE_MB` sets it instead (`0`: none kept, every chunk
/// is freed when its list gives it back). Lower, more chunks are freed at
/// give-back and made anew by the next list; nothing else changes.
fn spare_most() -> u64 {
    static ASKED: OnceLock<Option<u64>> = OnceLock::new();
    let asked = *ASKED.get_or_init(|| {
        std::env::var("VICTORY_SCRATCH_SPARE_MB")
            .ok()
            .and_then(|v| v.trim().parse().ok())
    });
    spare_limit(asked, keep_freed(), crate::residency::limited_host_ram())
}

/// [`spare_most`] for a limit asked in MiB, [`keep_freed`] and a PC of
/// 32 GB or less (`limited`).
fn spare_limit(asked_mb: Option<u64>, keep: bool, limited: bool) -> u64 {
    match asked_mb {
        Some(mb) => mb.saturating_mul(1 << 20),
        None if keep && !limited => SPARE_KEPT,
        None => SPARE_MOST,
    }
}

/// Whether lists share their scratch chunks: a list takes a chunk when it
/// first needs one, a small one first, and gives all of them back when it
/// is reset or dropped, for the next list. Before, a list kept every chunk
/// it ever took (4 MiB each) for as long as it lived, used or not, and the
/// host lists of held submissions, which live for one submission, each
/// made theirs anew: some 57 upload buffers of 4 MiB made, zeroed and
/// freed per frame of gameplay (run 60).
/// `VICTORY_SCRATCH_POOL=0`: chunks of 4 MiB kept by their list, as before.
fn scratch_pool() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SCRATCH_POOL").is_none_or(|v| v != "0"))
}

/// Things of some sizes that nothing holds now, kept for whoever next asks
/// for one of the same size.
struct Spare<T> {
    kept: Vec<(T, u64)>,
    bytes: u64,
}

impl<T> Spare<T> {
    const fn new() -> Self {
        Spare { kept: Vec::new(), bytes: 0 }
    }

    /// A kept thing of `size` bytes, the one given last.
    fn take(&mut self, size: u64) -> Option<T> {
        let at = self.kept.iter().rposition(|(_, s)| *s == size)?;
        self.bytes -= size;
        Some(self.kept.remove(at).0)
    }

    /// Keeps `thing` (`size` bytes) unless that takes the kept bytes past
    /// `most`: then it comes back.
    fn give(&mut self, thing: T, size: u64, most: u64) -> Option<T> {
        if self.bytes + size > most {
            return Some(thing);
        }
        self.bytes += size;
        self.kept.push((thing, size));
        None
    }
}

/// Texture readback buffers are kept apart from the mapped upload chunks.
/// Pool only common sizes and count buffer widths, not driver residency.
/// On by default (`VICTORY_READBACK_POOL=0` disables pooling;
/// `VICTORY_READBACK_POOL_MB` overrides the 128 MiB idle cap).
fn texture_readback_idle_limit() -> u64 {
    static LIMIT: OnceLock<u64> = OnceLock::new();
    *LIMIT.get_or_init(|| {
        if std::env::var_os("VICTORY_READBACK_POOL").is_some_and(|value| value == "0") {
            return 0;
        }
        std::env::var("VICTORY_READBACK_POOL_MB")
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            .and_then(|mib| mib.checked_mul(1 << 20))
            .unwrap_or(128 << 20)
    })
}

#[derive(Clone, Copy, Default)]
pub(crate) struct ReadbackStats {
    pub(crate) created: u64,
    pub(crate) reused: u64,
    pub(crate) allocation_failures: u64,
    pub(crate) allocation_us: u64,
    pub(crate) peak_allocation_us: u64,
    pub(crate) active_buffers: u64,
    pub(crate) active_bytes: u64,
    pub(crate) peak_active_bytes: u64,
    pub(crate) idle_bytes: u64,
    pub(crate) peak_idle_bytes: u64,
}

struct ReadbackPool<T>(Mutex<(Spare<T>, ReadbackStats)>);

impl<T> ReadbackPool<T> {
    fn new() -> Self {
        Self(Mutex::new((Spare::new(), ReadbackStats::default())))
    }

    fn take(
        &self,
        size: u64,
        idle_limit: u64,
        mut allocate: impl FnMut(u64) -> Option<T>,
    ) -> Option<ReadbackLease<'_, T>> {
        let size = size.max(1);
        let class = size
            .max(64 << 10)
            .checked_next_power_of_two()
            .filter(|&bytes| bytes <= (16 << 20) && bytes <= idle_limit);
        if let Some(bytes) = class {
            let (idle, stats) = &mut *self.0.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(buffer) = idle.take(bytes) {
                stats.reused += 1;
                stats.idle_bytes = idle.bytes;
                return Some(self.lease(buffer, bytes, idle_limit, stats));
            }
        }

        // Do not hold the pool lock across a driver allocation. If rounding
        // up was refused, make the old, exact-sized allocation once.
        let capacity = class.unwrap_or(size);
        let mut allocation_us = 0;
        let mut peak_allocation_us = 0;
        let mut measured_allocate = |bytes| {
            let started = std::time::Instant::now();
            let buffer = allocate(bytes);
            let us = started.elapsed().as_micros() as u64;
            allocation_us += us;
            peak_allocation_us = peak_allocation_us.max(us);
            buffer
        };
        let (buffer, bytes, retain, failed_first) = match measured_allocate(capacity) {
            Some(buffer) => (Some(buffer), capacity, class.map_or(0, |_| idle_limit), 0),
            None if capacity != size => (measured_allocate(size), size, 0, 1),
            None => (None, size, 0, 0),
        };
        let (_, stats) = &mut *self.0.lock().unwrap_or_else(|e| e.into_inner());
        stats.allocation_failures += failed_first + u64::from(buffer.is_none());
        stats.allocation_us += allocation_us;
        stats.peak_allocation_us = stats.peak_allocation_us.max(peak_allocation_us);
        let buffer = buffer?;
        stats.created += 1;
        Some(self.lease(buffer, bytes, retain, stats))
    }

    fn lease(
        &self,
        buffer: T,
        bytes: u64,
        idle_limit: u64,
        stats: &mut ReadbackStats,
    ) -> ReadbackLease<'_, T> {
        stats.active_buffers += 1;
        stats.active_bytes += bytes;
        stats.peak_active_bytes = stats.peak_active_bytes.max(stats.active_bytes);
        ReadbackLease { pool: self, buffer: Some(buffer), bytes, idle_limit }
    }
}

pub(crate) type TextureReadback = ReadbackLease<'static, ID3D12Resource>;

/// An exclusive buffer owned by a list's recorded texture readback. It stays
/// checked out while that recording exists, even after one execution lands.
pub(crate) struct ReadbackLease<'a, T> {
    pool: &'a ReadbackPool<T>,
    buffer: Option<T>,
    bytes: u64,
    idle_limit: u64,
}

impl<T> ReadbackLease<'_, T> {
    pub(crate) fn resource(&self) -> &T {
        self.buffer.as_ref().expect("a live readback has its buffer")
    }

    pub(crate) fn stats(&self) -> ReadbackStats {
        self.pool.0.lock().unwrap_or_else(|e| e.into_inner()).1
    }
}

impl<T> Drop for ReadbackLease<'_, T> {
    fn drop(&mut self) {
        let Some(buffer) = self.buffer.take() else { return };
        let released = {
            let (idle, stats) = &mut *self.pool.0.lock().unwrap_or_else(|e| e.into_inner());
            stats.active_buffers -= 1;
            stats.active_bytes -= self.bytes;
            let released = idle.give(buffer, self.bytes, self.idle_limit);
            stats.idle_bytes = idle.bytes;
            stats.peak_idle_bytes = stats.peak_idle_bytes.max(stats.idle_bytes);
            released
        };
        // Drop a committed D3D12 resource outside the lock.
        drop(released);
    }
}

#[cfg(test)]
mod readback_pool_tests {
    use super::*;

    #[test]
    fn readback_pool_leases_are_exclusive_until_retired_and_idle_bytes_are_bounded() {
        const CLASS: u64 = 64 << 10;
        let pool = ReadbackPool::new();
        let mut created = 0;
        let mut allocate = |bytes| {
            assert_eq!(bytes, CLASS);
            created += 1;
            Some(created)
        };
        let first = pool.take(32 << 10, CLASS, &mut allocate).unwrap();
        let second = pool.take(32 << 10, CLASS, &mut allocate).unwrap();
        assert_eq!(*first.resource(), 1);
        assert_eq!(*second.resource(), 2);
        // Inspecting the same recording again (as a repeated submission
        // does at landing) cannot make its still-owned buffer available.
        assert_eq!(*first.resource(), 1);
        let stats = first.stats();
        assert_eq!((stats.created, stats.reused, stats.active_buffers), (2, 0, 2));
        assert_eq!((stats.active_bytes, stats.peak_active_bytes, stats.idle_bytes), (2 * CLASS, 2 * CLASS, 0));

        drop(first);
        let reused = pool.take(32 << 10, CLASS, &mut allocate).unwrap();
        assert_eq!(*reused.resource(), 1);
        assert_eq!(*second.resource(), 2);
        drop(reused);
        drop(second);
        let stats = pool.0.lock().unwrap().1;
        assert_eq!((stats.created, stats.reused, stats.active_buffers, stats.active_bytes), (2, 1, 0, 0));
        assert_eq!((stats.idle_bytes, stats.peak_idle_bytes), (CLASS, CLASS));
    }

    #[test]
    fn readback_pool_uses_exact_unshared_allocations_when_disabled_or_over_the_class_limit() {
        let pool = ReadbackPool::new();
        for (size, limit) in [(32 << 10, 0), (32 << 10, 16 << 10), ((16 << 20) + 1, 256 << 20)] {
            let lease = pool.take(size, limit, Some).unwrap();
            assert_eq!(*lease.resource(), size);
        }
        let stats = pool.0.lock().unwrap().1;
        assert_eq!((stats.created, stats.reused, stats.idle_bytes, stats.active_buffers), (3, 0, 0, 0));
    }

    #[test]
    fn readback_pool_tries_original_size_after_a_rounded_allocation_fails() {
        let pool = ReadbackPool::new();
        let mut attempts = Vec::new();
        let lease = pool
            .take(32 << 10, 256 << 20, |size| {
                attempts.push(size);
                (size == (32 << 10)).then_some(size)
            })
            .unwrap();
        assert_eq!(attempts, [64 << 10, 32 << 10]);
        assert_eq!(lease.stats().allocation_failures, 1);
        assert_eq!(*lease.resource(), 32 << 10);
        drop(lease);
        assert!(pool.take(32 << 10, 256 << 20, |_| None).is_none());
        let stats = pool.0.lock().unwrap().1;
        assert_eq!((stats.created, stats.allocation_failures, stats.idle_bytes), (1, 3, 0));
    }

    #[test]
    fn readback_pool_keeps_closed_recordings_exclusive_until_reset() {
        const ROW: u64 = 256;
        const CLASS: u64 = 64 << 10;
        let host = host().expect("D3D12 is needed for the readback recording test");
        // SAFETY: a private queue and fence on the same device as the test lists.
        let (queue, fence): (ID3D12CommandQueue, ID3D12Fence) = unsafe {
            (
                host.device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                }).unwrap(),
                host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap(),
            )
        };
        let submit = |lists: &[Option<ID3D12CommandList>], target| {
            // SAFETY: lists are closed and their resources are kept through completion.
            let signal = unsafe {
                queue.ExecuteCommandLists(lists);
                queue.Signal(&fence, target)
            };
            if signal.is_err() {
                return false;
            }
            let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                // SAFETY: a plain query of the test's private fence.
                let completed = unsafe { fence.GetCompletedValue() };
                if completed == u64::MAX || std::time::Instant::now() >= end {
                    return false;
                }
                if completed >= target {
                    return true;
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        };
        let take = || -> TextureReadback {
            host.texture_readbacks
                .take(ROW, CLASS, |bytes| host.read_back_buffer(bytes))
                .expect("a pooled readback buffer")
        };
        let record = |source: &ID3D12Resource, lease: TextureReadback, dst: &mut [u8; ROW as usize]| {
            let list = host.new_list().unwrap();
            // SAFETY: a full initialized upload row, an open list, and a
            // live readback resource in COPY_DEST.
            unsafe { list.list.CopyBufferRegion(lease.resource(), 0, source, 0, ROW) };
            list.deferred().texture_backs.push(crate::texback::buffer_back_for_test(lease, dst));
            list.close();
            list
        };
        let upload = |value: u8| {
            let (buffer, data) = host.upload_buffer(ROW).expect("a mapped upload row");
            assert!(!data.is_null());
            // SAFETY: the upload row is mapped and has no GPU users yet.
            unsafe { data.write_bytes(value, ROW as usize) };
            (buffer, data)
        };
        let (source_a, data_a) = upload(0x1a);
        let mut dst_a = [0; ROW as usize];
        let lease_a = take();
        let address_a = lease_a.resource().as_raw();
        let list_a = record(&source_a, lease_a, &mut dst_a);
        if !submit(&[Some(list_a.list.cast().unwrap())], 1) {
            // Keep potential GPU uses alive on the failure path.
            std::mem::forget((list_a, source_a, queue.clone(), fence.clone()));
            panic!("first readback fence did not complete");
        }
        read_backs(&list_a);
        assert_eq!(&dst_a[..4], &[0x1a; 4]);

        // The first fence did not retire the closed recording. A second
        // list must get a different destination before both run together.
        let lease_b = take();
        assert_ne!(lease_b.resource().as_raw(), address_a);
        let (source_b, _) = upload(0x2b);
        let mut dst_b = [0; ROW as usize];
        let list_b = record(&source_b, lease_b, &mut dst_b);
        // SAFETY: the previous GPU read of source_a has finished.
        unsafe { data_a.write_bytes(0x3c, ROW as usize) };
        let lists = [Some(list_a.list.cast().unwrap()), Some(list_b.list.cast().unwrap())];
        if !submit(&lists, 2) {
            std::mem::forget((list_a, list_b, source_a, source_b, queue.clone(), fence.clone()));
            panic!("second readback fence did not complete");
        }
        drop(lists);
        read_backs(&list_a);
        read_backs(&list_b);
        assert_eq!(&dst_a[..4], &[0x3c; 4]);
        assert_eq!(&dst_b[..4], &[0x2b; 4]);

        list_a.reset();
        let reassigned = take();
        assert_eq!(reassigned.resource().as_raw(), address_a);
    }
}

/// O(1) LIFO scratch-chunk stacks split by the two hot sizes (`SCRATCH_FIRST`
/// and `SCRATCH_CHUNK`), plus a small side list for rare arbitrary-sized movie
/// plane uploads (`plane_uploads`), all sharing one byte cap (`spare_most()`, #909).
struct ChunkSpare<T = Chunk> {
    first: Vec<T>,
    full: Vec<T>,
    other: Vec<(T, u64)>,
    bytes: u64,
}

impl<T> ChunkSpare<T> {
    const fn new() -> Self {
        Self {
            first: Vec::new(),
            full: Vec::new(),
            other: Vec::new(),
            bytes: 0,
        }
    }

    /// Takes the most recently returned chunk of `size` bytes (O(1) LIFO for
    /// `SCRATCH_FIRST` and `SCRATCH_CHUNK`).
    fn take(&mut self, size: u64) -> Option<T> {
        let chunk = match size {
            SCRATCH_FIRST => self.first.pop()?,
            SCRATCH_CHUNK => self.full.pop()?,
            _ => {
                let at = self.other.iter().rposition(|(_, s)| *s == size)?;
                self.other.remove(at).0
            }
        };
        self.bytes -= size;
        Some(chunk)
    }

    /// Admits chunks that fit within `most`; rejected chunks remain in `chunks`
    /// so the caller drops their COM resources outside the pool lock.
    fn give(&mut self, chunks: &mut Vec<(T, u64)>, most: u64) {
        let mut rejected = Vec::new();
        for (chunk, size) in chunks.drain(..) {
            if size <= most.saturating_sub(self.bytes) {
                self.bytes += size;
                match size {
                    SCRATCH_FIRST => self.first.push(chunk),
                    SCRATCH_CHUNK => self.full.push(chunk),
                    _ => self.other.push((chunk, size)),
                }
            } else {
                rejected.push((chunk, size));
            }
        }
        *chunks = rejected;
    }

    /// Drains oldest idle chunks until `self.bytes <= keep`, returning them so
    /// their COM resources drop outside the pool lock.
    fn trim(&mut self, keep: u64) -> Vec<(T, u64)> {
        let mut freed = Vec::new();
        let mut n = 0;
        while n < self.other.len() && self.bytes > keep {
            self.bytes -= self.other[n].1;
            n += 1;
        }
        if n > 0 {
            freed.extend(self.other.drain(..n));
        }
        let mut n = 0;
        while n < self.full.len() && self.bytes > keep {
            self.bytes -= SCRATCH_CHUNK;
            n += 1;
        }
        if n > 0 {
            freed.extend(self.full.drain(..n).map(|c| (c, SCRATCH_CHUNK)));
        }
        let mut n = 0;
        while n < self.first.len() && self.bytes > keep {
            self.bytes -= SCRATCH_FIRST;
            n += 1;
        }
        if n > 0 {
            freed.extend(self.first.drain(..n).map(|c| (c, SCRATCH_FIRST)));
        }
        freed
    }
}

/// Scratch chunks no list holds.
static SPARE: Mutex<ChunkSpare> = Mutex::new(ChunkSpare::new());

/// Whether [`HostList`] scratch chunks use CPU write-back (`L0`) memory
/// instead of write-combined upload memory (on by default; `VICTORY_SCRATCH_WB=0`
/// restores write-combined upload heap). Keeps small hot constant/draw scratch
/// chunks in L3 cache for faster command translation and fills.
fn scratch_wb() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SCRATCH_WB").is_none_or(|v| v != "0"))
}

/// A scratch chunk of `size` bytes: one kept ([`SPARE`]) or a new one.
fn take_chunk(host: &Host, size: u64) -> Option<Chunk> {
    if scratch_pool()
        && let Some(chunk) = SPARE.lock().unwrap_or_else(|e| e.into_inner()).take(size)
    {
        ALIVE[3].fetch_sub(1, Ordering::Relaxed);
        ALIVE[4].fetch_sub(size, Ordering::Relaxed);
        ALIVE[5].fetch_add(1, Ordering::Relaxed);
        return Some(chunk);
    }
    let (buffer, data) = if scratch_wb() {
        host.writeback_upload_buffer(size).or_else(|| host.upload_buffer(size))?
    } else {
        host.upload_buffer(size)?
    };
    name(&buffer, || "list scratch".into());
    ALIVE[1].fetch_add(1, Ordering::Relaxed);
    ALIVE[2].fetch_add(size, Ordering::Relaxed);
    // SAFETY: a live upload buffer.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() };
    Some(Chunk {
        buffer,
        data: data as usize,
        gpu,
    })
}

/// A list is done with `chunks` (it was reset after its submissions ran,
/// or dropped): kept for the next list, or freed past [`spare_most`] and
/// outside the [`SPARE`] lock.
fn give_chunks(chunks: &mut Vec<(Chunk, u64)>) {
    if chunks.is_empty() {
        return;
    }
    if scratch_pool() {
        let most = spare_most();
        let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
        let (before_count, before_bytes) = (chunks.len(), spare.bytes);
        spare.give(chunks, most);
        if chunks.len() != before_count {
            ALIVE[3].fetch_add((before_count - chunks.len()) as u64, Ordering::Relaxed);
            ALIVE[4].fetch_add(spare.bytes - before_bytes, Ordering::Relaxed);
        }
    }
    if !chunks.is_empty() {
        ALIVE[1].fetch_sub(chunks.len() as u64, Ordering::Relaxed);
        let released = chunks.iter().fold(0u64, |sum, c| sum.wrapping_add(c.1));
        ALIVE[2].fetch_sub(released, Ordering::Relaxed);
    }
    // Drop rejected COM resources outside the pool lock. Keep at most four
    // empty slots per list for the next recording.
    if chunks.capacity() > 4 {
        *chunks = Vec::new();
    } else {
        chunks.clear();
    }
}

/// The bytes of spare scratch chunks kept while host memory is pressured
/// (`VICTORY_SPARE_WARM_MB`, 128 unless set; 0: none, as before).
fn spare_warm() -> u64 {
    static WARM: OnceLock<u64> = OnceLock::new();
    *WARM.get_or_init(|| {
        std::env::var("VICTORY_SPARE_WARM_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map_or(128 << 20, |mb| mb.min(4096) << 20)
    })
}

/// Spare scratch chunks let go by the pressure trim since the start, and
/// their bytes.
pub(crate) static SPARE_PRESSURE_TRIMMED: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Drops spare scratch chunks kept idle when host memory is pressured, the
/// oldest first, down to `keep` bytes.
fn trim_spare_chunks(keep: u64) {
    uav_pool::trim_uav_spare();
    let freed = SPARE.lock().unwrap_or_else(|e| e.into_inner()).trim(keep);
    if freed.is_empty() {
        return;
    }
    let count = freed.len() as u64;
    let bytes: u64 = freed.iter().map(|(_, s)| *s).sum();
    SPARE_PRESSURE_TRIMMED[0].fetch_add(count, Ordering::Relaxed);
    SPARE_PRESSURE_TRIMMED[1].fetch_add(bytes, Ordering::Relaxed);
    ALIVE[1].fetch_sub(count, Ordering::Relaxed);
    ALIVE[2].fetch_sub(bytes, Ordering::Relaxed);
    ALIVE[3].fetch_sub(count, Ordering::Relaxed);
    ALIVE[4].fetch_sub(bytes, Ordering::Relaxed);
    drop(freed);
}

/// One live in-flight allocation inside [`CardRing`].
struct CardRingSpan {
    id: u64,
    start: u32,
    end: u32,
    done: bool,
}

/// FIFO ring allocator for `CardWork::differs` and `CardWork::jobs`.
/// Plans allocate contiguous bump regions `[start, end)` and release them
/// when `Host::card_done` runs after the GPU fence completes, preventing full
/// GPU pipeline drains (`WHY_MOST`) while the card stays 95–100% busy.
struct CardRing {
    cap: u32,
    tail: u32,
    live: std::collections::VecDeque<CardRingSpan>,
}

impl CardRing {
    fn new(cap: u32) -> Self {
        Self {
            cap,
            tail: 0,
            live: std::collections::VecDeque::new(),
        }
    }

    /// Returns `(start, limit)` of the contiguous slice `[start, limit)` safe
    /// for a new plan to bump-allocate from without touching any live span.
    /// Wraps `tail` back to `0` once the remaining tail falls below `wrap_min`
    /// and the freed prefix `[0, head)` has strictly more room.
    fn prepare_plan(&mut self, wrap_min: u32) -> (u32, u32) {
        let Some(front) = self.live.front() else {
            self.tail = 0;
            return (0, self.cap);
        };
        let head = front.start;
        if self.tail > head {
            let at_end = self.cap - self.tail;
            if at_end >= wrap_min || head <= at_end {
                (self.tail, self.cap)
            } else {
                self.tail = 0;
                (0, head)
            }
        } else {
            (self.tail, head)
        }
    }

    /// Commits `[start, end)` for plan `id` after recording completes.
    fn commit(&mut self, id: u64, start: u32, end: u32) {
        debug_assert!(start <= end && end <= self.cap);
        if end > start {
            self.tail = end;
            self.live.push_back(CardRingSpan { id, start, end, done: false });
        }
    }

    /// Marks plan `id` finished and reclaims completed spans from the front.
    fn release(&mut self, id: u64) {
        if let Some(span) = self.live.iter_mut().find(|s| s.id == id) {
            span.done = true;
        }
        while self.live.front().is_some_and(|s| s.done) {
            self.live.pop_front();
        }
        if self.live.is_empty() {
            self.tail = 0;
        }
    }

    /// Largest contiguous region immediately available for the next plan.
    fn free_contiguous(&self) -> u32 {
        let Some(front) = self.live.front() else {
            return self.cap;
        };
        let head = front.start;
        if self.tail > head {
            (self.cap - self.tail).max(head)
        } else {
            head.saturating_sub(self.tail)
        }
    }

    fn reset(&mut self) {
        self.tail = 0;
        self.live.clear();
    }
}

/// Inline compare-pass capture state ([`land_capture`]), allocated only when
/// `VICTORY_LAND_CAPTURE=1` and [`relay`] are both active.
struct CardCapture {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
    /// Beside `differs`, the slot of `capture` each piece went to, and past
    /// them the plans' counters: PC memory, mapped.
    slots: (ID3D12Resource, usize, u64),
    /// The pieces the compare found differing, as it found them (PC memory, mapped).
    capture: (ID3D12Resource, usize, u64),
    /// Which slots of `capture` plans out hold.
    ring: CaptureRing,
    /// Next counter index in `slots` (`0..CAPTURE_COUNTERS`).
    counter: u32,
}

/// Whether the compare of a flight's ranges also captures the pieces it finds
/// differing in the same submission (`VICTORY_LAND_CAPTURE=1`; off by default),
/// so that the relay merges them without a fetch.
fn land_capture() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LAND_CAPTURE").is_some_and(|v| v == "1") && relay())
}

fn land_capture_bytes() -> u64 {
    static MB: OnceLock<u64> = OnceLock::new();
    *MB.get_or_init(|| {
        std::env::var("VICTORY_LAND_CAPTURE_MB")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(128)
            .clamp(4, 2048)
    }) << 20
}

/// Since the last frame-rate line ([`land_capture`]): pieces merged from
/// the capture and their bytes; pieces found differing that a plan with
/// slots fetched instead (its slots ran out, or the range was not compared).
static CAPTURE_STATS: [std::sync::atomic::AtomicU64; 3] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// The bytes of a slot of the capture: as `SLOT` in [`CARD_COMPARE_CAPTURE`].
const CAPTURE_SLOT: u64 = 65600;

/// The plans' counters past the results in [`CardCapture::slots`]: one each,
/// taken in turn (far more than plans are ever out at once).
const CAPTURE_COUNTERS: u32 = 4096;

/// A plan's slots of the capture: its counter (bytes into the slots buffer),
/// its first slot, and how many.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Capture {
    counter: u32,
    base: u32,
    limit: u32,
}

impl Capture {
    fn constants(self) -> [u32; 3] {
        [self.counter, self.base, self.limit]
    }
}

/// Which slots of the capture the plans out hold: runs, in the order the
/// plans were made.
#[derive(Default)]
struct CaptureRing {
    held: std::collections::VecDeque<(u32, u32)>,
    /// Where the next run starts.
    head: u32,
}

impl CaptureRing {
    /// Up to `want` slots of `slots` in all, in one run.
    fn take(&mut self, want: u32, slots: u32) -> Option<(u32, u32)> {
        if want == 0 {
            return None;
        }
        let Some(&(tail, _)) = self.held.front() else {
            self.head = 0;
            let n = want.min(slots);
            if n == 0 {
                return None;
            }
            self.held.push_back((0, n));
            self.head = n;
            return Some((0, n));
        };
        let (at, room) = if self.head > tail {
            let end = slots - self.head;
            if end >= want || end >= tail {
                (self.head, end)
            } else {
                (0, tail)
            }
        } else {
            (self.head, tail - self.head)
        };
        let n = want.min(room);
        if n == 0 {
            return None;
        }
        self.held.push_back((at, n));
        self.head = at + n;
        Some((at, n))
    }

    /// A run is let go (its plan is done with).
    fn give_back(&mut self, run: (u32, u32)) {
        if let Some(i) = self.held.iter().position(|&r| r == run) {
            self.held.remove(i);
        }
    }
}

/// What the host keeps for copies in the card's own memory
/// ([`crate::shadow::cards`]): three lists of ours and the compare.
struct CardWork {
    /// Before a submission's lists: what changed on the copies' CPU side
    /// goes to their card side. Those not in use: a plan takes one and
    /// gives it back when its submission has run (`Host::card_done`), so
    /// that submissions sent ahead ([`late`]) each have their own.
    sync: Vec<Prelude>,
    /// After them, in the same submission: the compare of the declared
    /// ranges with their bytes from before. As `sync`.
    check: Vec<Prelude>,
    /// After it ran: the pieces that differ come down.
    fetch: Prelude,
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
    /// Batched piece-table variant ([`CARD_COMPARE_BATCH`]): collapses many
    /// scattered spans of one copy into a single dispatch.
    batch_root: ID3D12RootSignature,
    batch_pso: ID3D12PipelineState,
    /// Persistent upload ring of `[piece, out_at_bytes]` job entries read by
    /// [`CARD_COMPARE_BATCH`] (buffer, mapping, bytes).
    jobs: (ID3D12Resource, usize, u64),
    /// One dword per piece compared, odd where the piece differs: PC
    /// memory, mapped (buffer, mapping, bytes).
    differs: (ID3D12Resource, usize, u64),
    /// Where the pieces that differ are fetched to: PC memory, mapped.
    fetched: Option<(ID3D12Resource, usize, u64)>,
    /// Ring allocator over `differs` dwords (in flight until `Host::card_done`).
    differs_ring: CardRing,
    /// Ring allocator over `jobs` entries (in flight until `Host::card_done`).
    jobs_ring: CardRing,
    /// Monotonic plan identifier for [`CardRing`] retirement.
    next_ring_id: u64,
    /// Plans made and not done with (`Host::card_done`).
    out: u32,
    /// Inline compare-pass capture state (`VICTORY_LAND_CAPTURE=1`).
    capture: Option<CardCapture>,
}

// SAFETY: D3D12 objects (free-threaded) and persistent mappings, used only
// under the submission lock.
unsafe impl Send for CardWork {}

static CARD_WORK: Mutex<Option<CardWork>> = Mutex::new(None);

/// The compare of a declared range of a copy in the card's memory with
/// its bytes from before, one group per 64 KiB piece (cut at multiples of
/// 64 KiB of title memory, as `Shadow::card_piece` cuts them): `differs`
/// gets a dword per piece, odd where a byte differs. The offsets are widened
/// to 16 bytes; buffers are multiples of 64 KiB, and a piece flagged for a
/// byte just outside the range costs a fetch that finds nothing.
///
/// A piece's 64 threads walk it side by side, each every 64th 16 bytes, and
/// one of them hashes their 64 hashes: 64 steps after one another. One thread
/// walked the piece before, 4,096 steps; the passes took 24.8 ms of a frame's
/// 82 on the card (capture replay1, 405 of them), most of it waiting for
/// those steps.
pub(crate) const CARD_COMPARE: &str = r#"
#define RS "RootConstants(num32BitConstants=6, b0), SRV(t0), UAV(u0), UAV(u1)"
cbuffer Span : register(b0) {
    uint first;    // the first piece
    uint skew;     // where the copy starts in its piece 0
    uint size;     // the copy's buffer, in bytes (a multiple of 64 KiB)
    uint pieces;
    uint out_at;   // the first piece's dword in `differs`, in bytes
    uint compare;  // 0: the hashes are stored; else compared with those stored (2: and then stored)
};
ByteAddressBuffer now : register(t0);
// 16 bytes per piece of the copy: the hash of its bytes when they were
// last sent up (or hashed whole, the first time).
RWByteAddressBuffer hashes : register(u0);
RWByteAddressBuffer differs : register(u1);
groupshared uint4 parts[64];
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_GroupID, uint thread : SV_GroupIndex) {
    uint piece = first + id.x;
    uint lo = piece * 65536u;
    lo = lo > skew ? lo - skew : 0u;
    uint hi = min((piece + 1u) * 65536u - skew, size);
    lo = lo & ~15u;
    hi = (hi + 15u) & ~15u;
    uint4 h = uint4(0x9E3779B9u, 0x85EBCA6Bu, 0xC2B2AE35u, 0x27D4EB2Fu) + thread;
    uint at = lo + thread * 16u;
    // Eight loads at once: one after the other, each waits for memory.
    [loop]
    for (; at + 7168u < hi; at += 8192u) {
        uint4 v0 = now.Load4(at + 0u);
        uint4 v1 = now.Load4(at + 1024u);
        uint4 v2 = now.Load4(at + 2048u);
        uint4 v3 = now.Load4(at + 3072u);
        uint4 v4 = now.Load4(at + 4096u);
        uint4 v5 = now.Load4(at + 5120u);
        uint4 v6 = now.Load4(at + 6144u);
        uint4 v7 = now.Load4(at + 7168u);
        h = (h ^ v0) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v1) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v2) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v3) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v4) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v5) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v6) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v7) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
    }
    [loop]
    for (; at < hi; at += 1024u) {
        h = (h ^ now.Load4(at)) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
    }
    parts[thread] = h;
    GroupMemoryBarrierWithGroupSync();
    [unroll]
    for (uint stride = 32u; stride > 0u; stride >>= 1u) {
        if (thread < stride) {
            uint4 x = (parts[thread] ^ parts[thread + stride]) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
            parts[thread] = x.yzwx ^ (x >> 15);
        }
        GroupMemoryBarrierWithGroupSync();
    }
    if (thread != 0u) return;
    h = parts[0];
    if (compare != 0u) {
        // The flag, and above it 31 bits of the hash (`torn`).
        uint folded = h.x ^ (h.y * 3u) ^ (h.z * 5u) ^ (h.w * 7u);
        differs.Store(out_at + id.x * 4u, (folded << 1u) | (any(h != hashes.Load4(piece * 16u)) ? 1u : 0u));
        // With the copy-back on its own thread: the next compare of the
        // piece finds what is written from here on.
        if (compare == 2u) hashes.Store4(piece * 16u, h);
    } else {
        hashes.Store4(piece * 16u, h);
    }
}
"#;

/// The hash [`CARD_COMPARE`] gives of a piece with its flag.
#[cfg(test)]
pub(crate) fn piece_hash(bytes: &[u8]) -> u32 {
    torn::hash(bytes)
}

/// Batched `[piece, out_at_bytes]` piece-table variant of [`CARD_COMPARE`]:
/// collapses many scattered spans of one copy and mode into a single dispatch.
/// Produces bit-identical hashes and `differs` dwords to [`CARD_COMPARE`].
pub(crate) const CARD_COMPARE_BATCH: &str = r#"
#define RS "RootConstants(num32BitConstants=4, b0), SRV(t0), SRV(t1), UAV(u0), UAV(u1)"
cbuffer Batch : register(b0) {
    uint skew;     // where the copy starts in its piece 0
    uint size;     // the copy's buffer, in bytes (a multiple of 64 KiB)
    uint job_base; // byte offset of the first uint2(piece, out_at_bytes) job in `jobs`
    uint compare;  // 0: store hashes; 1: compare; 2: compare and store
};
ByteAddressBuffer now : register(t0);
ByteAddressBuffer jobs : register(t1);
RWByteAddressBuffer hashes : register(u0);
RWByteAddressBuffer differs : register(u1);
groupshared uint4 parts[64];
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_GroupID, uint thread : SV_GroupIndex) {
    uint2 job = jobs.Load2(job_base + id.x * 8u);
    uint piece = job.x;
    uint out_at = job.y;
    uint lo = piece * 65536u;
    lo = lo > skew ? lo - skew : 0u;
    uint hi = min((piece + 1u) * 65536u - skew, size);
    lo = lo & ~15u;
    hi = (hi + 15u) & ~15u;
    uint4 h = uint4(0x9E3779B9u, 0x85EBCA6Bu, 0xC2B2AE35u, 0x27D4EB2Fu) + thread;
    uint at = lo + thread * 16u;
    [loop]
    for (; at + 7168u < hi; at += 8192u) {
        uint4 v0 = now.Load4(at + 0u);
        uint4 v1 = now.Load4(at + 1024u);
        uint4 v2 = now.Load4(at + 2048u);
        uint4 v3 = now.Load4(at + 3072u);
        uint4 v4 = now.Load4(at + 4096u);
        uint4 v5 = now.Load4(at + 5120u);
        uint4 v6 = now.Load4(at + 6144u);
        uint4 v7 = now.Load4(at + 7168u);
        h = (h ^ v0) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v1) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v2) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v3) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v4) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v5) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v6) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v7) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
    }
    [loop]
    for (; at < hi; at += 1024u) {
        h = (h ^ now.Load4(at)) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
    }
    parts[thread] = h;
    GroupMemoryBarrierWithGroupSync();
    [unroll]
    for (uint stride = 32u; stride > 0u; stride >>= 1u) {
        if (thread < stride) {
            uint4 x = (parts[thread] ^ parts[thread + stride]) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
            parts[thread] = x.yzwx ^ (x >> 15);
        }
        GroupMemoryBarrierWithGroupSync();
    }
    if (thread != 0u) return;
    h = parts[0];
    if (compare != 0u) {
        uint folded = h.x ^ (h.y * 3u) ^ (h.z * 5u) ^ (h.w * 7u);
        differs.Store(out_at, (folded << 1u) | (any(h != hashes.Load4(piece * 16u)) ? 1u : 0u));
        if (compare == 2u) hashes.Store4(piece * 16u, h);
    } else {
        hashes.Store4(piece * 16u, h);
    }
}
"#;

/// Whether a submission's snapshots (`crate::shadow::take_snapshots`) are
/// taken on the kept worker threads while the submitting thread brings copies
/// in the card's memory up to date (`VICTORY_SNAP_BESIDE=1`).
fn snap_beside() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_SNAP_BESIDE"))
}

/// Whether a submission sent ahead begins descriptor heap sync as soon as it
/// holds the submission lock (`VICTORY_HEAP_SYNC_FIRST=1`), overlapping it
/// with card-steps planning.
fn heap_sync_first() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_HEAP_SYNC_FIRST"))
}

/// Whether multi-span rehash and compare passes on a carded copy are batched
/// through [`CARD_COMPARE_BATCH`] (`VICTORY_CARD_BATCH=0`: off).
fn card_batch() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CARD_BATCH").is_none_or(|v| v != "0"))
}

/// Dispatches `count` pre-written `[piece, out_at_bytes]` entries starting at
/// job index `first_job` via [`CARD_COMPARE_BATCH`]. Returns the number of
/// `Dispatch` calls emitted.
///
/// # Safety
/// The list is open with `batch_root`, `batch_pso`, `now`, `jobs`, `hashes`,
/// and `differs` bound, and all job entries lie within `now`, `hashes`, and
/// `differs`.
unsafe fn card_batch_pass(
    list: &ID3D12GraphicsCommandList,
    skew: u32,
    size: u32,
    first_job: u32,
    count: u32,
    mode: u32,
) -> u64 {
    const MOST: u32 = D3D12_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION;
    let mut done = 0u32;
    let mut dispatches = 0u64;
    while done < count {
        let n = (count - done).min(MOST);
        let constants = [skew, size, (first_job + done) * 8, mode];
        // SAFETY: the caller's.
        unsafe {
            list.SetComputeRoot32BitConstants(0, 4, constants.as_ptr().cast(), 0);
            list.Dispatch(n, 1, 1);
        }
        done += n;
        dispatches += 1;
    }
    dispatches
}

/// Inline capture variant of [`CARD_COMPARE`] (`VICTORY_LAND_CAPTURE=1`):
/// uses the exact same parallel tree-reduction hash as [`CARD_COMPARE`] and
/// [`CARD_COMPARE_BATCH`], and when bit 2 of `compare` (`4`) is set, writes
/// differing pieces directly into `capture` slots during the compare pass.
const CARD_COMPARE_CAPTURE: &str = r#"
#define RS "RootConstants(num32BitConstants=9, b0), SRV(t0), UAV(u0), UAV(u1), UAV(u2), UAV(u3)"
#define SLOT 65600u
cbuffer Span : register(b0) {
    uint first;
    uint skew;
    uint size;
    uint pieces;
    uint out_at;
    uint compare;
    uint cap_counter;
    uint cap_base;
    uint cap_limit;
};
ByteAddressBuffer now : register(t0);
RWByteAddressBuffer hashes : register(u0);
RWByteAddressBuffer differs : register(u1);
RWByteAddressBuffer slots : register(u2);
RWByteAddressBuffer capture : register(u3);
groupshared uint4 parts[64];
groupshared uint taken;
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_GroupID, uint thread : SV_GroupIndex) {
    uint piece = first + id.x;
    uint lo = piece * 65536u;
    lo = lo > skew ? lo - skew : 0u;
    uint hi = min((piece + 1u) * 65536u - skew, size);
    lo = lo & ~15u;
    hi = (hi + 15u) & ~15u;
    uint4 h = uint4(0x9E3779B9u, 0x85EBCA6Bu, 0xC2B2AE35u, 0x27D4EB2Fu) + thread;
    uint at = lo + thread * 16u;
    [loop]
    for (; at + 7168u < hi; at += 8192u) {
        uint4 v0 = now.Load4(at + 0u);
        uint4 v1 = now.Load4(at + 1024u);
        uint4 v2 = now.Load4(at + 2048u);
        uint4 v3 = now.Load4(at + 3072u);
        uint4 v4 = now.Load4(at + 4096u);
        uint4 v5 = now.Load4(at + 5120u);
        uint4 v6 = now.Load4(at + 6144u);
        uint4 v7 = now.Load4(at + 7168u);
        h = (h ^ v0) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v1) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v2) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v3) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v4) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v5) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v6) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v7) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
    }
    [loop]
    for (; at < hi; at += 1024u) {
        h = (h ^ now.Load4(at)) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
    }
    parts[thread] = h;
    GroupMemoryBarrierWithGroupSync();
    [unroll]
    for (uint stride = 32u; stride > 0u; stride >>= 1u) {
        if (thread < stride) {
            uint4 x = (parts[thread] ^ parts[thread + stride]) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
            parts[thread] = x.yzwx ^ (x >> 15);
        }
        GroupMemoryBarrierWithGroupSync();
    }
    if (thread == 0u) {
        h = parts[0];
        uint slot = 0u;
        if (compare != 0u) {
            uint folded = h.x ^ (h.y * 3u) ^ (h.z * 5u) ^ (h.w * 7u);
            bool differ = any(h != hashes.Load4(piece * 16u));
            differs.Store(out_at + id.x * 4u, (folded << 1u) | (differ ? 1u : 0u));
            if ((compare & 2u) != 0u) hashes.Store4(piece * 16u, h);
            if ((compare & 4u) != 0u) {
                if (differ) {
                    uint n;
                    slots.InterlockedAdd(cap_counter, 1u, n);
                    if (n < cap_limit) slot = cap_base + n + 1u;
                }
                slots.Store(out_at + id.x * 4u, slot);
            }
        } else {
            hashes.Store4(piece * 16u, h);
        }
        taken = slot;
    }
    if ((compare & 4u) == 0u) return;
    GroupMemoryBarrierWithGroupSync();
    uint slot = taken;
    if (slot == 0u) return;
    uint to = (slot - 1u) * SLOT;
    [loop]
    for (uint a = lo + thread * 16u; a < hi; a += 1024u) {
        capture.Store4(to + (a - lo), now.Load4(a));
    }
}
"#;

/// One pass of [`CARD_COMPARE_CAPTURE`] over a span's pieces (`VICTORY_LAND_CAPTURE=1`).
///
/// # Safety
/// The list is open with `CardCapture`'s root signature, pipeline, and buffers set.
unsafe fn card_capture_pass(
    list: &ID3D12GraphicsCommandList,
    span: &crate::shadow::CardSpan,
    size: u32,
    at: u32,
    mode: u32,
    capture: [u32; 3],
) {
    const MOST: u32 = D3D12_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION;
    let mut done = 0;
    while done < span.pieces {
        let n = (span.pieces - done).min(MOST);
        let [counter, base, limit] = capture;
        let constants = [
            span.first + done,
            span.skew,
            size,
            n,
            (at + done) * 4,
            mode,
            counter,
            base,
            limit,
        ];
        // SAFETY: the caller's.
        unsafe {
            list.SetComputeRoot32BitConstants(0, 9, constants.as_ptr().cast(), 0);
            list.Dispatch(n, 1, 1);
        }
        done += n;
    }
}

/// One pass of [`CARD_COMPARE`] over a span's pieces, into `differs` from
/// dword `at` on (`mode` as the shader's `compare`): a group per piece, in
/// parts a dispatch can hold.
///
/// # Safety
/// The list is open with the compare's root signature, pipeline and buffers
/// set, and the pieces lie in the buffer.
unsafe fn card_pass(list: &ID3D12GraphicsCommandList, span: &crate::shadow::CardSpan, size: u32, at: u32, mode: u32) {
    const MOST: u32 = D3D12_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION;
    let mut done = 0;
    while done < span.pieces {
        let n = (span.pieces - done).min(MOST);
        let constants = [span.first + done, span.skew, size, n, (at + done) * 4, mode];
        // SAFETY: the caller's.
        unsafe {
            list.SetComputeRoot32BitConstants(0, 6, constants.as_ptr().cast(), 0);
            list.Dispatch(n, 1, 1);
        }
        done += n;
    }
}

/// Whether the pieces hashed again after ranges were sent up to a copy in
/// the card's memory are hashed in runs of pieces that touch, each piece
/// once (`VICTORY_CARD_REHASH_RUNS=1`; off by default), and not in a pass
/// per range sent up.
///
/// These passes are ours, they run on the card before every submission's
/// lists: a pass takes the time of one piece however few its pieces are.
/// Run 102 sent up 514 ranges a frame: 514 such passes. The same pieces are hashed either way;
/// a piece hashed when it need not be, or not hashed when it should, costs
/// a fetch that finds nothing and loses no shader write.
fn rehash_runs() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CARD_REHASH_RUNS").is_some_and(|v| v == "1"))
}

/// Since the last frame-rate line, of our own passes over copies in the
/// card's memory: hash passes after ranges were sent up, the pieces they
/// hashed, and compare passes after the lists.
static CARD_PASSES: [std::sync::atomic::AtomicU64; 6] = [const { std::sync::atomic::AtomicU64::new(0) }; 6];

/// Whether what shaders wrote to copies in the card's memory is merged
/// into title memory on several threads (`VICTORY_WIDE_MERGE=1`; off by
/// default). The pieces the card's compare found differing come down in
/// one fetch and were then merged one after the other on the thread that
/// settles: about 630 pieces and 40 MB a frame (run 104), each compared
/// with the copy's CPU side byte by byte and put into title memory through
/// the kernel. A piece is its own bytes of its copy and of title memory,
/// so eight threads take an eighth of them each. (Not with [`relay`], whose
/// landings do not come here: `crate::land` has threads of its own.)
fn wide_merge() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WIDE_MERGE").is_some_and(|v| v == "1"))
}

/// One declared range of a copy in the card's memory, in a submission.
struct CardRange {
    shadow: std::sync::Arc<crate::shadow::Shadow>,
    /// As declared (title addresses), for the statistics.
    declared: (usize, usize),
    span: crate::shadow::CardSpan,
    /// Its first piece's dword in the compare's results.
    at: u32,
    /// Whether the card compares it; else every piece is fetched.
    compared: bool,
    /// Looked at by `crate::picked`, and not declared: what is found changed
    /// there was written through a view nobody declared. Not landed.
    picked: bool,
    /// Picked by [`lazy`]: compared and stored (mode 2), and what is found
    /// tells `lazy` which pieces were written lately.
    lazy: bool,
}

/// One checksum dispatch. Disjoint declared byte ranges may occupy the same
/// 64 KiB piece; all of them must see the same comparison result before a
/// relay compare updates that piece's baseline hash.
struct CardCompareRun {
    shadow: std::sync::Arc<crate::shadow::Shadow>,
    span: crate::shadow::CardSpan,
    at: u32,
    picked: bool,
    lazy: bool,
}

fn compact_card_compares(ranges: &mut [CardRange], first_result: u32) -> (Vec<CardCompareRun>, u32) {
    const { assert!(std::mem::align_of::<crate::shadow::Shadow>() >= 4) };
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut by_copy = std::collections::HashMap::<usize, usize,
        std::hash::BuildHasherDefault<AddressHash>>::default();
    for (i, range) in ranges.iter().enumerate().filter(|(_, range)| range.compared) {
        // Shadow is >= 4-byte aligned; retain the distinction between observed
        // ranges, lazy ranges (mode 2), and regular declared writes.
        let key = std::sync::Arc::as_ptr(&range.shadow) as usize
            | usize::from(range.picked)
            | (usize::from(range.lazy) << 1);
        let group = *by_copy.entry(key).or_insert_with(|| {
            groups.push(Vec::new());
            groups.len() - 1
        });
        groups[group].push(i);
    }
    let mut runs = Vec::new();
    let mut at = first_result;
    for group in groups {
        let first = runs.len();
        let spans = crate::shadow::joined_piece_runs(group.iter().map(|&i| ranges[i].span).collect());
        for span in spans {
            let range = &ranges[group[0]];
            runs.push(CardCompareRun {
                shadow: range.shadow.clone(),
                span,
                at,
                picked: range.picked,
                lazy: range.lazy,
            });
            at += span.pieces;
        }
        for i in group {
            let range = &mut ranges[i];
            let joined = &runs[first..];
            let run = &joined[joined.partition_point(|run| run.span.first <= range.span.first) - 1];
            debug_assert!(range.span.first + range.span.pieces <= run.span.first + run.span.pieces);
            range.at = run.at + range.span.first - run.span.first;
        }
    }
    (runs, at)
}

#[cfg(test)]
mod compare_coalescing_tests {
    use super::*;

    fn shadow(start: u64) -> std::sync::Arc<crate::shadow::Shadow> {
        crate::shadow::Shadow::unbacked(start, std::ptr::null_mut(), 4 * 65536, false)
    }

    fn range(shadow: &std::sync::Arc<crate::shadow::Shadow>, from: usize, to: usize, picked: bool, compared: bool) -> CardRange {
        CardRange { shadow: shadow.clone(), declared: (from, to),
            span: shadow.card_run(from, to), at: u32::MAX, compared, picked, lazy: false }
    }

    #[test]
    fn shared_piece_flags_preserve_declared_bytes_modes_and_copies() {
        let a = shadow(0x7a10_0000);
        let b = shadow(0x7b10_0000);
        let mut ranges = vec![
            range(&a, 64, 80, false, true),
            range(&a, 4096, 4112, false, true),
            range(&a, 65536 + 128, 65536 + 144, false, true),
            range(&a, 3 * 65536 + 64, 3 * 65536 + 80, false, true),
            range(&b, 64, 80, false, true),
            range(&a, 64, 80, true, true),
            range(&a, 2 * 65536, 2 * 65536 + 16, false, false),
        ];
        let before: Vec<_> = ranges.iter().map(|r| (r.declared, r.span)).collect();
        let (runs, end) = compact_card_compares(&mut ranges, 17);
        assert_eq!(runs.len(), 4);
        assert_eq!(end, 22);
        assert_eq!(ranges[0].at, ranges[1].at);
        assert_eq!(ranges[2].at, ranges[0].at + 1);
        assert_ne!(ranges[4].at, ranges[0].at, "different copies keep separate flags");
        assert_ne!(ranges[5].at, ranges[0].at, "observations keep separate baseline semantics");
        assert_eq!(ranges[6].at, u32::MAX, "uncompared ranges still use unconditional readback");
        assert_eq!(ranges.iter().map(|r| (r.declared, r.span)).collect::<Vec<_>>(), before);
        assert!(!runs.iter().filter(|r| std::sync::Arc::ptr_eq(&r.shadow, &a) && !r.picked)
            .any(|r| r.span.first <= 2 && 2 < r.span.first + r.span.pieces), "no undeclared piece is added");
        assert_eq!(compact_card_compares(&mut [], 29).1, 29);
    }

    /// The relay updates a checksum's baseline as it compares. Two byte
    /// ranges in one piece must both see its first changed flag, rather than
    /// the second range comparing against the baseline just updated by the first.
    #[test]
    fn relay_compare_shares_changed_flags_and_updates_the_baseline_once() {
        let host = host().expect("real D3D12 device required");
        let work = host.make_card_work().unwrap();
        let (source, data) = host.upload_buffer(65536).unwrap();
        let hashes = host.uav_buffer(256).unwrap();
        let readback = host.read_back_buffer(256).unwrap();
        // SAFETY: upload buffer mapped for the test's lifetime.
        unsafe { std::ptr::write_bytes(data, 0, 65536); }
        let a = shadow(0x7c10_0000);
        let mut ranges = vec![range(&a, 64, 80, false, true), range(&a, 4096, 4112, false, true)];
        let (runs, end) = compact_card_compares(&mut ranges, 0);
        assert_eq!(end, 1);
        let execute = |mode: u32| {
            let list = host.new_list().unwrap();
            // SAFETY: live resources and an open list; the compiled root signature.
            unsafe {
                list.list.SetComputeRootSignature(&work.root);
                list.list.SetPipelineState(&work.pso);
                list.list.SetComputeRootShaderResourceView(1, source.GetGPUVirtualAddress());
                list.list.SetComputeRootUnorderedAccessView(2, hashes.GetGPUVirtualAddress());
                list.list.SetComputeRootUnorderedAccessView(3, work.differs.0.GetGPUVirtualAddress());
                if mode == 0 {
                    list.list.ResourceBarrier(&[
                        transition(&hashes, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
                        transition(&work.differs.0, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
                    ]);
                }
                list.list.ResourceBarrier(&[D3D12_RESOURCE_BARRIER {
                    Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                    Anonymous: D3D12_RESOURCE_BARRIER_0 { UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                        pResource: std::mem::ManuallyDrop::new(None),
                    }) }, ..Default::default()
                }]);
                for run in &runs { card_pass(&list.list, &run.span, 65536, run.at, mode); }
                list.list.ResourceBarrier(&[transition(&work.differs.0, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                list.list.CopyBufferRegion(&readback, 0, &work.differs.0, 0, 4);
                list.list.ResourceBarrier(&[transition(&work.differs.0, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);
                list.list.Close().unwrap();
            }
            host.execute_sync_internal(&list);
            let mut mapped = std::ptr::null_mut();
            // SAFETY: completed GPU readback.
            unsafe {
                readback.Map(0, Some(&D3D12_RANGE { Begin: 0, End: 4 }), Some(&mut mapped)).unwrap();
                let flag = mapped.cast::<u32>().read();
                readback.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));
                flag
            }
        };
        execute(0);
        // Both disjoint declared ranges are changed after the baseline ran.
        unsafe { data.add(68).write(0x5a); data.add(4100).write(0xa5); }
        assert!(torn::flagged(execute(2)));
        assert_eq!(ranges[0].at, ranges[1].at);
        assert!(!torn::flagged(execute(2)), "baseline was updated for the next submission");
        // Every byte of a piece participates, including a byte outside the
        // declared ranges. Readback bounds remain the original byte ranges.
        unsafe { data.add(60000).write(0x44); }
        assert!(torn::flagged(execute(2)));
        assert_eq!(ranges[0].declared, (64, 80));
        assert_eq!(ranges[1].declared, (4096, 4112));
        unsafe { assert!(host.device.GetDeviceRemovedReason().is_ok()); }
    }

    #[test]
    #[ignore = "GPU timing benchmark; run explicitly without the game"]
    fn checksum_coalescing_cost() {
        let host = host().expect("real D3D12 device required");
        let work = host.make_card_work().unwrap();
        const SIZE: u32 = 64 << 20;
        const DECLARATIONS: usize = 4096;
        let (upload, data) = host.upload_buffer(u64::from(SIZE)).unwrap();
        let source = host.uav_buffer(u64::from(SIZE)).unwrap();
        let hashes = host.uav_buffer(u64::from(SIZE / 65536) * 16).unwrap();
        let back = host.read_back_buffer(256).unwrap();
        let mut stamps: Option<ID3D12QueryHeap> = None;
        unsafe { host.device.CreateQueryHeap(&D3D12_QUERY_HEAP_DESC {
            Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: 2, ..Default::default()
        }, &mut stamps).unwrap(); }
        let stamps = stamps.unwrap();
        unsafe { std::ptr::write_bytes(data, 0x5a, SIZE as usize); }
        let fill = host.new_list().unwrap();
        unsafe {
            fill.list.ResourceBarrier(&[transition(&source, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST)]);
            fill.list.CopyBufferRegion(&source, 0, &upload, 0, u64::from(SIZE));
            fill.list.ResourceBarrier(&[transition(&source, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE)]);
            fill.list.Close().unwrap();
        }
        host.execute_sync_internal(&fill);
        let a = crate::shadow::Shadow::unbacked(0x7d10_0000, std::ptr::null_mut(), u64::from(SIZE), false);
        let mut ranges: Vec<_> = (0..DECLARATIONS).map(|i| {
            let from = i / 4 * 65536 + i % 4 * 256;
            range(&a, from, from + 16, false, true)
        }).collect();
        let original: Vec<_> = ranges.iter().enumerate().map(|(i, r)| CardCompareRun {
            shadow: a.clone(), span: r.span, at: i as u32, picked: false, lazy: false,
        }).collect();
        let (joined, _) = compact_card_compares(&mut ranges, 0);
        let frequency = unsafe { host.queue.GetTimestampFrequency() }.unwrap();
        let measure = |runs: &[CardCompareRun], initialize: bool| {
            let list = host.new_list().unwrap();
            unsafe {
                if initialize {
                    list.list.ResourceBarrier(&[
                        transition(&hashes, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
                        transition(&work.differs.0, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
                    ]);
                }
                list.list.SetComputeRootSignature(&work.root);
                list.list.SetPipelineState(&work.pso);
                list.list.SetComputeRootShaderResourceView(1, source.GetGPUVirtualAddress());
                list.list.SetComputeRootUnorderedAccessView(2, hashes.GetGPUVirtualAddress());
                list.list.SetComputeRootUnorderedAccessView(3, work.differs.0.GetGPUVirtualAddress());
                list.list.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0);
                for run in runs { card_pass(&list.list, &run.span, SIZE, run.at, 1); }
                list.list.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 1);
                list.list.ResolveQueryData(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, &back, 0);
                list.list.Close().unwrap();
            }
            host.execute_sync_internal(&list);
            let mut data = std::ptr::null_mut();
            unsafe {
                back.Map(0, Some(&D3D12_RANGE { Begin: 0, End: 16 }), Some(&mut data)).unwrap();
                let ticks = std::slice::from_raw_parts(data.cast::<u64>(), 2);
                let elapsed = ticks[1].saturating_sub(ticks[0]) as f64 * 1000.0 / frequency as f64;
                back.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));
                elapsed
            }
        };
        measure(&original, true);
        measure(&joined, false);
        let mut old = Vec::new();
        let mut new = Vec::new();
        for i in 0..9 {
            if i % 2 == 0 {
                old.push(measure(&original, false)); new.push(measure(&joined, false));
            } else {
                new.push(measure(&joined, false)); old.push(measure(&original, false));
            }
        }
        old.sort_by(f64::total_cmp); new.sort_by(f64::total_cmp);
        eprintln!("synthetic 64 MiB GPU checksum benchmark: {} -> {} dispatches, {:.4} -> {:.4} ms (median); this is not a full frame measurement",
            original.len(), joined.len(), old[4], new[4]);
        unsafe { assert!(host.device.GetDeviceRemovedReason().is_ok()); }
    }
}

impl CardPlan {
    /// [`lazy`] is told which of its pieces the compare found written.
    fn lazy_found(&self, differs: &[u32]) {
        for r in self.ranges.iter().filter(|r| r.lazy && r.compared) {
            lazy::found(&r.shadow, &r.span, |p| differs.get((r.at + p) as usize).is_some_and(|&d| torn::flagged(d)));
        }
    }

    /// `crate::picked` is told where what it looked at changed, by the
    /// compare's results.
    fn picked_found(&self, differs: &[u32]) {
        for r in self.ranges.iter().filter(|r| r.picked) {
            let changed = (0..r.span.pieces).find(|p| differs.get((r.at + p) as usize).is_some_and(|&d| torn::flagged(d)));
            if let Some(p) = changed {
                crate::picked::found(&r.shadow, r.shadow.card_piece(&r.span, p).0);
            }
        }
    }
}

/// What a submission does for copies in the card's memory.
struct CardPlan {
    ranges: Vec<CardRange>,
    /// The compare, run after the submission's lists.
    check: Option<ID3D12CommandList>,
    /// The copies whose card side was brought up to date, alive until the
    /// submission has run.
    _synced: Vec<std::sync::Arc<crate::shadow::Shadow>>,
    /// The lists of ours the plan recorded (whether the compare, the
    /// list), given back by `Host::card_done`.
    lists: Vec<(bool, Prelude)>,
    /// With [`relay`]: the number of the send to copies in the card's memory
    /// that the submission ran behind ([`QUEUE_ORDER`]).
    sent_as: u64,
    /// With [`upcheck`]: the look at what it sent up.
    looks: Option<upcheck::Looks>,
    /// With [`send`]: the memory its sends come from.
    sends: Option<send::Memory>,
    /// With [`upq`]: held through completion of the DIRECT commands consuming
    /// the copy-queue bounce buffer.
    upload_slot: Option<upq::Slot>,
    /// Ring allocation identifier released in [`Host::card_done`].
    ring_id: u64,
    /// With [`land_capture`]: its slots of the capture, and the run of the
    /// ring they are (given back by `Host::card_done`).
    capture: Option<(Capture, (u32, u32))>,
}

/// Output of [`Host::card_before`] handed to [`Host::submit`] so the upload
/// sync list is prepended into the submission's single `ExecuteCommandLists`
/// call and background upload copies (`VICTORY_SEND_BESIDE=1`) overlap `check`
/// recording, `make_waiting`, and `card_tables` sync.
struct CardBefore {
    plan: CardPlan,
    /// Upload/rehash list recorded before `check` and prepended at submit.
    sync_cmd: Option<ID3D12CommandList>,
    /// Held under [`relay`] until `sync_cmd` has been queued on `self.queue`.
    order: Option<std::sync::MutexGuard<'static, u64>>,
    /// In-flight upload staging (`VICTORY_SEND_BESIDE`), joined right before
    /// `ExecuteCommandLists` and moved into `plan.sends`.
    own: Option<send::Own>,
}

/// Sub-split nanoseconds inside `card_before` / `copies in the card's memory`:
/// `[0]` `card_dirty`, `[1]` `sync` record, `[2]` `check` record,
/// `[3]` `snapped` + `placed_copy` + `own.memory()` wait.
static CARD_SPLIT: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// One piece of submission-time work, in recorded order.
enum Step {
    /// A copy into title memory (destination, source, bytes): the title's
    /// buffer copies, which later refreshes must see.
    Copy(usize, usize, usize),
    /// A copy of title memory into the list's own upload memory, and how
    /// the card could bring the bytes instead.
    Fill(usize, usize, usize, Option<card_steps::FillTo>),
    /// Brings a range (address, bytes) of a buffer's host copy up to date:
    /// once per submission, whichever lists ask, until a `Copy` or `Run`
    /// intervenes.
    Refresh(std::sync::Arc<crate::shadow::Shadow>, usize, usize),
    /// Work that may write title memory.
    Run(Box<dyn Fn() + Send>),
    /// Work that writes host memory only, and the title memory it reads
    /// (from, to; empty for none).
    Host(Box<dyn Fn() + Send>, (usize, usize)),
    /// Shaders write a range (address, bytes) of a buffer's host copy.
    GpuWrite(std::sync::Arc<crate::shadow::Shadow>, usize, usize),
    /// Brings a texture's staging buffer up to date: once per submission,
    /// whichever lists sample it, until a `Copy` or `Run` intervenes.
    Texture(std::sync::Arc<crate::texture::Staging>),
    /// A sparse upload consumes the staging buffer's held-mip mask in the
    /// next step. Complete this refresh before that metadata is read.
    TextureReady(std::sync::Arc<crate::texture::Staging>),
    /// Reads a CPU-written linear movie plane into a per-list upload buffer.
    Plane((usize, usize), Box<dyn Fn() + Send>),
    /// A title buffer copy that the list does on the card ([`place`]): what
    /// is done on the CPU for it.
    Placed(place::Placed),
}

/// A pooled mapped buffer used by [`HostList::upload`].
struct ListUpload {
    buffer: ID3D12Resource,
    data: usize,
    size: u64,
    shared: bool,
}
// SAFETY: D3D12 resources are free-threaded; the persistent mapping is
// exclusively written by the owning list while checked out, and returned
// only when no other reference remains (`references(&u.buffer) == 1`).
unsafe impl Send for ListUpload {}

const LIST_UPLOAD_MAX_BUCKET: u64 = 16 << 20;
const LIST_UPLOAD_POOL_LIMIT: u64 = 64 << 20;
const LIST_UPLOAD_POOL_PRESSURED: u64 = 16 << 20;

/// What the pool of list upload buffers keeps while the PC's memory is
/// short: all of [`LIST_UPLOAD_POOL_LIMIT`] (`VICTORY_LIST_UPLOAD_FLOOR=0`:
/// 16 MB, as before).
fn list_upload_pool_pressured() -> u64 {
    static FLOOR: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *FLOOR.get_or_init(|| std::env::var_os("VICTORY_LIST_UPLOAD_FLOOR").is_none_or(|v| v != "0")) {
        LIST_UPLOAD_POOL_LIMIT
    } else {
        LIST_UPLOAD_POOL_PRESSURED
    }
}

/// List upload buffers made because the pool had none of the size, since
/// the last line that says so.
static LIST_UPLOADS_MADE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

static LIST_UPLOAD_POOL: Mutex<(Vec<ListUpload>, u64)> = Mutex::new((Vec::new(), 0));

fn take_list_upload(host: &Host, size: u64, shared: bool) -> Option<ListUpload> {
    let alloc_size = size.max(64 << 10).next_power_of_two();
    if alloc_size <= LIST_UPLOAD_MAX_BUCKET {
        let mut pool = LIST_UPLOAD_POOL.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = pool.0.iter().position(|u| u.shared == shared && u.size == alloc_size) {
            let item = pool.0.swap_remove(pos);
            pool.1 = pool.1.saturating_sub(item.size);
            return Some(item);
        }
    }
    let make_size = if alloc_size <= LIST_UPLOAD_MAX_BUCKET { alloc_size } else { size };
    LIST_UPLOADS_MADE.fetch_add(1, Ordering::Relaxed);
    let (buffer, data) = if shared { host.shared_buffer(make_size)? } else { host.upload_buffer(make_size)? };
    name(&buffer, || format!("list upload {make_size:#x}"));
    Some(ListUpload { buffer, data: data as usize, size: make_size, shared })
}

fn give_list_uploads(uploads: Vec<ListUpload>) {
    if uploads.is_empty() {
        return;
    }
    let limit = if crate::residency::pressured() {
        list_upload_pool_pressured()
    } else {
        LIST_UPLOAD_POOL_LIMIT
    };
    let mut dropped = Vec::new();
    {
        let mut pool = LIST_UPLOAD_POOL.lock().unwrap_or_else(|e| e.into_inner());
        for u in uploads {
            if u.size <= LIST_UPLOAD_MAX_BUCKET
                && references(&u.buffer) == 1
                && pool.1.saturating_add(u.size) <= limit
            {
                pool.1 += u.size;
                pool.0.push(u);
            } else {
                dropped.push(u);
            }
        }
    }
    // Drop any excess or externally referenced buffers outside the pool mutex.
    drop(dropped);
}

/// What a list does on the CPU when it is submitted: copies between host
/// memory regions (title buffers, upload buffers and buffer copies), and
/// the upload buffers its GPU commands read, kept until the list is reset.
#[derive(Default)]
struct Deferred {
    /// Destination, source, bytes.
    copies: Vec<Step>,
    /// Destination address ranges `[dst, dst + len)` of every `Step::Placed`
    /// recorded in `copies`, for O(1) overlap rejection in `forward_fill` and
    /// `placed_card_cbv`.
    placed_ranges: Vec<(usize, usize)>,
    uploads: Vec<ID3D12Resource>,
    /// Pooled per-copy upload buffers returned to [`LIST_UPLOAD_POOL`] when dropped.
    pooled_uploads: Vec<ListUpload>,
    /// Replaced or oversized `COMMON`-state scratch UAV buffers retired back to [`uav_pool`].
    retired_uavs: Vec<(ID3D12Resource, u64)>,
    /// Standalone upload footprints kept through this list's fence (movie planes).
    plane_uploads: Vec<(Chunk, u64)>,
    /// Title textures whose upload the list's prelude records if the check at
    /// submission finds it due (`crate::texture::prelude_uploads`).
    prelude_uploads: Vec<crate::texture::PreludeUpload>,
    /// The bytes of `uploads` (counted in [`ALIVE`] while they are held).
    upload_bytes: u64,
    /// Host objects the list's commands name (pipelines, root signatures,
    /// descriptor heaps): the title may release its objects before it
    /// submits the list.
    kept: Vec<windows::core::IUnknown>,
    /// Arbitrary Rust handles (e.g. DXR acceleration-structure leases, TLAS
    /// holds, and post-build buffers) kept alive until the list is reset.
    held: Vec<Box<dyn std::any::Any + Send>>,
    /// Deduplication keys for [`HostList::first_rt`] (e.g. `Arc<Holds>` pointers).
    rt_keys: std::collections::HashSet<usize, std::hash::BuildHasherDefault<AddressHash>>,
    /// The pipelines [`HostList::bind_pipeline`] kept, by address.
    bound: std::collections::HashSet<usize, std::hash::BuildHasherDefault<AddressHash>>,
    /// Per host copy, the index in `copies` of the latest mergeable
    /// `Step::Refresh` since the last title copy, `Step::GpuWrite` on that
    /// copy, or `take_coming` splice: widens the bounding span in-place
    /// instead of appending tens of thousands of duplicate `Step::Refresh`
    /// entries per frame.
    refresh_idx: ByCopy<usize>,
    /// Ranges declared written by shaders since the list last wrote title
    /// memory (host copy, address, bytes): declaring them again would
    /// change nothing.
    gpu_written: std::collections::HashSet<(usize, usize, usize), std::hash::BuildHasherDefault<AddressHash>>,
    /// Ranges declared written by shaders since the open batched clamp
    /// ([`HostList::batch_opened`]).
    batch_writes: Option<crate::indirect::batch::WriteLog>,
    /// Scratch memory [`HostList::fill_scratch`] fills since the list last
    /// wrote title memory (source, bytes): its host address.
    filled: std::collections::HashMap<(usize, usize), u64, std::hash::BuildHasherDefault<AddressHash>>,
    /// Deduplicated constant-buffer fills since the list last wrote title
    /// memory (`VICTORY_CBV_ONCE=1`, `(source, bytes) -> (buffer, gpu, dst_ptr, step_idx)`).
    constants: std::collections::HashMap<
        (usize, usize),
        (ID3D12Resource, u64, usize, usize),
        std::hash::BuildHasherDefault<AddressHash>,
    >,
    /// Textures whose contents the list brings up to date.
    textures: std::collections::HashSet<usize>,
    /// Bottom-of-pipe writes, done once the list has run: address, what,
    /// bytes.
    writes: Vec<(usize, crate::queue::Written, usize)>,
    /// Textures read back (texture to buffer copies), done once the list
    /// has run: the host buffer the list copies the texels into, the title
    /// memory they go to, the bytes of a row, the rows, the title's row
    /// pitch.
    backs: Vec<(ID3D12Resource, usize, crate::resource::ReadbackRows)>,
    /// Title textures of the kinds copied back ([`crate::texback`]) that
    /// the list's shaders write, copied when the list closes.
    back_wanted: Vec<crate::texback::Target>,
    /// Those copies, whose texels go to title memory once the list has run.
    texture_backs: Vec<crate::texback::Back>,
    /// Pooled shared-upload leases kept alive until the list is reset.
    shared_uploads: Vec<ReadbackLease<'static, Chunk>>,
    /// Whether the indirect-work budget is zeroed for this recording (a
    /// step on the CPU, or in the list for the card's copy).
    budget_zeroed: bool,
    /// Cached single-pass summary of `copies` built at [`HostList::close`] on
    /// `victory-thin` worker threads so `Host::submit`, `early_ask`, `card_steps`,
    /// `joinable`, and `place::submission_parts` never rescan `copies` on the
    /// submitting thread.
    front: Option<std::sync::Arc<ListFront>>,
    /// The indirect scratch buffer (`HostList::indirect_args`, by its
    /// interface pointer) that a clamp in this recording left readable as
    /// indirect arguments; 0 if none. It stays readable until the next
    /// clamp into it ([`HostList::indirect_state`]).
    indirect_readable: usize,
}

/// The most bytes of capacity one container of [`Deferred`] keeps across a
/// list's reset; one that grew past it is dropped and starts empty.
const KEEP_BYTES: usize = 256 << 10;

/// Empties a container for the next recording while keeping its allocated
/// capacity up to [`KEEP_BYTES`].
trait Reuse {
    fn reuse(&mut self);
}

impl<T> Reuse for Vec<T> {
    fn reuse(&mut self) {
        if self.capacity().saturating_mul(std::mem::size_of::<T>()) > KEEP_BYTES {
            *self = Vec::new();
        } else {
            self.clear();
        }
    }
}

impl<K, V, S: Default> Reuse for std::collections::HashMap<K, V, S> {
    fn reuse(&mut self) {
        if self.capacity().saturating_mul(std::mem::size_of::<(K, V)>()) > KEEP_BYTES {
            *self = Self::default();
        } else {
            self.clear();
        }
    }
}

impl<K, S: Default> Reuse for std::collections::HashSet<K, S> {
    fn reuse(&mut self) {
        if self.capacity().saturating_mul(std::mem::size_of::<K>()) > KEEP_BYTES {
            *self = Self::default();
        } else {
            self.clear();
        }
    }
}

impl Deferred {
    /// Holds `buffer` (`size` bytes of upload memory) until the list is
    /// reset.
    fn hold_upload(&mut self, buffer: ID3D12Resource, size: u64) {
        ALIVE[6].fetch_add(1, Ordering::Relaxed);
        ALIVE[7].fetch_add(size, Ordering::Relaxed);
        self.upload_bytes += size;
        self.uploads.push(buffer);
    }

    /// Holds a pooled upload buffer until the list is reset and returns it to
    /// [`LIST_UPLOAD_POOL`] on drop.
    fn hold_pooled_upload(&mut self, upload: ListUpload) {
        ALIVE[6].fetch_add(1, Ordering::Relaxed);
        ALIVE[7].fetch_add(upload.size, Ordering::Relaxed);
        self.upload_bytes += upload.size;
        self.pooled_uploads.push(upload);
    }

    /// The steps recorded last write title memory: what was brought up to
    /// date before them is not any more.
    fn title_written(&mut self) {
        self.refresh_idx.clear();
        self.gpu_written.clear();
        self.filled.clear();
        self.constants.clear();
    }

    /// Clears every field of `self` while preserving container capacity up to
    /// [`KEEP_BYTES`], returning `(texture_backs, shared_uploads)` so the caller
    /// can drop them only after `allocator.Reset()` + `list.Reset()`.
    ///
    /// Called completely outside `HostList::deferred`'s mutex so every COM
    /// `Release` and pool return runs unlocked.
    fn clear_and_take_drops(
        &mut self,
    ) -> (Vec<crate::texback::Back>, Vec<ReadbackLease<'static, Chunk>>) {
        let Deferred {
            copies,
            placed_ranges,
            uploads,
            pooled_uploads,
            retired_uavs,
            plane_uploads,
            prelude_uploads,
            upload_bytes,
            kept,
            held,
            rt_keys,
            bound,
            refresh_idx,
            gpu_written,
            batch_writes,
            filled,
            constants,
            textures,
            writes,
            backs,
            back_wanted,
            texture_backs,
            shared_uploads,
            budget_zeroed,
            front,
            indirect_readable,
        } = self;

        let count = uploads.len() + pooled_uploads.len();
        let bytes = std::mem::take(upload_bytes);
        if count != 0 {
            ALIVE[6].fetch_sub(count as u64, Ordering::Relaxed);
        }
        if bytes != 0 {
            ALIVE[7].fetch_sub(bytes, Ordering::Relaxed);
        }

        // Take readback/shared-upload leases out so they drop only AFTER the
        // native command allocator/list reset has discarded old commands.
        let taken_texture_backs = std::mem::take(texture_backs);
        let taken_shared_uploads = std::mem::take(shared_uploads);

        // Clear `copies` FIRST so `Step::Fill(_, _, _, Some(FillTo::Buffer(..)))`
        // drops local clones before `give_list_uploads` checks `references == 1`.
        copies.reuse();
        placed_ranges.reuse();
        give_chunks(plane_uploads);
        if !pooled_uploads.is_empty() {
            give_list_uploads(std::mem::take(pooled_uploads));
        }
        if !retired_uavs.is_empty() {
            uav_pool::retire_uavs(std::mem::take(retired_uavs));
        }
        uploads.reuse();
        prelude_uploads.reuse();
        kept.reuse();
        held.reuse();
        rt_keys.reuse();
        bound.reuse();
        refresh_idx.reuse();
        gpu_written.reuse();
        *batch_writes = None;
        filled.reuse();
        constants.reuse();
        textures.reuse();
        writes.reuse();
        backs.reuse();
        back_wanted.reuse();
        *budget_zeroed = false;
        *front = None;
        *indirect_readable = 0;

        (taken_texture_backs, taken_shared_uploads)
    }
}

impl Drop for Deferred {
    fn drop(&mut self) {
        // Drop `copies` first so `Step::Fill(_, _, _, Some(FillTo::Buffer(..)))`
        // releases its local clones before `give_list_uploads` checks `references == 1`.
        self.copies.clear();
        let count = self.uploads.len() + self.pooled_uploads.len();
        give_chunks(&mut self.plane_uploads);
        if !self.pooled_uploads.is_empty() {
            give_list_uploads(std::mem::take(&mut self.pooled_uploads));
        }
        if !self.retired_uavs.is_empty() {
            uav_pool::retire_uavs(std::mem::take(&mut self.retired_uavs));
        }
        if count != 0 {
            ALIVE[6].fetch_sub(count as u64, Ordering::Relaxed);
        }
        if self.upload_bytes != 0 {
            ALIVE[7].fetch_sub(self.upload_bytes, Ordering::Relaxed);
        }
    }
}

/// Whether a queue's submissions go to the card without a wait for each
/// (`VICTORY_LATE_WAIT=1`; off by default, and off in the timing run, which
/// waits for every list on its own).
///
/// Every submission was prepared, sent, waited for and copied back before
/// the next one was looked at, so the card stood idle while we prepared
/// and we stood idle while it ran: in run 86 a frame of 446 ms is 134 ms of
/// preparing, 194 ms of waiting and 78 ms of copying back, one after the
/// other, on the one thread that submits.
///
/// With the switch a queue's submission is sent and joins a line of
/// "flights" ([`Flight`]); the thread goes on to the next one while the
/// card runs. The flights are settled together ([`Host::settle`]: one wait
/// for the card, what their shaders wrote copied back once per byte, then
/// their bottom-of-pipe writes and the fence signals behind them, in
/// order) at the next point where the title, or our own preparing, can
/// observe what they do. Those points, exactly:
///
/// 1. a synchronous submission of ours ([`Host::execute`]): a present, a
///    read-back or map of a texture, a clear or upload run at once;
/// 2. the next submission reads title memory that a flight's shaders may
///    write: a title buffer copy, a fill of upload memory, a texture's
///    memory, any step that runs code of ours on title memory
///    ([`late_blocked`]);
/// 3. the next submission refreshes a range of a host copy that a flight's
///    shaders may write, and the title wrote a page of it since it was last
///    copied ([`stale_under_flights`]): the refresh leaves such a range
///    alone until the flight's writes are back, as it always did within a
///    submission;
/// 4. a queue stands at a wait for a memory value that no flight's
///    bottom-of-pipe write is known to satisfy, at an address a flight may
///    write ([`late_met`]);
/// 5. the title blocks on a fence without an event;
/// 6. the card has run every flight (a thread of ours waits for that:
///    [`late_helper`]), or the flights hold [`late_most`] host lists.
///
/// What the title is told (bottom-of-pipe writes, fence values) is told
/// when the card has really run the work, later than before and never
/// earlier; a fence signalled on a queue while flights are in the air is
/// set behind them. A wait for a memory value that a flight's
/// bottom-of-pipe write satisfies counts as met: the waiting part goes to
/// the card behind that flight, which is the order the wait asks for.
///
/// What it assumes beyond today: memory the title rewrites between two of
/// its submissions, without waiting for the first, may be seen by the
/// first's shaders (as on the console, where the card reads title memory
/// when it runs, not when the list is submitted).
pub(crate) fn late() -> bool {
    late_stage() > 0
}

/// `VICTORY_LATE_WAIT`: 0 (off), 1, or 2 ([`late_exact`]).
fn late_stage() -> u8 {
    static STAGE: OnceLock<u8> = OnceLock::new();
    *STAGE.get_or_init(|| {
        if std::env::var_os("VICTORY_GPU_TIMING").is_some() {
            return 0;
        }
        match std::env::var("VICTORY_LATE_WAIT").as_deref() {
            Ok("1") => 1,
            Ok("2") => 2,
            Ok("3") => 3,
            // The relay alone: on top of stage 3.
            Err(_) if crate::shadow::relay() => 3,
            _ => 0,
        }
    })
}

/// Stage 2 of [`late`] (`VICTORY_LATE_WAIT=2`): point 3 of its list is no
/// longer a point. Where the title wrote a page that lies in a range a
/// flight's shaders may write, the bytes the title changed are found (the
/// page as it is now against what the copy held when the flight was
/// prepared) and put into the copy, and only those: what the flight's
/// shaders write beside them stays (`Shadow::merge_under_writes`). The
/// flights are settled for it only where that cannot be done: memory that
/// is not write-watched, or a copy in the card's memory with more changed
/// runs than a submission should send up one by one.
///
/// In run 92 (stage 1) this point settled the flights five times a frame
/// of twelve, each time with the card's work still to wait for: 172 ms a
/// frame of waiting were left of 200.
///
/// What differs from settling first: a byte both the title and a flight's
/// shader wrote is the title's if the shader wrote it first, the shader's
/// if it wrote it afterwards; settled first it was always the shader's.
/// The title writing a byte a shader of its own is writing is a race on
/// the console too.
fn late_exact() -> bool {
    late_stage() > 1
}

/// Stage 3 of [`late`] (`VICTORY_LATE_WAIT=3`: stage 2, and the present is
/// no longer a point where flights are settled). The copy to the back
/// buffer is sent as a flight of its own (`Host::execute_own`, a list of
/// its own for each present in the air) and the swap chain is told to
/// present behind it; the queue's call returns, and the card finishes the
/// frame while the title records the next one. What the title is told
/// about the frame (bottom-of-pipe writes, fences) is told when the card
/// has run it, by the settling thread.
///
/// What is left out with it: the look whether the presented frame is black
/// (diagnostics; it reads the frame back at once). A frame that is saved
/// or listed is presented the old way. Once every second and a half a
/// submission settles the flights all the same, for the sweep that lets
/// idle host objects go (it needs nothing in the air).
pub(crate) fn late_free_present() -> bool {
    late_stage() > 2
}

/// The relay's first stage (`VICTORY_RELAY=1`; off by default; it turns
/// [`late`] on at stage 3 unless `VICTORY_LATE_WAIT` says another stage,
/// and is off with it, in the timing run and with kept snapshots).
///
/// With [`late`] alone every settle does three things on the thread that
/// holds the submission lock: it waits for everything in the air, copies
/// back with the card standing, and only then goes on preparing. The frame
/// stays a relay: the card works about 242 ms of it and one thread
/// prepares, waits and copies back for about 220.
///
/// With the switch a thread of its own ([`relay_worker`]) lands flights as
/// soon as the card has run them, in the order they were sent and without
/// the submission lock: it fetches and merges what their shaders wrote to
/// copies in the card's memory, compares and merges the other copies,
/// frees the flights' ranges, and then does their read-backs, their
/// bottom-of-pipe writes and the fence signals behind them, in the line's
/// order. The submitting thread meanwhile prepares and sends the next
/// submissions. [`Host::settle`] no longer settles anything: it waits until
/// that thread has landed everything in the air, at the same points as
/// before (the list in [`late`]), so whoever can observe title memory, a
/// fence or a present still does so only after the flights before it are
/// merged.
///
/// What makes that safe is in `crate::shadow::relay` (ranges counted per
/// flight; a merge that never stores into memory the card may be writing;
/// sends to card copies numbered) and here: flights land in the order of
/// [`LINE`] by one thread, so a later flight's results never reach title
/// memory before an earlier flight's; the compare on the card stores the
/// hash it made, so each flight's compare flags exactly what changed since
/// the compare before it, however late the pieces are fetched; the fetch
/// goes to the queue under [`QUEUE_ORDER`], which says which sends of
/// title bytes the card had received when it ran.
pub(crate) fn relay() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        if late_stage() == 0 || !crate::shadow::relay() {
            return false;
        }
        // RDNA 2 cards lose the device with the relay; RDNA 3/4 run cleanly.
        let explicit = std::env::var_os("VICTORY_RELAY").is_some();
        if !explicit && old_amd() {
            tracing::warn!(
                "relay off by default on AMD cards of RDNA 2 and older (set VICTORY_RELAY=2 to override)"
            );
            return false;
        }
        true
    })
}

/// The relay's second stage (`VICTORY_RELAY=2`): a submission that reads
/// title memory a flight's shaders may write (a title buffer copy, a fill
/// of upload memory, a texture) waits only until the flights that declared
/// that memory have landed, not for everything in the air; and at
/// [`late_most`] lists in the air it waits until there are fewer. At `1`
/// both wait for everything.
fn relay_exact() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    // Stage 2 unless `VICTORY_RELAY=1` asks for the first one (the default
    // since the walls of the first room were found drawn in every run with
    // this set and in fewer than half without it).
    *ON.get_or_init(|| relay() && std::env::var_os("VICTORY_RELAY").is_none_or(|v| v == "2"))
}

/// Whether the pieces the relay fetches from the card's memory come over the
/// card's copy queue (`VICTORY_RELAY_COPY=1`) and not over the queue that
/// draws.
///
/// On the drawing queue a fetch runs behind whatever was sent meanwhile,
/// and with the relay that is most of a frame: the thread that lands flights
/// stood 48 ms of a 120 ms frame waiting for seven fetches of 94 MB in all,
/// a few milliseconds of copying, and everything that waits for a landing
/// (the title's fences, reads of memory flights may write) waited with it.
///
/// What changes: the fetch runs when its flights are done and beside later
/// submissions, so of the sends of title bytes it is only known to have run
/// behind those its own flights ran behind (`CardPlan::sent_as`). Bytes sent
/// later are left out of the merge (`Shadow::card_merge_relay`): they are
/// the title's, newer than what the flights wrote. A later flight's bytes
/// may be in what is fetched, as before.
fn relay_copy() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_RELAY_COPY").is_some_and(|v| v == "1"))
}

/// Told when something joins [`LINE`], for the thread that lands flights
/// ([`relay`]); [`LINE_MOVED`] stays the word for the thread that looks at
/// what queues hold.
static RELAY_MOVED: std::sync::Condvar = std::sync::Condvar::new();

/// Told when flights have landed ([`relay`]): who waits for that looks
/// again.
static LINE_LANDED: std::sync::Condvar = std::sync::Condvar::new();

/// With [`relay`], the order of what we put on the queue: the number of
/// sends of changed ranges to copies in the card's memory so far
/// (`Host::card_before`). Held from the taking of the ranges until their
/// list is on the queue, and while a fetch of pieces goes to the queue: a
/// fetch sent with the count at N ran behind sends 1..N and ahead of every
/// later one.
static QUEUE_ORDER: Mutex<u64> = Mutex::new(0);

/// Since the last frame-rate line, of the thread that lands flights
/// ([`relay`]): landings, flights landed, microseconds it waited for the
/// card with nothing to land, microseconds it waited for fetches of card
/// copies' pieces, microseconds of landing in all.
static RELAY_STATS: [std::sync::atomic::AtomicU64; 5] = [const { std::sync::atomic::AtomicU64::new(0) }; 5];

/// Of the line's things in order (a flight: the value signalled on the
/// host's fence behind it; a write or a signal behind a flight: `None`):
/// how many, from the front, can be landed when the card has reached
/// `completed`: everything ahead of the first flight it has not run. A
/// later flight never lands before an earlier one, and what follows a
/// flight (its bottom-of-pipe writes, signals) never before the flight.
fn landable(line: &[Option<u64>], completed: u64) -> usize {
    line.iter().position(|f| f.is_some_and(|f| f > completed)).unwrap_or(line.len())
}

/// For one plan of copies in the card's memory, with [`relay`]: `flags`
/// holds, for every piece of every range of the plan, the copy, the
/// piece's number in the copy and whether the compare flagged it there (or
/// did not run). The pieces to fetch, under whichever range, in order: all
/// of them flagged under any. Two ranges of a plan may hold parts of the same
/// 64 KiB piece; the compare hashes the whole piece for each and stores
/// the hash, so the second of them may find it stored already and not
/// flag it.
fn flagged_pieces(flags: &[(usize, u32, bool)]) -> Vec<(usize, u32)> {
    let mut pieces: Vec<(usize, u32)> = flags.iter().filter(|f| f.2).map(|f| (f.0, f.1)).collect();
    pieces.sort_unstable();
    pieces.dedup();
    pieces
}

#[cfg(test)]
mod relay_tests {
    use super::{flagged_pieces, landable};

    /// Two flights and what follows each: nothing of the second lands
    /// before the card has run it, and nothing behind a flight lands
    /// before the flight.
    #[test]
    fn flights_land_in_the_order_they_were_sent() {
        // Flight (fence 5), its write, a signal, flight (fence 6), its write.
        let line = [Some(5), None, None, Some(6), None];
        assert_eq!(landable(&line, 4), 0);
        assert_eq!(landable(&line, 5), 3);
        assert_eq!(landable(&line, 6), 5);
        assert_eq!(landable(&line, u64::MAX), 5);
        // Signals with no flight ahead land at once; behind one they wait.
        assert_eq!(landable(&[None, None], 0), 2);
        assert_eq!(landable(&[None, Some(9), None], 8), 1);
        assert_eq!(landable(&[], 3), 0);
        // After the first three landed, the rest when its turn comes.
        assert_eq!(landable(&line[3..], 5), 0);
        assert_eq!(landable(&line[3..], 6), 2);
    }

    /// A piece flagged under one range of a plan is fetched under every
    /// range that holds a part of it; pieces of other copies are not.
    #[test]
    fn a_piece_flagged_under_one_range_is_fetched_under_all() {
        let (a, b) = (0x1000usize, 0x2000usize);
        // Copy a: piece 3 under two ranges, flagged under the first only;
        // piece 4 not flagged; copy b: piece 3 not flagged, piece 9 flagged.
        let flags = [(a, 3, true), (a, 4, false), (a, 3, false), (b, 3, false), (b, 9, true)];
        let fetch = flagged_pieces(&flags);
        assert!(fetch.contains(&(a, 3)));
        assert!(!fetch.contains(&(a, 4)));
        assert!(!fetch.contains(&(b, 3)));
        assert!(fetch.contains(&(b, 9)));
        assert_eq!(fetch.len(), 2);
    }
}

/// The most host lists in the air before the flights are settled
/// (`VICTORY_LATE_WAIT_LISTS`, 256; `=128` is the value before: with the
/// relay it stopped the submitting thread twice a frame for 92-103 ms in
/// all while the card stood idle 64-113 ms a frame, runs 158, 159 and 162;
/// 32 settled the flights three times a
/// frame in run 92 and 64 still 1.3-1.7 times in run 99, with 12,919 tables
/// asked and none refused; watch "tables asked, N refused"): their dynamic
/// descriptor slots, upload
/// memory and scratch chunks are held until then, and a frame's lists held
/// all at once ran the slots out before (run 45).
fn late_most() -> usize {
    static MOST: OnceLock<usize> = OnceLock::new();
    *MOST.get_or_init(|| {
        std::env::var("VICTORY_LATE_WAIT_LISTS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(256).max(1)
    })
}

/// Whether a submission with bottom-of-pipe writes may fly
/// (`VICTORY_LATE_WAIT_WRITES=0`: it is settled as soon as it is sent, so
/// the title is told at once, as before; for telling a title that polls
/// such a value from one that does not).
fn late_writes() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LATE_WAIT_WRITES").is_none_or(|v| v != "0"))
}

/// Per host copy, the ranges a submission's shaders may write, as declared
/// (address, end).
type Declared = (std::sync::Arc<crate::shadow::Shadow>, Vec<(usize, usize)>);

/// What a list leaves out when it closes (`VICTORY_CLOSE_LEAN`):
/// `0` (unset): nothing; `1` (`notes`): skips clamp-notes GPU copy + barriers;
/// `2` (any other non-zero): also skips end-of-list transitions of the list's
/// private indirect scratch buffers back to `COMMON` (D3D12 decays buffers to
/// `COMMON` automatically after `ExecuteCommandLists`).
fn close_lean() -> u8 {
    static LEAN: OnceLock<u8> = OnceLock::new();
    *LEAN.get_or_init(|| match std::env::var("VICTORY_CLOSE_LEAN").as_deref() {
        Err(_) | Ok("0") => 0,
        Ok("notes") | Ok("1") => 1,
        Ok(_) => 2,
    })
}

/// Whether the descriptor slots a published submission's steps on the card fill
/// ([`card_steps::Slots`]) are written by [`sender`] off the preparing lane
/// (`VICTORY_OFF_LINE=1`, requires [`split_send`]).
pub(crate) fn off_line() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_OFF_LINE").is_some_and(|v| v == "1")) && split_send()
}

/// Whether preparing and sending a submission are pipelined across two threads
/// (`VICTORY_SPLIT_SEND=1` or `VICTORY_SUBMIT_SPLIT=1`): the preparing lane
/// prepares submission N+1 while [`sender`] records `sync`/`check`, waits for
/// heaps' records, writes deferred card-steps slots, syncs card metadata tables,
/// and executes submission N on the direct queue.
fn split_send() -> bool {
    static ASKED: OnceLock<bool> = OnceLock::new();
    let asked = *ASKED.get_or_init(|| {
        std::env::var_os("VICTORY_SPLIT_SEND").is_some_and(|v| v == "1")
            || std::env::var_os("VICTORY_SUBMIT_SPLIT").is_some_and(|v| v == "1")
    });
    asked
        && relay_exact()
        && relay_copy()
        && send::own()
        && host_made().is_some_and(|host| host.relay_copying().is_some())
}

/// Declared card ranges passed from [`Host::card_take`] to [`Host::card_record`]:
/// when no picked writes need merging, borrows directly from the caller's slice so
/// each submission avoids cloning every `(Arc<Shadow>, Vec<(usize, usize)>)`.
enum CardDeclared<'a> {
    Borrowed(&'a [Declared]),
    Owned(Vec<Declared>),
}

impl CardDeclared<'_> {
    fn is_empty(&self) -> bool {
        match self {
            Self::Borrowed(slice) => !slice.iter().any(|(shadow, _)| shadow.carded()),
            Self::Owned(vec) => vec.is_empty(),
        }
    }

    fn iter(&self) -> impl Iterator<Item = &Declared> {
        let (slice, filter_carded) = match self {
            Self::Borrowed(slice) => (*slice, true),
            Self::Owned(vec) => (vec.as_slice(), false),
        };
        slice.iter().filter(move |(shadow, _)| !filter_carded || shadow.carded())
    }

    fn contains_shadow(&self, target: &std::sync::Arc<crate::shadow::Shadow>) -> bool {
        self.iter().any(|(s, _)| std::sync::Arc::ptr_eq(s, target))
    }
}

/// Look-only picked ranges passed from [`Host::card_take`] to [`Host::card_record`].
enum CardLooked<'a> {
    Borrowed(&'a [crate::picked::Range]),
    Owned(Vec<crate::picked::Range>),
}

impl CardLooked<'_> {
    fn is_empty(&self, declared: &CardDeclared<'_>) -> bool {
        match self {
            Self::Borrowed(slice) => !slice.iter().any(|l| !declared.contains_shadow(&l.0)),
            Self::Owned(vec) => vec.is_empty(),
        }
    }

    fn iter<'b>(&'b self, declared: &'b CardDeclared<'_>) -> impl Iterator<Item = &'b crate::picked::Range> + 'b {
        let (slice, filter_declared) = match self {
            Self::Borrowed(slice) => (*slice, true),
            Self::Owned(vec) => (vec.as_slice(), false),
        };
        slice.iter().filter(move |l| !filter_declared || !declared.contains_shadow(&l.0))
    }
}

/// What [`Host::card_take`] snapshots under the submission lock for
/// [`Host::card_record`] to record.
struct CardTake<'a> {
    declared: CardDeclared<'a>,
    looked: CardLooked<'a>,
    sent_as: u64,
    dirty: Vec<(std::sync::Arc<crate::shadow::Shadow>, Vec<(usize, usize)>)>,
    whole: Vec<std::sync::Arc<crate::shadow::Shadow>>,
    own: Option<send::Own>,
}

/// Returns sorted, coalesced ranges for `ranges`: borrows `ranges` directly
/// with zero heap allocations when already sorted and strictly disjoint, and
/// otherwise sorts and coalesces in place inside `scratch`.
fn normalized_ranges<'a>(
    ranges: &'a [(usize, usize)],
    scratch: &'a mut Vec<(usize, usize)>,
) -> &'a [(usize, usize)] {
    if ranges.windows(2).all(|w| w[0] <= w[1] && w[0].1 < w[1].0) {
        return ranges;
    }
    scratch.clear();
    scratch.extend_from_slice(ranges);
    scratch.sort_unstable();
    let mut write = 0usize;
    for read in 0..scratch.len() {
        let (from, to) = scratch[read];
        if write > 0 && from <= scratch[write - 1].1 {
            scratch[write - 1].1 = scratch[write - 1].1.max(to);
        } else {
            scratch[write] = (from, to);
            write += 1;
        }
    }
    scratch.truncate(write);
    scratch.as_slice()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct CardBatchKey {
    buf_gpu: u64,
    before_gpu: u64,
    skew: u32,
    size: u32,
    mode: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CardBatchGroup {
    key: CardBatchKey,
    pieces: u64,
    count: usize,
    head: u32,
    tail: u32,
}

#[derive(Clone, Copy, Debug)]
struct CardBatchNode {
    idx: usize,
    next: u32,
}

const CARD_BATCH_NO_NEXT: u32 = u32::MAX;
const CARD_BATCH_LINEAR_LIMIT: usize = 8;
const CARD_RECORD_SCRATCH_CAP: usize = 4096;

/// Groups compare-list range indices by [`CardBatchKey`] in O(N) amortized
/// time without per-group `Vec` allocations, preserving first-seen group order
/// and insertion order within each group.
#[derive(Default)]
struct CardBatcher {
    groups: Vec<CardBatchGroup>,
    nodes: Vec<CardBatchNode>,
    index: std::collections::HashMap<CardBatchKey, usize, std::hash::BuildHasherDefault<AddressHash>>,
}

impl CardBatcher {
    fn clear(&mut self) {
        self.groups.clear();
        self.nodes.clear();
        if !self.index.is_empty() {
            self.index.clear();
        }
    }

    fn shrink_if_oversized(&mut self) {
        if self.groups.capacity() > CARD_RECORD_SCRATCH_CAP {
            self.groups = Vec::new();
        }
        if self.nodes.capacity() > CARD_RECORD_SCRATCH_CAP {
            self.nodes = Vec::new();
        }
        if self.index.capacity() > CARD_RECORD_SCRATCH_CAP {
            self.index = Default::default();
        }
    }

    fn push(&mut self, key: CardBatchKey, idx: usize, pieces: u64) {
        debug_assert!(self.nodes.len() < CARD_BATCH_NO_NEXT as usize);
        let node_idx = self.nodes.len() as u32;
        self.nodes.push(CardBatchNode { idx, next: CARD_BATCH_NO_NEXT });
        if let Some(last) = self.groups.last_mut()
            && last.key == key
        {
            self.nodes[last.tail as usize].next = node_idx;
            last.tail = node_idx;
            last.pieces += pieces;
            last.count += 1;
            return;
        }
        let existing = if !self.index.is_empty() {
            self.index.get(&key).copied()
        } else {
            self.groups.iter().position(|g| g.key == key)
        };
        if let Some(g) = existing {
            let group = &mut self.groups[g];
            self.nodes[group.tail as usize].next = node_idx;
            group.tail = node_idx;
            group.pieces += pieces;
            group.count += 1;
        } else {
            let g = self.groups.len();
            self.groups.push(CardBatchGroup {
                key,
                pieces,
                count: 1,
                head: node_idx,
                tail: node_idx,
            });
            if !self.index.is_empty() {
                self.index.insert(key, g);
            } else if self.groups.len() > CARD_BATCH_LINEAR_LIMIT {
                self.index.reserve(self.groups.len() * 2);
                for (gi, grp) in self.groups.iter().enumerate() {
                    self.index.insert(grp.key, gi);
                }
            }
        }
    }

    fn groups(&self) -> &[CardBatchGroup] {
        &self.groups
    }

    fn iter_group(&self, group: &CardBatchGroup) -> impl Iterator<Item = usize> + '_ {
        let mut cursor = group.head;
        std::iter::from_fn(move || {
            if cursor == CARD_BATCH_NO_NEXT {
                return None;
            }
            let node = self.nodes[cursor as usize];
            cursor = node.next;
            Some(node.idx)
        })
    }
}

#[derive(Default)]
struct CardRecordScratch {
    ranges: Vec<(usize, usize)>,
    batcher: CardBatcher,
}

impl CardRecordScratch {
    fn reset(&mut self) {
        self.ranges.clear();
        self.batcher.clear();
        if self.ranges.capacity() > CARD_RECORD_SCRATCH_CAP {
            self.ranges = Vec::new();
        }
        self.batcher.shrink_if_oversized();
    }
}

thread_local! {
    static CARD_RECORD_SCRATCH: std::cell::Cell<Option<CardRecordScratch>> = const { std::cell::Cell::new(None) };
}

struct CardRecordScratchGuard(CardRecordScratch);

impl CardRecordScratchGuard {
    fn take() -> Self {
        let mut s = CARD_RECORD_SCRATCH.with(|c| c.take()).unwrap_or_default();
        s.ranges.clear();
        s.batcher.clear();
        Self(s)
    }
}

impl Drop for CardRecordScratchGuard {
    fn drop(&mut self) {
        self.0.reset();
        CARD_RECORD_SCRATCH.with(|c| c.set(Some(std::mem::take(&mut self.0))));
    }
}

/// Published submission payload handed from the preparing lane to [`sender`].
struct Handoff {
    number: u64,
    fence: u64,
    lists: Vec<Option<ID3D12CommandList>>,
    /// State/upload preludes and deferred `card_steps` copy lists planned on
    /// `victory-submit` and recorded on [`sender`] into one shared allocator
    /// (`(slot_idx, work)`).
    preludes: Vec<(usize, SendWork)>,
    firsts: Vec<usize>,
    parts: Vec<usize>,
    take: Option<CardTake<'static>>,
    flown: bool,
    heaps: crate::descriptor::SyncedHeaps,
    heaps_on: bool,
    slots: Option<card_steps::Slots>,
}

/// Since the last frame-rate line: submissions sent by [`sender`], microseconds
/// it worked, microseconds waiting for compare ring room, microseconds the
/// preparing lane waited in [`wait_sent`].
static SEND_STATS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Published submissions queued for [`sender`]: `(queue, published_count, sent_count)`.
static SENDS: Mutex<(std::collections::VecDeque<Box<Handoff>>, u64, u64)> =
    Mutex::new((std::collections::VecDeque::new(), 0, 0));
static SENDS_MOVED: std::sync::Condvar = std::sync::Condvar::new();
static SENDER_STARTED: AtomicBool = AtomicBool::new(false);

/// Publishes `handoff` for [`sender`] to execute in submission order.
fn publish(handoff: Box<Handoff>) {
    static SENDER: OnceLock<()> = OnceLock::new();
    SENDER.get_or_init(|| {
        SENDER_STARTED.store(true, Ordering::Release);
        if let Err(e) = std::thread::Builder::new().name("victory-send".into()).spawn(sender) {
            fail(format_args!("no thread to send prepared submissions (VICTORY_SPLIT_SEND): {e}"));
        }
        tracing::info!(
            off_line = off_line(),
            "submissions are sent by a thread of their own, the next one prepared meanwhile (VICTORY_SPLIT_SEND)"
        );
    });
    let mut sends = SENDS.lock().unwrap_or_else(|e| e.into_inner());
    sends.0.push_back(handoff);
    sends.1 += 1;
    SENDS_MOVED.notify_all();
}

/// Blocks until every submission published to [`sender`] has been submitted and
/// signalled on the direct queue. Zero-cost atomic fast path when unused.
pub(super) fn wait_sent() {
    // A present out on its own thread goes first (`VICTORY_PRESENT_ASIDE`).
    present_aside::wait();
    if !SENDER_STARTED.load(Ordering::Acquire) {
        return;
    }
    let mut sends = SENDS.lock().unwrap_or_else(|e| e.into_inner());
    if sends.1 == sends.2 {
        return;
    }
    let waiting = std::time::Instant::now();
    let _waiting = crate::timeline::span("waiting for published submissions to be sent");
    while sends.1 != sends.2 {
        sends = SENDS_MOVED.wait(sends).unwrap_or_else(|e| e.into_inner());
    }
    SEND_STATS[3].fetch_add(waiting.elapsed().as_micros() as u64, Ordering::Relaxed);
}

/// Worker thread that records card sync/compare passes and executes published
/// submissions in strict order ([`split_send`]).
fn sender() {
    use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL};
    // SAFETY: raises only this helper thread's priority.
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) };
    crate::cores::keep_on_fast_cores("victory-send");
    crate::queue::no_drain_here();
    let Some(host) = host() else {
        return;
    };
    let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        loop {
            let handoff = {
                let mut sends = SENDS.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if let Some(handoff) = sends.0.pop_front() {
                        break handoff;
                    }
                    sends = SENDS_MOVED.wait(sends).unwrap_or_else(|e| e.into_inner());
                }
            };
            // Behind a present out on its own thread (`VICTORY_PRESENT_ASIDE`).
            present_aside::wait();
            host.send_published(*handoff);
            SENDS.lock().unwrap_or_else(|e| e.into_inner()).2 += 1;
            SENDS_MOVED.notify_all();
        }
    }));
    if ended.is_err() {
        fail(format_args!("the thread that sends prepared submissions panicked (VICTORY_SPLIT_SEND)"));
    }
}

/// What [`Host::submit`] hands back for a submission it sent and did not
/// wait for.
struct Sent {
    /// Its number among the submissions started.
    number: u64,
    card: Option<CardPlan>,
    back: Vec<Declared>,
    /// What was taken off it to be done on the card.
    own: Option<card_steps::Taken>,
    /// Title-memory ranges written when its shader textures are copied back.
    texture_back_ranges: Vec<(usize, usize)>,
    /// Its bottom-of-pipe writes.
    writes: Vec<(usize, crate::queue::Written, usize)>,
    /// Published payload for [`sender`] when [`split_send`] is active.
    handoff: Option<Box<Handoff>>,
}

/// A submission on the card that has not been waited for ([`late`]): its
/// host lists, taken from the title's (which it may reset meanwhile), and
/// what is to be done once it has run.
struct Flight {
    number: u64,
    /// The value signalled on the host's fence behind it.
    fence: u64,
    lists: Vec<crate::list::Detached>,
    order: Vec<usize>,
    card: Option<CardPlan>,
    back: Vec<Declared>,
    /// The list of ours that ran ahead of them ([`card_steps`]).
    own: Option<card_steps::Taken>,
    texture_back_ranges: Vec<(usize, usize)>,
}

/// One thing in the line of what waits for the card, in order.
enum Late {
    Run(Flight),
    /// A bottom-of-pipe write of the flight before it: address, what, bytes.
    Write(usize, crate::queue::Written, usize),
    /// A fence (its address) signalled behind the flights before it.
    Signal(crate::fence::FenceRef, u64),
}

struct Line {
    line: Vec<Late>,
    /// The title memory the flights' shaders and texture readbacks may write
    /// (address, end), in order and joined.
    written: Vec<(usize, usize)>,
    /// `written`, with big card copies' parts only where written lately
    /// ([`lazy::narrow`]; empty when that is off): what steps wait for.
    narrow: Vec<(usize, usize)>,
    /// Host lists in the flights.
    lists: usize,
    /// The value signalled on the host's fence behind the last flight.
    target: u64,
    /// A settle has taken the line and is not done: a signal still goes
    /// behind it.
    settling: bool,
    /// Something was settled away from a queue's own calls: the helper
    /// thread looks at what queues hold.
    poke: bool,
    /// Host lists of settled flights, reset and given back outside the
    /// submission lock ([`land`]: a settle may run under a caller's own
    /// locks).
    landed: Vec<(Vec<crate::list::Detached>, Vec<usize>)>,
    /// With [`relay`]: the bottom-of-pipe writes of the flights being
    /// landed (taken out of `line`, not done yet), for [`late_met`].
    in_hand: Vec<(usize, crate::queue::Written, usize)>,
    /// With [`relay`]: the fence signals of the flights currently being landed
    /// (cleared only after `crate::fence::set` runs in [`Host::relay_land`]),
    /// for [`late_signal_met`].
    in_hand_signals: Vec<(crate::fence::FenceRef, u64)>,
    /// With [`card_steps`]: what the flights being landed write.
    landing: Vec<card_steps::Writer>,
    /// Total items ever pushed into `line` (strictly monotonic).
    pushed_seq: u64,
    /// Total items whose landing (`relay_land` / `settle`) has fully completed.
    landed_seq: u64,
}

// SAFETY: D3D12 objects (free-threaded) and host lists nothing records
// into; touched under the lock.
unsafe impl Send for Line {}

static LINE: Mutex<Line> = Mutex::new(Line {
    line: Vec::new(),
    written: Vec::new(),
    narrow: Vec::new(),
    lists: 0,
    target: 0,
    settling: false,
    poke: false,
    landed: Vec::new(),
    in_hand: Vec::new(),
    in_hand_signals: Vec::new(),
    landing: Vec::new(),
    pushed_seq: 0,
    landed_seq: 0,
});
/// Told when a flight joins [`LINE`] or it is poked.
static LINE_MOVED: std::sync::Condvar = std::sync::Condvar::new();

fn line() -> std::sync::MutexGuard<'static, Line> {
    LINE.lock().unwrap_or_else(|e| e.into_inner())
}

impl Line {
    /// What steps of a submission wait for (or are done on the card for):
    /// `written`, or with [`lazy::narrow`] its narrowed form.
    fn blocking(&self) -> &Vec<(usize, usize)> {
        if lazy::narrow() { &self.narrow } else { &self.written }
    }

    /// A flight's declared writes and texture read-backs join `written` (and
    /// `narrow`).
    fn joined(&mut self, back: &[Declared], textures: &[(usize, usize)]) {
        join_ranges(&mut self.written, back.iter().flat_map(|(_, r)| r.iter().copied()).chain(textures.iter().copied()));
        if lazy::narrow() {
            let mut more: Vec<(usize, usize)> = textures.to_vec();
            for (shadow, ranges) in back {
                if lazy::on(shadow) {
                    for &(from, to) in ranges {
                        lazy::hot_within(shadow, from, to, &mut more);
                    }
                } else {
                    more.extend(ranges.iter().copied());
                }
            }
            join_ranges(&mut self.narrow, more);
        }
    }
}

/// Why flights were settled ([`LATE_STATS`]' places from 2 on).
const WHY_SYNC: usize = 2;
const WHY_CARD_DONE: usize = 3;
const WHY_VALUE: usize = 4;
const WHY_STALE: usize = 5;
const WHY_READ: usize = 6;
const WHY_RUN: usize = 7;
const WHY_MOST: usize = 8;
const WHY_WRITES: usize = 9;
const WHY_FENCE: usize = 10;

/// Since the last frame-rate line: submissions sent without a wait;
/// settles; settles by reason ([`WHY_SYNC`]..); flights settled;
/// microseconds settles waited for the card; value waits met by a flight's
/// bottom-of-pipe write; fence signals set behind flights.
/// Then: the settles for title memory read, by what read it (a buffer
/// copy, a fill of upload memory, a texture).
static LATE_STATS: [std::sync::atomic::AtomicU64; 18] = [const { std::sync::atomic::AtomicU64::new(0) }; 18];

/// Since the last frame-rate line: the microseconds settles waited for the
/// card, by why they settled (the `WHY_` places).
static LATE_WAITED: [std::sync::atomic::AtomicU64; 11] = [const { std::sync::atomic::AtomicU64::new(0) }; 11];

/// Whether `[from, to)` touches one of `ranges` (in order, joined).
fn touches(ranges: &[(usize, usize)], from: usize, to: usize) -> bool {
    if from >= to {
        return false;
    }
    let at = ranges.partition_point(|r| r.1 <= from);
    ranges.get(at).is_some_and(|r| r.0 < to)
}

/// `ranges` with `more`, in order, joined where they overlap or touch.
fn join_ranges(ranges: &mut Vec<(usize, usize)>, more: impl IntoIterator<Item = (usize, usize)>) {
    ranges.extend(more.into_iter().filter(|r| r.0 < r.1));
    ranges.sort_unstable();
    let mut out: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for &(from, to) in ranges.iter() {
        match out.last_mut() {
            Some(last) if from <= last.1 => last.1 = last.1.max(to),
            _ => out.push((from, to)),
        }
    }
    *ranges = out;
}

/// Whether anything is in the air.
fn flying() -> bool {
    if !late() {
        return false;
    }
    let line = line();
    // (With the relay: also while flights are being landed.)
    line.settling || line.line.iter().any(|l| matches!(l, Late::Run(_)))
}

/// With flights in the air ([`late`]): why `runs` cannot be prepared
/// before they are settled, if so. Preparing reads title memory on the
/// CPU (the title's buffer copies, fills of upload memory, textures) and
/// runs steps of ours that may read or write it anywhere; what the
/// flights' shaders write is not there yet.
fn late_blocked(runs: &[&HostList]) -> Option<usize> {
    let (written, copies) = {
        let line = line();
        if line.blocking().is_empty() {
            return None;
        }
        (line.blocking().clone(), card_steps::copies(&line))
    };
    blocked_by(&written, runs, true).or_else(|| card_steps::copied_read(&copies, runs).then_some(WHY_READ))
}

/// Whether a small fill of upload memory, or copy of a title buffer, goes on without waiting for
/// flights when the title itself wrote the memory since they were given it
/// (`VICTORY_FILL_TITLE=1`; off by default).
///
/// The title's 174 MB heap is declared written as a whole (a root view has
/// no size), and the title keeps a ring of constants in it: one fill of 480
/// bytes a frame, at a new place each time, waited for every flight's
/// copy-back, some 30 ms of a 130 ms frame (run blame1: 38 of the 40 waits
/// named). The title writes those bytes just before the draw that reads
/// them, which takes the block's guard off ([`crate::watch::written_since_taken`]).
///
/// Or no shader's write went into that page in the last 600 frames
/// ([`crate::watch::landed_lately`]): the first alone left two thirds of
/// the wait, for constants at the end of a 64 KiB page that the title wrote
/// before the page was taken.
///
/// What can go wrong: a constant a flight's shader really writes, in a
/// block that the title (or an earlier flight's copy-back) also wrote, or
/// for the first time, is read as it was before that flight.
fn fill_is_titles(src: usize, len: usize) -> bool {
    const SMALL: usize = 64 << 10;
    static ON: OnceLock<bool> = OnceLock::new();
    let on = *ON.get_or_init(|| std::env::var_os("VICTORY_FILL_TITLE").is_some_and(|v| v == "1"));
    on && len <= SMALL && (crate::watch::written_since_taken(src, len) || !crate::watch::landed_lately(src, len, 600))
}

/// Diagnostics: the waits for flights, by what waited, why it was not done
/// on the card ([`card_steps`]), its bytes, and the declared write it lies
/// in (start, bytes).
#[cfg(feature = "diagnostics")]
type Blamed = (&'static str, &'static str, usize, usize, usize);
/// How often and how long, and the address the last one read.
#[cfg(feature = "diagnostics")]
static BLAME: Mutex<Option<std::collections::HashMap<Blamed, (u64, u64, usize)>>> = Mutex::new(None);
/// What the wait that comes next is for, and why not on the card.
#[cfg(feature = "diagnostics")]
static BLAMED: Mutex<(Option<(Blamed, usize)>, &'static str)> = Mutex::new((None, ""));

/// Diagnostics: shader writes declared over a megabyte or more: the range
/// (from, to) and what declares it ([`wide_write`]): how often, and its
/// shaders.
#[cfg(feature = "diagnostics")]
static WIDE_WRITES: Mutex<Option<std::collections::HashMap<(usize, usize, usize), (u64, String)>>> = Mutex::new(None);

/// Diagnostics: a draw or dispatch declares that it writes `len` bytes at
/// `address`, through a root view of `pipeline`, a view in a table (0) or a
/// raw address (1).
#[cfg(feature = "diagnostics")]
pub(crate) fn wide_write(address: u64, len: u64, pipeline: usize) {
    if len < 1 << 20 {
        return;
    }
    let mut all = WIDE_WRITES.lock().unwrap_or_else(|e| e.into_inner());
    let e = all
        .get_or_insert_with(Default::default)
        .entry((address as usize, (address + len) as usize, pipeline))
        .or_insert_with(|| {
            let shaders = match pipeline {
                0 => "a view in a table".into(),
                1 => "a raw address".into(),
                p => crate::pipeline::host_pipeline(p as crate::object::This).map_or_else(String::new, |p| {
                    p.stages.iter().map(|s| s.shader.hash.to_string()).collect::<Vec<_>>().join("+")
                }),
            };
            (0, shaders)
        });
    e.0 += 1;
}

#[cfg(feature = "diagnostics")]
fn blame(kind: &'static str, written: &[(usize, usize)], at: usize, len: usize) {
    let i = written.partition_point(|r| r.1 <= at);
    let (from, to) = written.get(i).copied().unwrap_or((0, 0));
    let mut blamed = BLAMED.lock().unwrap_or_else(|e| e.into_inner());
    let why = blamed.1;
    blamed.0 = Some(((kind, why, len, from, to - from), at));
}

/// Why [`card_steps`] left the submission to the wait that comes next.
#[cfg(feature = "diagnostics")]
fn refused(why: &'static str) {
    *BLAMED.lock().unwrap_or_else(|e| e.into_inner()) = (None, why);
}

/// The wait that comes next is for these ranges ([`stale_under_flights`]).
#[cfg(feature = "diagnostics")]
fn blame_stale(stale: &[(std::sync::Arc<crate::shadow::Shadow>, usize, usize)]) {
    if let Some((shadow, from, _)) = stale.first() {
        let (start, len) = shadow.span();
        let key = ("title memory changed under shader writes", crate::shadow::stale_why(), 0, start as usize, len as usize);
        BLAMED.lock().unwrap_or_else(|e| e.into_inner()).0 = Some((key, *from));
    }
}

/// The wait for what [`blame`] last named, or a wait of another reason than
/// title memory read, took `us`.
#[cfg(feature = "diagnostics")]
fn blamed(why: usize, us: u64) {
    let (named, refused) = std::mem::replace(&mut *BLAMED.lock().unwrap_or_else(|e| e.into_inner()), (None, ""));
    let (key, at) = match (why, named) {
        (WHY_READ | WHY_STALE, Some(named)) => named,
        (WHY_READ, None) => (("a host copy of what a copy done on the card wrote", refused, 0, 0, 0), 0),
        _ => {
            let kind = match why {
                WHY_SYNC => "a synchronous submission, a present or the sweep",
                WHY_VALUE => "a memory value",
                WHY_STALE => "title memory changed under shader writes",
                WHY_RUN => "a step of ours",
                WHY_MOST => "lists in the air",
                WHY_FENCE => "a blocking fence wait",
                _ => "another reason",
            };
            ((kind, "", 0, 0, 0), 0)
        }
    };
    let mut all = BLAME.lock().unwrap_or_else(|e| e.into_inner());
    let e = all.get_or_insert_with(Default::default).entry(key).or_default();
    *e = (e.0 + 1, e.1 + us, at);
}

/// For the frame-rate line: the five that waited longest.
#[cfg(feature = "diagnostics")]
fn log_blame(frames: f64) {
    let all = BLAME.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default();
    let wide = WIDE_WRITES.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default();
    let mut all: Vec<_> = all.into_iter().collect();
    all.sort_unstable_by_key(|(_, (_, us, _))| std::cmp::Reverse(*us));
    for ((kind, why, len, from, size), (n, us, at)) in all.into_iter().take(5) {
        // The passes that declare it written, the ones that do so most.
        let mut passes: std::collections::BTreeMap<&str, u64> = std::collections::BTreeMap::new();
        for ((a, b, _), (n, shaders)) in &wide {
            if *a < at + len && at < *b {
                *passes.entry(shaders).or_default() += n;
            }
        }
        let mut passes: Vec<(&str, u64)> = passes.into_iter().collect();
        passes.sort_unstable_by_key(|p| std::cmp::Reverse(p.1));
        let passes: Vec<String> =
            passes.into_iter().take(5).map(|(shaders, n)| format!("{shaders} {:.1}x", n as f64 / frames)).collect();
        tracing::info!(
            "waited for flights, per frame: {:.1} ms in {:.2} waits for {kind} +{len:#x} (last at {at:#x}), in shader writes declared \
             over {from:#x}+{size:#x} (declared per frame over a megabyte or more there, by shader: {}){}{why}",
            us as f64 / 1e3 / frames,
            n as f64 / frames,
            passes.join(", "),
            match (why.is_empty(), kind) {
                (true, _) => "",
                (_, "title memory changed under shader writes") => "; not put in under them: ",
                _ => "; not done on the card: ",
            },
        );
    }
}

/// Whether flights that write `written` stop a read of `len` bytes at `src`.
fn read_blocked(written: &[(usize, usize)], src: usize, len: usize) -> bool {
    touches(written, src, src + len) && !fill_is_titles(src, len)
}

/// Whether they stop a title buffer copy, and if so whether by its source.
fn copy_blocked(written: &[(usize, usize)], dst: usize, src: usize, len: usize) -> Option<bool> {
    let read = read_blocked(written, src, len);
    (read || touches(written, dst, dst + len)).then_some(read)
}

/// [`late_blocked`] against `written`, the title memory flights' shaders
/// may write (in order, joined); `count` whether the kind of read is
/// counted for the frame line.
fn blocked_by(written: &[(usize, usize)], runs: &[&HostList], count: bool) -> Option<usize> {
    if written.is_empty() {
        return None;
    }
    // Destinations of copies at their place, if a step reads them.
    let mut placed: Vec<(usize, usize)> = Vec::new();
    for list in runs {
        let front = list.front_summary(false);
        if front.card_steps.is_empty() {
            continue;
        }
        let deferred = list.deferred();
        for &idx in &front.card_steps {
            match &deferred.copies[idx as usize] {
                &Step::Copy(dst, src, len) => {
                    if let Some(_read) = copy_blocked(written, dst, src, len) {
                        if count {
                            LATE_STATS[15].fetch_add(1, Ordering::Relaxed);
                            #[cfg(feature = "diagnostics")]
                            if _read {
                                blame("a buffer copy's source", written, src, len);
                            } else {
                                blame("a buffer copy's destination", written, dst, len);
                            }
                        }
                        return Some(WHY_READ);
                    }
                }
                &Step::Fill(_, src, len, _) => {
                    if read_blocked(written, src, len) {
                        if count {
                            LATE_STATS[16].fetch_add(1, Ordering::Relaxed);
                            #[cfg(feature = "diagnostics")]
                            blame("a fill of upload memory", written, src, len);
                        }
                        return Some(WHY_READ);
                    }
                }
                Step::Texture(staging) | Step::TextureReady(staging) => {
                    let (at, len) = staging.memory();
                    if touches(written, at, at + len) {
                        if count {
                            LATE_STATS[17].fetch_add(1, Ordering::Relaxed);
                            #[cfg(feature = "diagnostics")]
                            blame("a texture", written, at, len);
                        }
                        return Some(WHY_READ);
                    }
                }
                &Step::Plane((at, len), _) => {
                    if touches(written, at, at.saturating_add(len)) {
                        if count {
                            LATE_STATS[17].fetch_add(1, Ordering::Relaxed);
                            #[cfg(feature = "diagnostics")]
                            blame("a movie plane", written, at, len);
                        }
                        return Some(WHY_READ);
                    }
                }
                Step::Run(_) => return Some(WHY_RUN),
                Step::Placed(p) => match p.waits(written) {
                    place::Waits::No => {}
                    place::Waits::ForReaders => placed.push((p.dst, p.dst + p.len)),
                    place::Waits::Yes => {
                        if count {
                            LATE_STATS[15].fetch_add(1, Ordering::Relaxed);
                            #[cfg(feature = "diagnostics")]
                            blame("a buffer copy at its place", written, p.src, p.len);
                        }
                        return Some(WHY_READ);
                    }
                },
                Step::Refresh(..) | Step::GpuWrite(..) | Step::Host(..) => {}
            }
        }
    }
    (!placed.is_empty() && place::read_by(runs, placed)).then_some(WHY_READ)
}

/// With flights in the air, after the submission's write-watch asking:
/// whether `runs` refresh a range of a host copy that a flight's shaders
/// may write and that the title wrote since it was last copied. The
/// refresh leaves ranges shaders are writing alone (`Shadow::update`), so
/// the title's bytes there would reach the card a submission late.
fn filter_stale_under_flights(
    mut spans: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
) -> Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> {
    if spans.is_empty() {
        return spans;
    }
    if late_exact() {
        // The title's bytes are put in beside the flights' writes; a
        // settle is still due where that could not be done. At most this
        // many changed runs go up to copies in the card's memory, each a
        // copy of its own there. With [`card_steps`] the pages of the
        // title's ring of constants come here too, which were waited for
        // before: hundreds of short runs each, at about 1.5 us a run.
        let mut runs_left = if card_steps::stage() > 0 { 4096 } else { 512 };
        spans.retain(|(shadow, from, to)| shadow.merge_under_writes(*from, *to - *from, &mut runs_left));
        return spans;
    }
    spans.retain(|(shadow, from, to)| shadow.stale_under_writes(*from, *to - *from));
    spans
}

fn stale_under_flights(runs: &[&HostList]) -> Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> {
    use std::sync::Arc;
    // Per copy, the span of what is refreshed (a flush brings that much
    // up to date at most).
    let mut spans: Vec<(Arc<crate::shadow::Shadow>, usize, usize)> = Vec::new();
    // Where each copy is in it, if shaders may be writing it (none begins to
    // while this runs): a frame has 20,000 refreshes of some 4,500 copies.
    let mut places: ByCopy<Option<usize>> = ByCopy::default();
    for list in runs {
        for step in &list.deferred().copies {
            if let Step::Refresh(shadow, address, len) = step {
                let place = places.entry(Arc::as_ptr(shadow) as usize).or_insert_with(|| {
                    shadow.writes_pending().then(|| {
                        spans.push((shadow.clone(), *address, *address + *len));
                        spans.len() - 1
                    })
                });
                if let Some(i) = *place {
                    let s = &mut spans[i];
                    (s.1, s.2) = (s.1.min(*address), s.2.max(*address + *len));
                }
            }
        }
    }
    filter_stale_under_flights(spans)
}

/// How many parts of submissions, and lists, the line's thread gives to the
/// host as one (`VICTORY_JOIN_PARTS=<n>`; off by default, 1; `VICTORY_JOIN_LISTS`,
/// 48).
///
/// The idea is fxceless/victory-fork's, commit 39731795 (GPL-3.0-or-later, as
/// this): the title's lists wait for memory values, which cuts a frame into
/// some 29 parts, each prepared on its own: the write watch asked, the heaps'
/// records, the title's bytes under the flights' writes, a list that sends
/// what changed and one that compares. (Run submit-1, the dorm, 12 of 28 parts
/// joined, eight at most: the thread works 51.4 ms a frame instead of 54.8, the
/// frame is 0.6 to 3 ms shorter.) What differs here: the parts are taken
/// off one queue's entries of the line (`crate::queue`), still go to the queue
/// in calls of their own, and everything they refresh is brought up to date in
/// front of the first ([`refresh_front`], without which a later part's title
/// bytes under an earlier part's declared writes would go missing).
pub(crate) fn joins() -> (usize, usize) {
    if ahead_of_writes() { joins_asked() } else { (1, 1) }
}

fn joins_asked() -> (usize, usize) {
    static MOST: OnceLock<(usize, usize)> = OnceLock::new();
    let of = |name: &str| std::env::var(name).ok().and_then(|v| v.trim().parse::<usize>().ok());
    let (parts, lists) = *MOST.get_or_init(|| (of("VICTORY_JOIN_PARTS").unwrap_or(1).max(1), of("VICTORY_JOIN_LISTS").unwrap_or(48).max(1)));
    #[cfg(feature = "diagnostics")]
    if let Some(on) = crate::ab::pick("VICTORY_JOIN_PARTS") {
        return (if on { 8 } else { 1 }, lists);
    }
    (parts, lists)
}

/// Whether the part `next` can be prepared together with `ahead`, which goes
/// before it and has not been sent: nothing done on the CPU for it reads what
/// those give their shaders, write back or write when they are done, it
/// changes no title memory that they read ([`Step::Copy`], [`Step::Run`]), and
/// neither side carries a video-plane upload ([`Step::Plane`]) or a sparse
/// mip-mask-sensitive upload ([`Step::TextureReady`]).
pub(crate) fn joinable<'a>(ahead: impl Iterator<Item = &'a HostList>, next: &[&HostList]) -> bool {
    if next.iter().any(|l| {
        let front = l.front_summary(false);
        front.has_copy_or_run || front.has_plane_or_ready
    }) {
        return false;
    }
    let ahead: Vec<&HostList> = ahead.collect();
    let ahead_fronts: Vec<std::sync::Arc<ListFront>> = ahead.iter().map(|l| l.front_summary(false)).collect();
    if ahead_fronts.iter().any(|f| f.has_plane_or_ready) {
        return false;
    }
    let mut written: Vec<(usize, usize)> = declared_writes_from(&ahead_fronts)
        .into_iter()
        .flat_map(|(_, ranges)| ranges)
        .collect();
    for list in &ahead {
        let deferred = list.deferred();
        written.extend(deferred.writes.iter().map(|&(at, _, bytes)| (at, at + bytes)));
        written.extend(deferred.backs.iter().map(|&(_, at, shape)| (at, at + shape.guest_bytes())));
        written.extend(deferred.texture_backs.iter().map(crate::texback::Back::range));
    }
    let mut joined = Vec::new();
    join_ranges(&mut joined, written);
    blocked_by(&joined, next, false).is_none()
}

/// Whether a bottom-of-pipe write of `list` meets `wait`.
pub(crate) fn will_meet(list: &HostList, wait: &crate::list::ValueWait) -> bool {
    let (address, bytes) = wait.place();
    // The last write there says.
    let deferred = list.deferred();
    let last = deferred.writes.iter().rev().find(|(at, _, n)| *at < address + bytes && address < *at + *n);
    matches!(last, Some((at, crate::queue::Written::Value(v), n)) if *at == address && *n >= bytes && wait.holds_for(*v))
}

/// Lists and the order they run in.
type Run<T> = (Vec<T>, Vec<usize>);

/// `order`'s first `cut` places and the rest, each with the lists they name;
/// as it was if a list is named on both sides.
fn split<T>(lists: Vec<T>, order: Vec<usize>, cut: usize) -> Result<[Run<T>; 2], Run<T>> {
    let (first, second) = order.split_at(cut);
    if first.is_empty() || second.is_empty() || first.iter().any(|i| second.contains(i)) {
        return Err((lists, order));
    }
    let behind: Vec<bool> = (0..lists.len()).map(|i| second.contains(&i)).collect();
    let place = |i: usize| behind[..i].iter().filter(|&&b| b == behind[i]).count();
    let orders = [first, second].map(|half| half.iter().map(|&i| place(i)).collect::<Vec<_>>());
    let mut halves: [Vec<T>; 2] = [Vec::new(), Vec::new()];
    for (list, behind) in lists.into_iter().zip(&behind) {
        halves[usize::from(*behind)].push(list);
    }
    let [a, b] = halves;
    let [x, y] = orders;
    Ok([(a, x), (b, y)])
}

/// A fence signal on a queue ([`late`]): goes behind the flights in the
/// air, if there are any, and is set when they are settled. Returns `Ok(())`
/// when queued, or `Err(fence)` so the caller sets the fence now.
pub(crate) fn late_signal(fence: crate::fence::FenceRef, value: u64) -> Result<(), crate::fence::FenceRef> {
    if !late() {
        return Err(fence);
    }
    let mut line = line();
    if line.line.is_empty() && !line.settling {
        return Err(fence);
    }
    line.line.push(Late::Signal(fence, value));
    line.pushed_seq += 1;
    LATE_STATS[14].fetch_add(1, Ordering::Relaxed);
    drop(line);
    // A signal alone (behind a settle under way) has no flight to wake
    // the helper thread for it.
    LINE_MOVED.notify_one();
    RELAY_MOVED.notify_one();
    Ok(())
}

/// Like [`late_signal`], taking a raw fence pointer and only calling `AddRef`
/// (`FenceRef::new`) when there are flights in the air to queue behind.
pub(crate) fn late_signal_this(fence: crate::object::This, value: u64) -> bool {
    if !late() {
        return false;
    }
    let mut line = line();
    if line.line.is_empty() && !line.settling {
        return false;
    }
    line.line.push(Late::Signal(crate::fence::FenceRef::new(fence), value));
    line.pushed_seq += 1;
    LATE_STATS[14].fetch_add(1, Ordering::Relaxed);
    drop(line);
    LINE_MOVED.notify_one();
    RELAY_MOVED.notify_one();
    true
}

/// Whether cross-queue GPU fence waits (`Queue::Wait`) may proceed while the
/// signalling queue's `Late::Signal` is already queued in [`LINE`] (inserting a
/// global GPU barrier ahead of the waiting submission instead of stalling
/// `victory-submit` until `relay` lands the GPU fence). Enabled by default;
/// `VICTORY_LATE_FENCE_WAIT=0` restores the wait-until-landed behaviour.
fn late_fence_wait_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LATE_FENCE_WAIT").is_none_or(|v| v != "0"))
}

/// Set when a cross-queue `Job::Wait` is satisfied via [`late_signal_met`] so
/// the next [`Host::submit`] inserts a GPU global barrier ahead of its first
/// command list (matching D3D12 cross-queue fence execution/cache semantics on
/// our single host command queue).
static CROSS_QUEUE_BARRIER: AtomicBool = AtomicBool::new(false);

/// Cross-queue `Job::Wait`s satisfied in flight via [`late_signal_met`] since
/// the last frame-rate line.
static LATE_FENCE_MET: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Pure lookup helper for [`late_signal_met`]: whether `line` holds a queued
/// or in-hand [`Late::Signal`] reaching `(fence, value)`.
fn line_has_signal(line: &Line, fence: usize, value: u64) -> bool {
    line.in_hand_signals.iter().any(|(f, v)| f.addr() == fence && *v >= value)
        || line
            .line
            .iter()
            .any(|item| matches!(item, Late::Signal(f, v) if f.addr() == fence && *v >= value))
}

/// Whether a cross-queue GPU fence wait `(fence, value)` is already guaranteed
/// to be met once the flights currently ahead of it in [`LINE`] (or currently
/// being landed by [`relay_worker`]) have executed on our single host queue.
pub(crate) fn late_signal_met(fence: usize, value: u64) -> bool {
    if !late() || !late_fence_wait_on() {
        return false;
    }
    let line = line();
    line_has_signal(&line, fence, value)
}

/// Records that a cross-queue GPU fence wait passed via [`late_signal_met`]
/// while the signalling submission is still in flight on the host GPU queue.
pub(crate) fn note_cross_queue_fence() {
    CROSS_QUEUE_BARRIER.store(true, Ordering::Release);
    LATE_FENCE_MET.fetch_add(1, Ordering::Relaxed);
}

/// A queue stands at `wait`, which memory does not meet now ([`late`]):
/// whether it is met once the flights in the air have run. A flight's
/// bottom-of-pipe write of a value that meets it says yes without a wait
/// for the card: the part behind the wait goes to the card behind that
/// flight, which is the order the wait asks for. If the flights may write
/// the value in a way not known here (shaders, a timestamp, another
/// width), they are settled and memory is asked again.
pub(crate) fn late_met(wait: &crate::list::ValueWait) -> bool {
    if let Some(met) = late_met_known(wait) {
        return met;
    }
    settle_now(WHY_VALUE);
    wait.met()
}

/// [`late_met`] without a wait for the card; `None`: it has to be waited for.
pub(crate) fn late_met_known(wait: &crate::list::ValueWait) -> Option<bool> {
    let (address, bytes) = wait.place();
    {
        let line = line();
        if line.line.is_empty() && line.in_hand.is_empty() {
            return Some(false);
        }
        let mut unsure = touches(&line.written, address, address + bytes);
        // (With the relay: first the writes of flights being landed.)
        let writes = line.in_hand.iter().map(|(at, what, n)| (at, what, n)).chain(line.line.iter().filter_map(|item| match item {
            Late::Write(at, what, n) => Some((at, what, n)),
            _ => None,
        }));
        for (at, what, n) in writes {
            if *at >= address + bytes || address >= *at + *n {
                continue;
            }
            match what {
                crate::queue::Written::Value(v) if *at == address && *n >= bytes => {
                    if wait.holds_for(*v) {
                        LATE_STATS[13].fetch_add(1, Ordering::Relaxed);
                        return Some(true);
                    }
                }
                _ => unsure = true,
            }
        }
        if !unsure {
            return Some(false);
        }
    }
    None
}

/// Settles the flights in the air, if any ([`Host::settle`]), for reason
/// `why` (one of the `WHY_` places). Not from inside a submission.
///
/// With [`relay`] enabled, fence and value waits (`WHY_FENCE`, `WHY_VALUE`)
/// snapshot `line.pushed_seq` and wait for `victory-relay` to advance
/// `line.landed_seq` to that mark without taking `host.submitted`, so title
/// fence waits never stall `victory-submit` behind `self.submitted.lock()`.
pub(crate) fn settle_now(why: usize) {
    if !late() {
        return;
    }
    let Some(host) = host() else {
        return;
    };
    if relay() && matches!(why, WHY_FENCE | WHY_VALUE) {
        let target = line().pushed_seq;
        relay_wait(why, |line| line.landed_seq >= target);
        return;
    }
    let mut submitted = host.submitted.lock().unwrap_or_else(|e| e.into_inner());
    host.settle(&mut submitted, why);
}

/// [`settle_now`] at a present, and for a fence the title blocks on.
pub(crate) fn settle_for_present() {
    settle_now(WHY_SYNC);
}
pub(crate) fn settle_for_fence() {
    settle_now(WHY_FENCE);
}

/// Wakes the background command-list recycler (`victory-recycle`) when landed
/// flights are ready to be reset off the `victory-submit` thread.
static RECYCLE_MOVED: std::sync::Condvar = std::sync::Condvar::new();
static RECYCLE_ON: AtomicBool = AtomicBool::new(false);

/// How many already-GPU-completed submissions `victory-recycle` keeps in
/// `line.landed` before resetting their command lists and freeing their
/// private dynamic descriptor slots (`VICTORY_LIST_RECYCLE_LAG`; default 16,
/// ~1 frame safety margin, capped at [`bury_lag`]). Keeping 64 submissions
/// (~3.5 frames) stalled dynamic descriptor reclamation on 1M-capped NVIDIA
/// heaps (`262,144` dynamic slots) when `VICTORY_SUBMIT_FRAMES=2`.
fn list_recycle_lag() -> usize {
    static LAG: OnceLock<usize> = OnceLock::new();
    *LAG.get_or_init(|| {
        let default = 16usize;
        std::env::var("VICTORY_LIST_RECYCLE_LAG")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(default)
            .min(bury_lag() as usize)
    })
}

/// Immediately recycles every already-GPU-completed list currently sitting in
/// `line.landed` (releasing their dynamic descriptor slots without stalling
/// the GPU). Returns true if any submission batch was recycled.
pub(crate) fn recycle_landed_now() -> bool {
    let landed = {
        let mut line = line();
        if line.landed.is_empty() {
            return false;
        }
        std::mem::take(&mut line.landed)
    };
    for (lists, order) in landed {
        crate::list::recycle(lists, &order);
    }
    true
}

/// Resets the host lists of settled flights and keeps them for reuse, as
/// a queue does for the lists it ran (`crate::list::recycle`).
fn land() {
    let landed: Vec<_> = {
        let mut line = line();
        let n = line.landed.len().saturating_sub(list_recycle_lag());
        line.landed.drain(..n).collect()
    };
    for (lists, order) in landed {
        crate::list::recycle(lists, &order);
    }
}

/// Hands landed lists to `victory-recycle` without stalling `victory-submit`;
/// falls back to synchronous [`land`] if the recycler thread is not running.
fn land_async() {
    if RECYCLE_ON.load(Ordering::Acquire) {
        RECYCLE_MOVED.notify_one();
    } else {
        land();
    }
}

fn recycle_worker() {
    crate::cores::keep_on_fast_cores("victory-recycle");
    loop {
        let landed: Vec<_> = {
            let mut line = line();
            loop {
                let lag = list_recycle_lag();
                if line.landed.len() > lag {
                    let n = line.landed.len() - lag;
                    break line.landed.drain(..n).collect();
                }
                line = RECYCLE_MOVED.wait(line).unwrap_or_else(|e| e.into_inner());
            }
        };
        for (lists, order) in landed {
            crate::list::recycle(lists, &order);
        }
    }
}

fn fence_reached(completed: u64, target: u64) -> bool {
    completed != u64::MAX && completed >= target
}

/// The event is private to the waiting thread and the fence remains alive.
unsafe fn wait_host_fence(fence: &ID3D12Fence, target: u64, event: HANDLE, context: &str) {
    // SAFETY: caller owns the event and fence for the entire wait.
    if let Err(e) = unsafe { fence.SetEventOnCompletion(target, event) } {
        fail(format_args!("{context}: SetEventOnCompletion({target}) failed: {e}"));
    }
    cardwait::wait(event, context, || {});
    let completed = unsafe { fence.GetCompletedValue() };
    if !fence_reached(completed, target) {
        fail(format_args!("{context}: fence {completed} did not reach {target}"));
    }
}

#[cfg(test)]
#[test]
fn host_fence_completion_rejects_removed_device() {
    assert!(!fence_reached(u64::MAX, 1));
    assert!(!fence_reached(6, 7));
    assert!(fence_reached(7, 7));
    assert!(fence_reached(8, 7));
}

/// The thread that settles the flights once the card has run them all
/// ([`late`]): without it a bottom-of-pipe write would reach the title only
/// at the next call that settles, and a title thread that polls such a
/// value while the submitting thread waits for that thread would never
/// see it.
fn late_helper() {
    crate::cores::keep_on_fast_cores("victory-late-wait");
    let Some(host) = host() else {
        return;
    };
    // SAFETY: a plain event of our own.
    let Ok(event) = (unsafe { CreateEventW(None, false, false, None) }) else {
        tracing::warn!("no event for the thread that settles submissions sent ahead");
        return;
    };
    loop {
        let target = {
            let mut line = line();
            loop {
                if line.poke {
                    line.poke = false;
                    break None;
                }
                // (With the relay the flights are another thread's.)
                if !relay() && !line.line.is_empty() && !line.settling {
                    break Some(line.target);
                }
                line = LINE_MOVED.wait(line).unwrap_or_else(|e| e.into_inner());
            }
        };
        let Some(target) = target else {
            let mut helping = crate::timeline::span("helper: landed lists reset and given back");
            land();
            helping.next("helper: looking at what queues hold");
            crate::queue::release_held(false);
            continue;
        };
        // The card first, without the submission lock: the submitting
        // thread prepares and sends meanwhile.
        // SAFETY: our fence and event.
        unsafe {
            #[cfg(feature = "diagnostics")]
            let _card = crate::timeline::card_wait(Some(target));
            wait_host_fence(&host.fence, target, event, "late helper");
        }
        {
            let mut submitted = host.submitted.lock().unwrap_or_else(|e| e.into_inner());
            // Something newer went up meanwhile: the card is waited for
            // again, the submitting thread is not held up for it.
            if line().target != target {
                continue;
            }
            host.settle(&mut submitted, WHY_CARD_DONE);
        }
        land();
        crate::queue::release_held(false);
    }
}

/// Starts the threads of [`late`], once: the one that settles flights when
/// the card has run them and looks at what queues hold, and with [`relay`]
/// the one that lands flights.
fn late_threads() {
    static HELPER: std::sync::Once = std::sync::Once::new();
    HELPER.call_once(|| {
        if let Err(e) = std::thread::Builder::new().name("victory-late-wait".into()).spawn(late_helper) {
            tracing::warn!(error = %e, "no thread to settle submissions sent ahead: they are settled by the calls that follow");
        }
        match std::thread::Builder::new().name("victory-recycle".into()).spawn(recycle_worker) {
            Ok(_) => RECYCLE_ON.store(true, Ordering::Release),
            Err(e) => tracing::warn!(error = %e, "no thread to recycle landed command lists: resetting on the submit thread"),
        }
        tracing::info!(
            most = late_most(),
            writes = late_writes(),
            "submissions are sent to the card without a wait for each (VICTORY_LATE_WAIT=1)"
        );
        if relay() {
            // Without it nothing would ever land.
            if let Err(e) = std::thread::Builder::new().name("victory-relay".into()).spawn(relay_worker) {
                fail(format_args!("no thread to land submissions sent ahead (VICTORY_RELAY=1): {e}"));
            }
            tracing::info!(
                exact = relay_exact(),
                "what shaders wrote is copied back by a thread of its own, beside the submitting thread (VICTORY_RELAY=1)"
            );
        }
    });
}

/// Waits for landings given up with the line empty ([`relay_wait`]), since
/// the start.
static RELAY_IDLE_WAITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// With [`relay`]: waits until `done` says so of the line, looked at each
/// time flights have landed. Counted as a settle for `why`, and its time
/// as waiting for the card. The caller may hold the submission lock: the
/// thread that lands flights never takes it.
fn relay_wait(why: usize, done: impl Fn(&Line) -> bool) {
    let mut line = line();
    if done(&line) {
        return;
    }
    LATE_STATS[1].fetch_add(1, Ordering::Relaxed);
    LATE_STATS[why].fetch_add(1, Ordering::Relaxed);
    let was_working = working(false);
    let waiting = std::time::Instant::now();
    let _waiting = crate::timeline::span(match why {
        WHY_SYNC => "waiting for landings: everything (a present, the sweep)",
        WHY_VALUE => "waiting for landings: a memory value",
        WHY_STALE => "waiting for landings: title memory changed under shader writes",
        WHY_READ => "waiting for landings: title memory read",
        WHY_MOST => "waiting for landings: lists in the air",
        WHY_FENCE => "waiting for landings: a blocking fence wait",
        _ => "waiting for landings: another reason",
    });
    while !done(&line) {
        // Nothing left to land: no landing would wake this again (a range
        // still pending that no flight in the line holds). The caller falls
        // back to its own settle.
        if line.line.is_empty() && !line.settling {
            static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
            RELAY_IDLE_WAITS.fetch_add(1, Ordering::Relaxed);
            if !SAID.swap(true, Ordering::Relaxed) {
                tracing::warn!(
                    why,
                    "a wait for landings found the line empty and its wait not met; given up (counted in idle waits)"
                );
            }
            break;
        }
        line = LINE_LANDED.wait(line).unwrap_or_else(|e| e.into_inner());
    }
    drop(line);
    stood(waiting);
    working(was_working);
    let us = waiting.elapsed().as_micros() as u64;
    LATE_STATS[12].fetch_add(us, Ordering::Relaxed);
    LATE_WAITED[why.min(10)].fetch_add(us, Ordering::Relaxed);
    SUBMISSION_US[1].fetch_add(us, Ordering::Relaxed);
    #[cfg(feature = "diagnostics")]
    blamed(why, us);
}

/// Like [`relay_wait`], for [`sender`] waiting on earlier flights to land so
/// the compare ring buffers have free room (does not touch `working`/`stood`).
fn sender_wait(done: impl Fn(&Line) -> bool) {
    let mut line = line();
    while !done(&line) {
        line = LINE_LANDED.wait(line).unwrap_or_else(|e| e.into_inner());
    }
}

/// What the thread that lands flights fetches card copies' pieces with
/// ([`relay`]): a list, a fence and an event of its own (the host's are
/// behind the submission lock), and the memory the pieces come down to.
struct RelayFetch {
    list: Prelude,
    /// With [`relay_copy`]: the card's copy queue, which `list` is for.
    queue: Option<ID3D12CommandQueue>,
    fence: ID3D12Fence,
    event: HANDLE,
    /// The last value signalled on `fence`.
    sent: u64,
    /// Buffer, mapping, bytes.
    buffer: Option<(ID3D12Resource, usize, u64)>,
    /// Pieces caught while a later flight was writing them.
    suspects: torn::Suspects,
    /// What earlier fetches brought of flights not landed yet.
    had: crate::land::Had,
}

/// The thread that lands flights ([`relay`]): as soon as the card has run
/// the first flights of the line it takes them, with what follows them,
/// and does what they left to do ([`Host::relay_land`]); else it waits for
/// the card, or for a flight. It takes neither the submission lock nor
/// anything a caller of [`Host::settle`] may hold: resetting the landed
/// lists and looking at what queues hold are left to [`late_helper`].
fn relay_worker() {
    crate::cores::keep_on_fast_cores("victory-relay");
    let Some(host) = host() else {
        return;
    };
    // SAFETY: a plain event of our own.
    let Ok(event) = (unsafe { CreateEventW(None, false, false, None) }) else {
        fail(format_args!("no event for the thread that lands submissions sent ahead (VICTORY_RELAY=1)"));
    };
    let mut fetch: Option<RelayFetch> = None;
    loop {
        let next = {
            let mut line = line();
            loop {
                if line.line.is_empty() {
                    line = RELAY_MOVED.wait(line).unwrap_or_else(|e| e.into_inner());
                    continue;
                }
                let fences: Vec<Option<u64>> = line
                    .line
                    .iter()
                    .map(|l| match l {
                        Late::Run(flight) => Some(flight.fence),
                        _ => None,
                    })
                    .collect();
                // SAFETY: a plain query.
                let completed = unsafe { host.fence.GetCompletedValue() };
                if completed == u64::MAX {
                    drop(line);
                    fail(format_args!("relay fence reported device removal"));
                }
                let n = landable(&fences, completed);
                if n == 0 {
                    // The first thing is a flight the card has not run.
                    break Err(fences[0].unwrap_or(0));
                }
                line.settling = true;
                let items: Vec<Late> = line.line.drain(..n).collect();
                line.in_hand = items
                    .iter()
                    .filter_map(|l| match l {
                        Late::Write(at, what, bytes) => Some((*at, *what, *bytes)),
                        _ => None,
                    })
                    .collect();
                line.in_hand_signals = items
                    .iter()
                    .filter_map(|l| match l {
                        Late::Signal(fence, value) => Some((fence.clone(), *value)),
                        _ => None,
                    })
                    .collect();
                if card_steps::stage() > 0 {
                    line.landing = card_steps::writers(&items);
                }
                break Ok(items);
            }
        };
        match next {
            Ok(items) => host.relay_land(items, &mut fetch),
            Err(target) => {
                let waiting = std::time::Instant::now();
                #[cfg(feature = "diagnostics")]
                let _card = crate::timeline::card_wait(Some(target));
                // SAFETY: the host's fence and this thread's event.
                unsafe { wait_host_fence(&host.fence, target, event, "relay") };
                RELAY_STATS[2].fetch_add(waiting.elapsed().as_micros() as u64, Ordering::Relaxed);
            }
        }
    }
}

/// [`relay`]: what shaders wrote to the declared ranges `back` of copies
/// in the PC's memory goes into title memory. As [`hand_back`], each byte
/// once, the pieces that differ found on several threads; but the merge is
/// `Shadow::relay_merge`, which does not write the copy, and the ranges
/// are not done with here (each flight's are, afterwards). In two steps:
/// what is to be looked through and what of it differs ([`RelayBack::look`],
/// which needs nothing that the fetch from the card's memory brings), and
/// the merge.
struct RelayBack {
    work: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
    found: Option<Vec<Vec<(usize, usize)>>>,
}

fn relay_hand_back(back: &[Declared]) -> RelayBack {
    let mut work: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> = Vec::new();
    for (shadow, declared) in back {
        if shadow.carded() {
            continue;
        }
        let mut spans: Vec<(usize, usize)> = Vec::new();
        join_ranges(&mut spans, declared.iter().copied());
        for &(from, to) in &spans {
            shadow.relay_compared(from, to - from);
        }
        work.extend(spans.into_iter().map(|(from, to)| (shadow.clone(), from, to)));
    }
    RelayBack { work, found: None }
}

impl RelayBack {
    /// Looks the ranges through, once; its time counts as `stat`.
    fn look(&mut self, stat: usize) {
        if self.work.is_empty() || self.found.is_some() {
            return;
        }
        let scanning = std::time::Instant::now();
        // Looked through without a lock: a piece that changes meanwhile (a
        // later flight writing, the title's bytes going in) is found now or
        // by that flight's landing, and the merge looks again under the
        // lock.
        self.found = Some(crate::shadow::find_all(&self.work));
        crate::land::spent(stat, scanning);
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::BackScanUs, scanning.elapsed().as_micros() as u64);
    }

    /// What differs goes into title memory.
    fn merge(mut self) {
        use crate::land;
        self.look(land::stat::SCAN);
        let Some(found) = self.found else {
            return;
        };
        let merging = std::time::Instant::now();
        let mut written: Vec<u64> = Vec::new();
        if land::on() {
            // Pieces in the same block of title memory in one job, in order.
            let pieces: Vec<(usize, usize, usize)> =
                found.iter().enumerate().flat_map(|(i, found)| found.iter().map(move |&(at, n)| (i, at, n))).collect();
            let start = |i: usize| self.work[i].0.span().0 as usize;
            let mut order: Vec<usize> = (0..pieces.len()).collect();
            order.sort_by_key(|&p| (start(pieces[p].0) + pieces[p].1) / crate::land::BLOCK);
            let cut: Vec<(usize, usize)> = order.iter().map(|&p| (start(pieces[p].0) + pieces[p].1, pieces[p].2)).collect();
            let jobs = land::jobs(&cut);
            let put: Vec<std::sync::atomic::AtomicU64> = self.work.iter().map(|_| Default::default()).collect();
            land::each(jobs.len(), &|j| {
                let working = std::time::Instant::now();
                let mut notes = land::Notes::default();
                for &p in &order[jobs[j].clone()] {
                    let (i, at, n) = pieces[p];
                    put[i].fetch_add(self.work[i].0.land_back(at, n, &mut notes), Ordering::Relaxed);
                }
                notes.flush();
                land::spent(land::stat::BACK_ALL, working);
            });
            land::count(land::stat::JOBS, jobs.len() as u64);
            written.extend(put.iter().map(|p| p.load(Ordering::Relaxed)));
        } else {
            let (mut now, mut title) = (Vec::new(), Vec::new());
            for ((shadow, ..), found) in self.work.iter().zip(found) {
                let merge = |(at, n)| shadow.relay_merge(at, n, &mut now, &mut title) as u64;
                written.push(found.into_iter().map(merge).sum());
            }
        }
        land::spent(land::stat::BACK, merging);
        for ((_, from, to), written) in self.work.iter().zip(written) {
            COPY_BACK[1].fetch_add(written, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            crate::copystat::compared(*from, to - from, written as usize);
            let _ = (from, to);
        }
    }
}

/// For the frame-rate line, with [`late`]: what the line of flights did
/// per frame since the last one.
fn late_line(frames: f64) {
    if !late() {
        return;
    }
    let s: Vec<f64> = LATE_STATS.iter().map(|s| s.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    let late_fence_met = LATE_FENCE_MET.swap(0, Ordering::Relaxed) as f64 / frames;
    tracing::info!(
        "submissions sent ahead per frame: {:.1} in {:.1} settles ({:.1} flights each time), {:.1} ms waiting for the card in them; \
         settled for: a synchronous submission or present {:.1}, the card had run them {:.1}, a wait for a memory value {:.1}, \
         title memory changed under shader writes {:.1}, title memory read {:.1} (by a buffer copy {:.1}, a fill of upload memory {:.1}, \
         a texture {:.1}), a step of ours {:.1}, {} lists in the air {:.1}, \
         bottom-of-pipe writes (VICTORY_LATE_WAIT_WRITES=0) {:.1}, a blocking fence wait {:.1}; \
         {:.1} waits for memory values met by a flight's bottom-of-pipe write, {:.1} fence signals set behind flights, \
         {:.1} cross-queue fence waits met in flight (VICTORY_LATE_FENCE_WAIT=0: wait)",
        s[0],
        s[1],
        if s[1] > 0.0 { s[11] / s[1] } else { 0.0 },
        s[12] / 1000.0,
        s[WHY_SYNC],
        s[WHY_CARD_DONE],
        s[WHY_VALUE],
        s[WHY_STALE],
        s[WHY_READ],
        s[15],
        s[16],
        s[17],
        s[WHY_RUN],
        late_most(),
        s[WHY_MOST],
        s[WHY_WRITES],
        s[WHY_FENCE],
        s[13],
        s[14],
        late_fence_met,
    );
    {
        let w: Vec<f64> = LATE_WAITED.iter().map(|w| w.swap(0, Ordering::Relaxed) as f64 / 1000.0 / frames).collect();
        tracing::info!(
            "of the waiting for the card in settles, per frame, by what settled: a synchronous submission or present {:.1} ms, \
             the card had run them {:.1}, a wait for a memory value {:.1}, title memory changed under shader writes {:.1}, \
             title memory read {:.1}, a step of ours {:.1}, lists in the air {:.1}, bottom-of-pipe writes {:.1}, a blocking fence wait {:.1}",
            w[WHY_SYNC],
            w[WHY_CARD_DONE],
            w[WHY_VALUE],
            w[WHY_STALE],
            w[WHY_READ],
            w[WHY_RUN],
            w[WHY_MOST],
            w[WHY_WRITES],
            w[WHY_FENCE],
        );
    }
    if relay() {
        let r: Vec<f64> = RELAY_STATS.iter().map(|r| r.swap(0, Ordering::Relaxed) as f64 / frames).collect();
        tracing::info!(
            "the relay per frame (VICTORY_RELAY=1): {:.1} flights landed in {:.1} landings by the thread that copies back, \
             beside the submitting thread; that thread waited {:.1} ms for the card with nothing to land and {:.1} ms for \
             fetches of card copies' pieces, and was {:.1} ms landing in all (the frame line's \"copying back\" is its time; \
             \"settles\" above are waits of other threads for it)",
            r[1],
            r[0],
            r[2] / 1000.0,
            r[3] / 1000.0,
            r[4] / 1000.0,
        );
        let idle = RELAY_IDLE_WAITS.load(Ordering::Relaxed);
        if idle > 0 {
            tracing::info!("waits for landings given up with nothing left to land: {idle} since the start");
        }
        if land_capture() {
            let c: Vec<f64> = CAPTURE_STATS
                .iter()
                .map(|c| c.swap(0, Ordering::Relaxed) as f64 / frames)
                .collect();
            tracing::info!(
                "pieces captured by the compares per frame (VICTORY_LAND_CAPTURE=1): {:.1} merged without a fetch, {:.1} MB; \
                 {:.1} found differing by a plan with slots and fetched all the same",
                c[0],
                c[1] / 1e6,
                c[2],
            );
        }
        if send::own() {
            let t: Vec<f64> = send::STATS.iter().map(|r| r.swap(0, Ordering::Relaxed) as f64 / frames).collect();
            tracing::info!(
                "bytes of submissions' own sent up per frame (VICTORY_SEND_OWN): {:.1} MB in {:.0} runs, {:.0} words in scatters; {:.2} ms \
                 taking them out of the CPU sides",
                t[0] / (1 << 20) as f64,
                t[1],
                t[2],
                t[3] / 1000.0,
            );
        }
        let t: Vec<f64> = torn::STATS.iter().map(|r| r.swap(0, Ordering::Relaxed) as f64 / frames).collect();
        if t[0] > 0.0 {
            tracing::info!(
                "fetched pieces checked per frame (VICTORY_FETCH_CHECK): {:.1}, of which {:.2} were not what their flight ended                  with (caught while a later flight was at them, or title bytes went up meanwhile); {:.2} were found whole when                  fetched again",
                t[0],
                t[1],
                t[2],
            );
        }
    }
    crate::land::log(frames);
    if place::on() {
        let t: Vec<f64> = place::STATS.iter().map(|r| r.swap(0, Ordering::Relaxed) as f64 / frames).collect();
        tracing::info!(
            "title buffer copies at their place in the lists, per frame (VICTORY_COPIES_IN_PLACE): {:.1} of {:.1} KB, {:.1} of them out              of what shaders wrote; {:.2} copies into textures out of what shaders wrote",
            t[0],
            t[1] / 1024.0,
            t[2],
            t[3],
        );
    }
    place::log_narrow(frames);
    card_steps::log(frames);
    crate::port::log(frames);
    crate::port_cbv::log(frames);
    crate::watch::port_guard_line(frames);
    crate::port_journal::line(frames);
    crate::port_rt::line(frames);
    crate::picked::log(frames);
    #[cfg(feature = "diagnostics")]
    log_blame(frames);
    if late_exact() {
        let [pages, runs, bytes] = crate::shadow::merged_stats().map(|n| n as f64 / frames);
        tracing::info!(
            "title bytes put in under flights' shader writes per frame (VICTORY_LATE_WAIT=2): {pages:.0} pages looked at, \
             {runs:.0} changed runs, {:.2} MB",
            bytes / (1 << 20) as f64
        );
    }
}

pub(crate) mod aside;
pub(crate) mod awake;
mod card_steps;
mod cardwait;
pub(crate) mod indirects;
mod lazy;
#[cfg(feature = "diagnostics")]
mod panel;
pub(crate) mod place;
pub(crate) mod present_aside;
mod send;
pub(crate) use send::{goes_as_words, words_under};
#[cfg(feature = "diagnostics")]
pub(crate) mod spans;
mod torn;
#[cfg(feature = "diagnostics")]
mod traffic;
pub(crate) mod upcheck;
mod uav_pool;
mod upq;
#[cfg(feature = "diagnostics")]
pub(crate) mod rtstamps;
#[cfg(feature = "diagnostics")]
mod stamps;
#[cfg(feature = "diagnostics")]
pub(crate) use stamps::{timeline_ready, timeline_restart, timeline_stamps};

#[cfg(test)]
mod late_tests {
    use super::{continues, join_ranges, touches};

    /// Copies join only when both ends continue and the whole does not
    /// overlap itself.
    #[test]
    fn copies_join_only_end_to_end_and_apart() {
        // (destination, source, bytes)
        assert!(continues((1000, 5000, 16), (1016, 5016, 32)));
        assert!(continues((5000, 1000, 16), (5016, 1016, 32)));
        // A gap, or only one side continues.
        assert!(!continues((1000, 5000, 16), (1020, 5016, 32)));
        assert!(!continues((1000, 5000, 16), (1016, 5020, 32)));
        assert!(!continues((1000, 5000, 16), (1000, 5000, 16)));
        // Together they would overlap: the second reads what the first wrote.
        assert!(!continues((1000, 1016, 16), (1016, 1032, 16)));
        assert!(!continues((1016, 1000, 16), (1032, 1016, 16)));
        // They touch without overlapping.
        assert!(continues((1000, 1032, 16), (1016, 1048, 16)));
        assert!(!continues((usize::MAX - 8, 0, 8), (0, 8, 8)));
    }

    /// Ranges are found by what they hold, not by where they start, and a
    /// range that only touches another's end does not touch it.
    #[test]
    fn card_ring_wraps_and_reclaims_fifo_and_out_of_order() {
        let mut ring = super::CardRing::new(1000);
        assert_eq!(ring.free_contiguous(), 1000);
        // Allocate 3 plans reaching near the end of the ring.
        assert_eq!(ring.prepare_plan(200), (0, 1000));
        ring.commit(1, 0, 350);
        assert_eq!(ring.prepare_plan(200), (350, 1000));
        ring.commit(2, 350, 700);
        assert_eq!(ring.prepare_plan(200), (700, 1000));
        ring.commit(3, 700, 900);
        assert_eq!(ring.free_contiguous(), 100);

        // Releasing plan 1 frees [0, 350); remaining tail (100) < wrap_min (200)
        // and head (350) > 100, so the next plan wraps cleanly to [0, 350).
        ring.release(1);
        assert_eq!(ring.free_contiguous(), 350);
        assert_eq!(ring.prepare_plan(200), (0, 350));
        ring.commit(4, 0, 200);
        assert_eq!(ring.free_contiguous(), 150);
        assert_eq!(ring.prepare_plan(200), (200, 350));

        // Out-of-order release of plan 3 does not advance head past live plan 2.
        ring.release(3);
        assert_eq!(ring.free_contiguous(), 150);
        // Releasing plan 2 reclaims both 2 and 3, leaving only plan 4 [0, 200).
        ring.release(2);
        assert_eq!(ring.free_contiguous(), 800);
        assert_eq!(ring.prepare_plan(200), (200, 1000));
        // Empty commits do not push spans; releasing plan 4 resets tail to 0.
        ring.commit(5, 200, 200);
        ring.release(5);
        ring.release(4);
        assert_eq!(ring.free_contiguous(), 1000);
        assert_eq!(ring.prepare_plan(200), (0, 1000));
    }

    #[test]
    fn ranges_touch_where_they_overlap() {
        let mut ranges = Vec::new();
        join_ranges(&mut ranges, [(40, 50), (10, 20), (20, 25), (45, 60), (7, 7)]);
        assert_eq!(ranges, [(10, 25), (40, 60)]);
        join_ranges(&mut ranges, [(25, 40)]);
        assert_eq!(ranges, [(10, 60)]);
        let ranges = [(10usize, 25usize), (40, 60), (100, 101)];
        for (from, to, hit) in [
            (0, 10, false),
            (0, 11, true),
            (24, 25, true),
            (25, 40, false),
            (25, 41, true),
            (59, 200, true),
            (60, 100, false),
            (100, 101, true),
            (101, 500, false),
            (30, 30, false),
            (50, 50, false),
        ] {
            assert_eq!(touches(&ranges, from, to), hit, "{from}..{to}");
        }
        assert!(!touches(&[], 0, usize::MAX));
    }
}

/// Whether a title buffer copy that continues the one recorded before it
/// in its list becomes one step with it (`VICTORY_JOIN_COPIES=1`; off by
/// default).
///
/// Each copy is done at submission through the kernel, which reports a
/// page that is not there instead of faulting (`copy_mapped`), tells the
/// write watch and the guards, and ends the refreshes gathered so far: a
/// call into the kernel for some 480 bytes, 14,042 times a frame in run 86
/// (6.8 MB; "moves 19 ms" with the refreshes' own reads). How many of them
/// continue the one before is counted either way and said on its own line
/// with the frame rate; the switch is worth that many kernel calls.
///
/// Joined, the same bytes move: [`continues`] joins only copies whose
/// ranges, taken together, do not overlap, and nothing is recorded between
/// two steps that follow each other. What differs: a page that is not
/// mapped now fails the joined copy as a whole (it then goes page by page,
/// zeros for what cannot be read, as a single copy does), where before
/// only the copy that held it did.
fn join_copies() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_JOIN_COPIES").is_some_and(|v| v == "1"))
}

/// Since the last frame-rate line: title buffer copies recorded, and those
/// that continue the one before ([`join_copies`]).
static COPIES_JOINED: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Whether the copy `next` (destination, source, bytes) goes on exactly
/// where `last` ended, source and destination both, and the two as one do
/// not overlap (source over destination): then one copy of both moves the
/// bytes the two would move in turn.
fn continues(last: (usize, usize, usize), next: (usize, usize, usize)) -> bool {
    let ((d, s, n), (dst, src, len)) = (last, next);
    let Some(all) = n.checked_add(len) else {
        return false;
    };
    d.checked_add(n) == Some(dst)
        && s.checked_add(n) == Some(src)
        && (d.checked_add(all).is_some_and(|end| end <= s) || s.checked_add(all).is_some_and(|end| end <= d))
}

/// See [`HostList::defer_gpu_write`].
fn declare_once() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_DECLARE_ONCE").map_or(true, |v| v != "0"))
}

/// The walls trace (`VICTORY_WALLS_TRACE=1` or `2`; off by default): log
/// lines that say what the title's CPU was given while it decided whether
/// the camera is in a room. The values of the small read-backs
/// ([`read_backs`]), the frame's main pass by scissor rectangle with its
/// culling dispatches (`draw.rs`, `walls_census`), the shader-written
/// buffers merged into title memory (`shadow.rs`, `walls_merged`), host
/// copies found stale after their refresh (`shadow.rs`; only with
/// `VICTORY_REFRESH_CHECK=1` as well: it costs about 100 ms a frame), and, in the
/// runtime, the read requests that fail (with 2: every request).
pub(crate) fn walls_trace() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WALLS_TRACE").is_some_and(|v| v == "1" || v == "2"))
}

/// After `list` has run: the texels its read-backs copied into host
/// buffers of ours go to the title's memory (`HostList::defer_read_back`).
///
/// A submission that is waited for did this itself. One sent ahead
/// ([`late`]) did not, at any stage: the flights' lists were settled
/// without it, so the title read a buffer nobody wrote, as before read-backs
/// were made (the exposure metering's two small float targets, every frame).
fn read_backs(list: &HostList) {
    // Textures shaders wrote that the title reads on the CPU
    // ([`crate::texback`]).
    for back in &list.deferred().texture_backs {
        crate::texback::land(back);
    }
    for (buffer, at, shape) in &list.deferred().backs {
        let mut data = std::ptr::null_mut();
        // SAFETY: a read-back buffer of ours, written by the list that has
        // run; the title's destination holds every slice and row (checked when
        // the copy was recorded).
        unsafe {
            if buffer.Map(0, None, Some(&mut data)).is_ok() && !data.is_null() {
                let from = data.cast::<u8>().cast_const();
                let host_pitch = shape.row.next_multiple_of(256);
                let host_slice = shape.rows * host_pitch;
                for slice in 0..shape.depth {
                    let src_slice = from.add(slice * host_slice);
                    let dst_slice = (*at as *mut u8).add(slice * shape.slice_pitch);
                    for line in 0..shape.rows {
                        std::ptr::copy_nonoverlapping(
                            src_slice.add(line * host_pitch),
                            dst_slice.add(line * shape.pitch),
                            shape.row,
                        );
                    }
                }
                // The walls trace: what the title is handed (one row of at
                // most 24 values: its 5x1 and 1x1 float targets).
                if walls_trace() && shape.depth == 1 && shape.rows == 1 && shape.row <= 96 {
                    let mut values = [0f32; 24];
                    std::ptr::copy_nonoverlapping(from, values.as_mut_ptr().cast::<u8>(), shape.row & !3);
                    tracing::info!(
                        frame = crate::frame::current(),
                        to = format_args!("{:#x}", *at),
                        bytes = shape.row,
                        values = ?&values[..shape.row / 4],
                        "walls trace: a read-back lands in title memory"
                    );
                }
                buffer.Unmap(0, None);
            }
        }
    }
}

/// After the card ran what declared `back`: what shaders wrote there goes
/// into title memory, and the ranges are done with.
fn hand_back(back: &[Declared]) {
    if crate::shadow::wide_back() {
        // Every range first (the pieces that differ, found on several
        // threads), then the merges, in order, as below.
        let mut work: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> = Vec::new();
        for (shadow, declared) in back {
            if shadow.carded() {
                continue;
            }
            let mut sorted = declared.clone();
            sorted.sort_unstable();
            let mut spans: Vec<(usize, usize)> = Vec::new();
            for (from, to) in sorted {
                match spans.last_mut() {
                    Some(last) if from <= last.1 => last.1 = last.1.max(to),
                    _ => spans.push((from, to)),
                }
            }
            work.extend(spans.into_iter().map(|(from, to)| (shadow.clone(), from, to)));
        }
        #[cfg(feature = "diagnostics")]
        let scanning = std::time::Instant::now();
        let found = crate::shadow::find_all(&work);
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::BackScanUs, scanning.elapsed().as_micros() as u64);
        for ((shadow, from, to), found) in work.iter().zip(found) {
            let written = shadow.copy_back_with(*from, to - from, Some(found));
            COPY_BACK[1].fetch_add(written as u64, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            crate::copystat::compared(*from, to - from, written);
        }
        for (shadow, declared) in back {
            shadow.copy_back_done(declared);
        }
        return;
    }
    for (shadow, declared) in back {
        if shadow.carded() {
            // Done before (`Host::card_back`).
            shadow.copy_back_done(declared);
            continue;
        }
        // Each byte compared once: the world declares dozens of views
        // of its 174 MB heap that overlap almost entirely, and comparing
        // every one whole was gigabytes a frame (0.3-0.5 s) for the few
        // MB shaders wrote. Only ranges that overlap or touch are
        // joined: what lies between two was not given to shaders (the
        // snapshot does not hold it).
        let mut sorted = declared.clone();
        sorted.sort_unstable();
        let mut spans: Vec<(usize, usize)> = Vec::new();
        for (from, to) in sorted {
            match spans.last_mut() {
                Some(last) if from <= last.1 => last.1 = last.1.max(to),
                _ => spans.push((from, to)),
            }
        }
        for (from, to) in spans {
            let written = shadow.copy_back(from, to - from);
            COPY_BACK[1].fetch_add(written as u64, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            crate::copystat::compared(from, to - from, written);
        }
        shadow.copy_back_done(declared);
    }
}

impl Host {
    /// Whether the host GPU supports Shader Model 6.6 (directly-indexed heaps).
    #[cfg(test)]
    pub(crate) fn shader_model_6_6(&self) -> bool {
        has_shader_model_6_6(&self.device)
    }

    /// Whether the host runs mesh shaders at shader model 6.6 (translated
    /// mesh shaders need both); logged once.
    pub(crate) fn mesh_shaders(&self) -> bool {
        static MESH: OnceLock<bool> = OnceLock::new();
        *MESH.get_or_init(|| {
            let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS7::default();
            let mut model = D3D12_FEATURE_DATA_SHADER_MODEL {
                HighestShaderModel: D3D_SHADER_MODEL_6_6,
            };
            // SAFETY: each query writes its own structure of the given size.
            let ok = unsafe {
                self.device
                    .CheckFeatureSupport(
                        D3D12_FEATURE_D3D12_OPTIONS7,
                        (&raw mut options).cast(),
                        size_of_val(&options) as u32,
                    )
                    .is_ok()
                    && self
                        .device
                        .CheckFeatureSupport(
                            D3D12_FEATURE_SHADER_MODEL,
                            (&raw mut model).cast(),
                            size_of_val(&model) as u32,
                        )
                        .is_ok()
            };
            let mesh = ok
                && options.MeshShaderTier != D3D12_MESH_SHADER_TIER_NOT_SUPPORTED
                && model.HighestShaderModel.0 >= D3D_SHADER_MODEL_6_6.0;
            tracing::info!(mesh, "host mesh shader support");
            mesh
        })
    }

    /// Whether the host is running on a software adapter (WARP).
    pub(crate) fn is_software(&self) -> bool {
        static SOFTWARE: OnceLock<bool> = OnceLock::new();
        *SOFTWARE.get_or_init(|| {
            if let Some(adapter) = &self.adapter
                && let Ok(desc) = unsafe { adapter.GetDesc() }
            {
                return desc.VendorId == 0x1414;
            }
            false
        })
    }

    /// Whether the host GPU supports the depth bounds test; logged once.
    pub(crate) fn depth_bounds(&self) -> bool {
        static BOUNDS: OnceLock<bool> = OnceLock::new();
        *BOUNDS.get_or_init(|| {
            let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS2::default();
            // SAFETY: writes `options` of the given size.
            let ok = unsafe {
                self.device
                    .CheckFeatureSupport(
                        D3D12_FEATURE_D3D12_OPTIONS2,
                        (&raw mut options).cast(),
                        size_of_val(&options) as u32,
                    )
                    .is_ok()
            };
            let supported = ok && options.DepthBoundsTestSupported.as_bool() && !self.is_software();
            tracing::info!(supported, "host depth bounds support");
            supported
        })
    }

    /// A new list, open for recording.
    pub(crate) fn new_list(&self) -> windows::core::Result<HostList> {
        #[cfg(feature = "diagnostics")]
        let started = std::time::Instant::now();
        #[cfg(feature = "diagnostics")]
        let before = private_bytes();
        let list = self.make_list();
        LISTS[0].fetch_add(1, Ordering::Relaxed);
        // (May shrink while a list is made, on another thread's account:
        // added as it is, the sum is what counts.)
        #[cfg(feature = "diagnostics")]
        LISTS[2].fetch_add(private_bytes().wrapping_sub(before), Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        {
            use crate::copystat::{C, add};
            add(C::HostLists, 1);
            add(C::HostListNs, started.elapsed().as_nanos() as u64);
        }
        list
    }

    /// An allocator and a closed list for a prelude.
    fn make_prelude(&self) -> Option<Prelude> {
        // SAFETY: plain object creation.
        let made: windows::core::Result<Prelude> = unsafe {
            (|| {
                let allocator: ID3D12CommandAllocator =
                    self.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
                let list: ID3D12GraphicsCommandList =
                    self.device
                        .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
                list.Close()?;
                Ok((allocator, list))
            })()
        };
        LISTS[1].fetch_add(1, Ordering::Relaxed);
        match made {
            Ok(prelude) => Some(prelude),
            Err(e) => {
                tracing::warn!(error = %e, "no host list for a prelude");
                None
            }
        }
    }

    /// Ticks per second of the host direct queue's GPU timestamp clock.
    pub(crate) fn timestamp_frequency(&self) -> u64 {
        // SAFETY: plain queue property query.
        unsafe { self.queue.GetTimestampFrequency() }.unwrap_or(0)
    }

    fn make_list(&self) -> windows::core::Result<HostList> {
        // SAFETY: plain object creation.
        unsafe {
            let allocator: ID3D12CommandAllocator = self
                .device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
            let list: ID3D12GraphicsCommandList = self.device.CreateCommandList(
                0,
                D3D12_COMMAND_LIST_TYPE_DIRECT,
                &allocator,
                None,
            )?;
            let prelude = Mutex::new(if !lazy_prelude() && !prelude_pool() {
                self.make_prelude()
            } else {
                None
            });
            #[cfg(feature = "diagnostics")]
            let notes = std::sync::Arc::<Mutex<Vec<Note>>>::default();
            let pipelines = std::sync::Arc::<Mutex<std::collections::BTreeSet<String>>>::default();
            #[cfg(feature = "diagnostics")]
            let indirects = indirects::Shared::default();
            #[cfg(feature = "diagnostics")]
            if dred_on() || dred_light() {
                static NUMBER: AtomicU32 = AtomicU32::new(0);
                let number = NUMBER.fetch_add(1, Ordering::Relaxed);
                name(&list, || format!("victory host list {number}"));
                let mut all = LIST_NOTES.lock().unwrap_or_else(|e| e.into_inner());
                if number.is_multiple_of(256) {
                    all.retain(|_, l| l.0.strong_count() > 0);
                }
                all.insert(
                    number,
                    (
                        std::sync::Arc::downgrade(&notes),
                        std::sync::Arc::downgrade(&pipelines),
                        std::sync::Arc::downgrade(&indirects),
                    ),
                );
            }
            let list1 = list.cast::<ID3D12GraphicsCommandList1>().ok();
            let list2 = list.cast::<ID3D12GraphicsCommandList2>().ok();
            let list6 = list.cast::<ID3D12GraphicsCommandList6>().ok();
            let list7 = list.cast::<ID3D12GraphicsCommandList7>().ok();
            let meter = crate::cardmeter::begin(&list, crate::cardmeter::Kind::Lists).raw();
            Ok(HostList {
                dirty: std::sync::atomic::AtomicU16::new(0),
                allocator: Mutex::new((allocator, now_ms())),
                list,
                list1,
                list2,
                list6,
                list7,
                deferred: Mutex::default(),
                scratch: Mutex::default(),
                card_scratch: Mutex::default(),
                states: Mutex::default(),
                twins: Mutex::default(),
                twins_writing: AtomicBool::new(false),
                has_twins: AtomicBool::new(false),
                has_prelude_uploads: AtomicBool::new(false),
                has_placed: AtomicBool::new(false),
                has_direct_barrier: AtomicBool::new(false),
                prelude,
                pipelines,
                #[cfg(feature = "diagnostics")]
                indirects,
                budget: OnceLock::new(),
                card_budget: OnceLock::new(),
                indirect_args: Mutex::default(),
                batch_args: Mutex::default(),
                coming: Mutex::default(),
                epoch: std::sync::atomic::AtomicU64::new(next_epoch()),
                buf_epoch: std::sync::atomic::AtomicU64::new(next_epoch()),
                reset_gen: std::sync::atomic::AtomicU64::new(1),
                upscale: std::sync::atomic::AtomicU64::new(0),
                hudless: std::sync::atomic::AtomicU64::new(0),
                title_calls: std::sync::atomic::AtomicU64::new(0),
                indirect_run: Mutex::default(),
                queries: Mutex::default(),
                meter: AtomicU32::new(meter),
                pipeline_meter: AtomicU32::new(crate::cardmeter::Span::NONE.raw()),
                holding: AtomicBool::new(false),
                left_open: [std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0)],
                _alive: Counted::new(),
                #[cfg(feature = "diagnostics")]
                notes,
                #[cfg(feature = "diagnostics")]
                stamps: OnceLock::new(),
            })
        }
    }

    /// The card's clock ([`CARD_CLOCK_US`]), made at the first send.
    fn card_clock(&self) -> Option<&'static CardClock> {
        static CLOCK: OnceLock<Option<CardClock>> = OnceLock::new();
        static WATCH: std::sync::Once = std::sync::Once::new();
        let clock = CLOCK
            .get_or_init(|| {
                // SAFETY: a plain fence on our device.
                let fence = unsafe { self.device.CreateFence::<ID3D12Fence>(0, D3D12_FENCE_FLAG_NONE) }.ok()?;
                Some(CardClock {
                    fence,
                    state: Mutex::new((0, None)),
                    sent: std::sync::Condvar::new(),
                })
            })
            .as_ref()?;
        WATCH.call_once(|| {
            if let Err(e) = std::thread::Builder::new().name("victory-card-clock".into()).spawn(move || card_clock_watch(clock)) {
                tracing::warn!(error = %e, "no thread for the card's clock: the frame line's idle times stay 0");
            }
        });
        Some(clock)
    }

    /// Lists of ours just went to the queue: the clock's signal goes
    /// behind them, and an idle stretch of the card, if one was under way,
    /// ends here ([`CARD_CLOCK_US`]).
    fn card_sent(&self) {
        let Some(clock) = self.card_clock() else {
            return;
        };
        let mut state = clock.state.lock().unwrap_or_else(|e| e.into_inner());
        state.0 += 1;
        // SAFETY: our queue and the clock's fence.
        let _ = unsafe { self.queue.Signal(&clock.fence, state.0) };
        if let Some((since, worked_then)) = state.1.take() {
            CARD_CLOCK_US[0].fetch_add(since.elapsed().as_micros() as u64, Ordering::Relaxed);
            CARD_CLOCK_US[1].fetch_add(worked().saturating_sub(worked_then), Ordering::Relaxed);
        }
        drop(state);
        clock.sent.notify_one();
    }

    /// Whether the host has what copies in the card's memory need (three
    /// lists and the compare); made at the first ask. A copy goes to the
    /// card's memory only if it has.
    pub(crate) fn card_ready(&self) -> bool {
        static READY: OnceLock<bool> = OnceLock::new();
        *READY.get_or_init(|| match self.make_card_work() {
            Ok(work) => {
                *CARD_WORK.lock().unwrap_or_else(|e| e.into_inner()) = Some(work);
                true
            }
            Err(e) => {
                tracing::warn!(error = %e, "no host copies in the card's memory: the compare could not be made");
                false
            }
        })
    }

    fn make_card_work(&self) -> windows::core::Result<CardWork> {
        let code = compile(CARD_COMPARE, windows::core::s!("main"), windows::core::s!("cs_5_1"))?;
        let batch_code = compile(CARD_COMPARE_BATCH, windows::core::s!("main"), windows::core::s!("cs_5_1"))?;
        let list = || self.make_prelude().ok_or_else(windows::core::Error::empty);
        // 4 MiB of results: 1,048,576 pieces (~200 frames of FIFO ring headroom).
        // Twice that (8 MiB = 1,048,576 entries) for `[piece, out_at_bytes]` batch jobs.
        const RESULTS: u64 = 4 << 20;
        const JOBS: u64 = RESULTS * 2;
        let (differs, data) = self.shared_buffer(RESULTS).ok_or_else(windows::core::Error::empty)?;
        name(&differs, || "card compare results".into());
        let (jobs, jobs_data) = self.upload_buffer(JOBS).ok_or_else(windows::core::Error::empty)?;
        name(&jobs, || "card compare batch jobs".into());
        // Optional inline capture shader + buffers (`VICTORY_LAND_CAPTURE=1`).
        let capture = if land_capture() {
            let cap_bytes = land_capture_bytes() / CAPTURE_SLOT * CAPTURE_SLOT;
            let slots_bytes = RESULTS + u64::from(CAPTURE_COUNTERS) * 4;
            match (
                compile(CARD_COMPARE_CAPTURE, windows::core::s!("main"), windows::core::s!("cs_5_1")),
                self.shared_buffer(slots_bytes),
                self.shared_buffer(cap_bytes),
            ) {
                (Ok(cap_code), Some((slots, slots_data)), Some((cap_buf, cap_data))) => {
                    name(&slots, || "card compare capture slots".into());
                    name(&cap_buf, || "card compare capture".into());
                    // SAFETY: `cap_code` is compiled shader bytecode with its embedded root signature.
                    let made = unsafe {
                        let cap_root: ID3D12RootSignature = self.device.CreateRootSignature(0, &cap_code)?;
                        let cap_pso: ID3D12PipelineState =
                            self.device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                                pRootSignature: std::mem::transmute_copy(&cap_root),
                                CS: D3D12_SHADER_BYTECODE {
                                    pShaderBytecode: cap_code.as_ptr().cast(),
                                    BytecodeLength: cap_code.len(),
                                },
                                ..Default::default()
                            })?;
                        Ok::<_, windows::core::Error>((cap_root, cap_pso))
                    };
                    match made {
                        Ok((cap_root, cap_pso)) => Some(CardCapture {
                            root: cap_root,
                            pso: cap_pso,
                            slots: (slots, slots_data as usize, slots_bytes),
                            capture: (cap_buf, cap_data as usize, cap_bytes),
                            ring: CaptureRing::default(),
                            counter: 0,
                        }),
                        Err(e) => {
                            tracing::warn!(error = %e, "card compare capture pipeline could not be created (VICTORY_LAND_CAPTURE): pieces are fetched as before");
                            None
                        }
                    }
                }
                (Err(e), _, _) => {
                    tracing::warn!(error = %e, "card compare capture shader could not be compiled (VICTORY_LAND_CAPTURE): pieces are fetched as before");
                    None
                }
                _ => {
                    tracing::warn!(bytes = cap_bytes, "no memory for the compare's capture (VICTORY_LAND_CAPTURE): pieces are fetched as before");
                    None
                }
            }
        } else {
            None
        };
        // SAFETY: the compiled bytecodes are ours; each root signature is
        // embedded inside its shader.
        unsafe {
            let root: ID3D12RootSignature = self.device.CreateRootSignature(0, &code)?;
            let pso: ID3D12PipelineState = self.device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: code.as_ptr().cast(),
                    BytecodeLength: code.len(),
                },
                ..Default::default()
            })?;
            let batch_root: ID3D12RootSignature = self.device.CreateRootSignature(0, &batch_code)?;
            let batch_pso: ID3D12PipelineState =
                self.device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&batch_root),
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: batch_code.as_ptr().cast(),
                        BytecodeLength: batch_code.len(),
                    },
                    ..Default::default()
                })?;
            #[cfg(feature = "diagnostics")]
            name(&pso, || crate::replay::play::COMPARE.into());
            Ok(CardWork {
                sync: vec![list()?],
                check: vec![list()?],
                fetch: list()?,
                root,
                pso,
                batch_root,
                batch_pso,
                jobs: (jobs, jobs_data as usize, JOBS),
                differs: (differs, data as usize, RESULTS),
                fetched: None,
                differs_ring: CardRing::new((RESULTS / 4) as u32),
                jobs_ring: CardRing::new((JOBS / 8) as u32),
                next_ring_id: 0,
                out: 0,
                capture,
            })
        }
    }

    /// Before a submission's lists run, for copies in the card's memory
    /// ([`crate::shadow::cards`]): what changed on their CPU side since
    /// the last submission goes to their card side (a list of ours, run
    /// now; the submission's lists follow it on the queue), and the ranges
    /// this submission's shaders may write get a compare to run after its
    /// lists. `None` if there is nothing to do.
    ///
    /// `flown`: the submission is sent ahead with [`relay`]. Its compare
    /// then stores the hashes it makes (see [`flagged_pieces`] and
    /// `relay`).
    /// `picked`: ranges that may be written too, and ranges to look at
    /// (`crate::picked`).
    fn card_before(&self, declared: &[Declared], picked: &crate::picked::Ranges, flown: bool) -> Option<CardBefore> {
        if !crate::shadow::cards() {
            return None;
        }
        let card_declared = if crate::picked::lands() && !picked.written.is_empty() {
            let owned: Vec<Declared> = declared.iter().filter(|(shadow, _)| shadow.carded()).cloned().collect();
            CardDeclared::Owned(crate::picked::with(owned, &picked.written))
        } else {
            CardDeclared::Borrowed(declared)
        };
        let looked = CardLooked::Borrowed(&picked.looked);
        // With the relay: the order of the queue is held from here until
        // `sync_cmd` is queued in `Host::submit`, and the taking is numbered.
        let mut order = relay().then(|| QUEUE_ORDER.lock().unwrap_or_else(|e| e.into_inner()));
        let take = self.card_take_prepared(card_declared, looked, order.as_deref_mut())?;
        self.card_record(take, order, flown)
    }

    /// First half of [`Host::card_before`] (runs under the submission lock on
    /// the preparing lane): snapshots dirty CPU ranges (`send::take`) and
    /// allocates `before` hash buffers without holding `CARD_WORK`.
    fn card_take(&self, declared: &[Declared], picked: &crate::picked::Ranges, order: Option<&mut u64>) -> Option<CardTake<'static>> {
        if !crate::shadow::cards() {
            return None;
        }
        // The ranges this submission's shaders may write, per copy.
        let owned: Vec<Declared> = declared.iter().filter(|(shadow, _)| shadow.carded()).cloned().collect();
        let owned = if crate::picked::lands() && !picked.written.is_empty() {
            crate::picked::with(owned, &picked.written)
        } else {
            owned
        };
        let card_declared = CardDeclared::Owned(owned);
        // (Of a copy with a declared range here, that says it.)
        let looked = if picked.looked.is_empty() {
            CardLooked::Owned(Vec::new())
        } else {
            CardLooked::Owned(
                picked.looked.iter().filter(|l| !card_declared.contains_shadow(&l.0)).cloned().collect(),
            )
        };
        self.card_take_prepared(card_declared, looked, order)
    }

    fn card_take_prepared<'a>(
        &self,
        declared: CardDeclared<'a>,
        looked: CardLooked<'a>,
        order: Option<&mut u64>,
    ) -> Option<CardTake<'a>> {
        use std::sync::Arc;
        let sent_as = match order {
            Some(order) => {
                *order += 1;
                *order
            }
            None => 0,
        };
        let dirty_began = std::time::Instant::now();
        let gathering = crate::timeline::span("copies in the card's memory: what changed");
        let mut dirty = crate::shadow::card_dirty(sent_as);
        gathering.end();
        CARD_SPLIT[0].fetch_add(dirty_began.elapsed().as_nanos() as u64, Ordering::Relaxed);
        if declared.is_empty() && dirty.is_empty() && looked.is_empty(&declared) {
            return None;
        }
        if !self.card_ready() {
            return None;
        }
        // A copy whose shader writes are declared for the first time gets
        // its bytes from before, whole.
        let mut whole: Vec<Arc<crate::shadow::Shadow>> = Vec::new();
        for shadow in declared.iter().map(|d| &d.0).chain(looked.iter(&declared).map(|l| &l.0)) {
            if shadow.card_make_before(|size| {
                let before = self.uav_buffer(crate::shadow::card_hash_bytes(size))?;
                name(&before, || "title buffer on the card, hashes of its pieces".into());
                Some(before)
            }) {
                whole.push(shadow.clone());
                if !dirty.iter().any(|(s, _)| Arc::ptr_eq(s, shadow)) {
                    dirty.push((shadow.clone(), Vec::new()));
                }
            }
        }
        // The bytes as they are now, whatever later submissions put there.
        let taking = crate::timeline::span("copies in the card's memory: taken");
        let own = if send::own() { send::take(self, &dirty) } else { None };
        taking.end();
        Some(CardTake {
            declared,
            looked,
            sent_as,
            dirty,
            whole,
            own,
        })
    }

    /// Second half of [`Host::card_before`] (runs on the preparing lane or on
    /// [`sender`] under [`split_send`]): records `sync` (uploads + rehash) and
    /// `check` (shader-write compare) command lists under `CARD_WORK`.
    fn card_record(
        &self,
        take: CardTake<'_>,
        mut order: Option<std::sync::MutexGuard<'static, u64>>,
        flown: bool,
    ) -> Option<CardBefore> {
        use std::sync::Arc;
        let CardTake {
            declared,
            looked,
            sent_as,
            dirty,
            whole,
            own,
        } = take;
        let mut work = CARD_WORK.lock().unwrap_or_else(|e| e.into_inner());
        let work = work.as_mut()?;
        let mut used: Vec<(bool, Prelude)> = Vec::new();
        let mut looks = None;
        let mut upload_slot = None;
        let mut sync_cmd: Option<ID3D12CommandList> = None;
        // Reserve FIFO ring windows for this plan's `differs` and `jobs` writes.
        work.next_ring_id = work.next_ring_id.wrapping_add(1);
        let ring_id = work.next_ring_id;
        let differs_wrap = work.differs_ring.cap / 8;
        let jobs_wrap = work.jobs_ring.cap / 8;
        let (differs_start, differs_limit) = work.differs_ring.prepare_plan(differs_wrap);
        let (jobs_start, jobs_limit) = work.jobs_ring.prepare_plan(jobs_wrap);
        let mut jobs_cursor = jobs_start;
        let synced_shadows: Vec<Arc<crate::shadow::Shadow>> = dirty.iter().map(|(s, _)| s.clone()).collect();
        if !dirty.is_empty() {
            let sync_began = std::time::Instant::now();
            let Some(sync) = work.sync.pop().or_else(|| self.make_prelude()) else {
                fail(format_args!("no host list to bring host copies in the card's memory up to date"));
            };
            let _recording = crate::timeline::span("copies in the card's memory: the list");
            let (allocator, list) = &sync;
            // SAFETY: the list's last run finished (it ran ahead of a
            // submission that was waited for, and came back after that);
            // live buffers, and the ranges lie in them.
            let recorded = unsafe {
                (|| -> windows::core::Result<ID3D12CommandList> {
                    allocator.Reset()?;
                    list.Reset(allocator, None)?;
                    let timed = crate::cardmeter::begin(list, crate::cardmeter::Kind::Sync);
                    if upcheck::on() {
                        looks = upcheck::record(self, list, &dirty);
                    }
                    // Every copy first, then one barrier call, then every
                    // pass: a wait between each copy and its pass had the
                    // card do them one after the other.
                    let mut sent = Vec::new();
                    let mut transitioned = Vec::new();
                    if let Some(own) = &own {
                        // Only the private snapshot is immutable for the entire
                        // asynchronous transfer. Keep shared staging on DIRECT.
                        if upq::on() && looks.is_none() {
                            let (source, used_bytes) = own.source();
                            if upq::wants(used_bytes) {
                                upload_slot = upq::send(self, &self.queue, source, used_bytes);
                                if upload_slot.is_none() && used_bytes != 0 {
                                    upq::fallback();
                                }
                            }
                        }
                        own.record(
                            self,
                            list,
                            &dirty,
                            |shadow| looks.as_ref().is_some_and(|l| l.hold(shadow)),
                            upload_slot.as_ref().and_then(upq::Slot::bounce),
                        );
                    }
                    for (shadow, ranges) in &dirty {
                        if own.is_none() {
                            let Some((staging, before, _)) = shadow.card_sides() else {
                                continue;
                            };
                            for &(a, b) in ranges {
                                list.CopyBufferRegion(&shadow.buffer, a as u64, staging, a as u64, (b - a) as u64);
                            }
                            if before.is_some() && !ranges.is_empty() {
                                let raw = shadow.buffer.as_raw();
                                if !transitioned.contains(&raw) {
                                    transitioned.push(raw);
                                    sent.push(transition(
                                        &shadow.buffer,
                                        D3D12_RESOURCE_STATE_COPY_DEST,
                                        D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                                    ));
                                }
                            }
                        }
                        let bytes: u64 = ranges.iter().map(|&(a, b)| (b - a) as u64).sum();
                        crate::shadow::CARD_STATS[0].fetch_add(bytes, Ordering::Relaxed);
                        crate::shadow::CARD_STATS[1].fetch_add(ranges.len() as u64, Ordering::Relaxed);
                        #[cfg(feature = "diagnostics")]
                        traffic::moved(traffic::UP, shadow.span(), ranges.iter().copied());
                    }
                    if !sent.is_empty() {
                        list.ResourceBarrier(&sent);
                    }
                    let batch_enabled = card_batch();
                    let differs_gpu = work.differs.0.GetGPUVirtualAddress();
                    let jobs_gpu = work.jobs.0.GetGPUVirtualAddress();
                    let mut bound_batch: Option<bool> = None;
                    for (shadow, ranges) in &dirty {
                        let (Some(before_gpu), size) = (shadow.card_before_gpu(), shadow.card_hash_size()) else {
                            continue;
                        };
                        let joins = rehash_runs() || own.is_some();
                        let is_whole = whole.iter().any(|s| Arc::ptr_eq(s, shadow));
                        let runs: Vec<crate::shadow::CardSpan> = if is_whole {
                            vec![shadow.card_run(0, usize::MAX)]
                        } else {
                            let mut runs: Vec<crate::shadow::CardSpan> = Vec::new();
                            for run in ranges.iter().map(|&(a, b)| shadow.card_run(a, b)) {
                                match runs.last_mut() {
                                    Some(last) if joins && (last.first, last.pieces) == (run.first, run.pieces) => {
                                        last.to = last.to.max(run.to)
                                    }
                                    _ => runs.push(run),
                                }
                            }
                            runs
                        };
                        let runs = if joins { crate::shadow::joined_piece_runs(runs) } else { runs };
                        let runs = if lazy::on(shadow) && !is_whole { lazy::hold_back(shadow, runs) } else { runs };
                        if runs.is_empty() {
                            continue;
                        }
                        let total_pieces_u64: u64 = runs.iter().map(|r| u64::from(r.pieces)).sum();
                        if total_pieces_u64 == 0 {
                            continue;
                        }
                        CARD_PASSES[1].fetch_add(total_pieces_u64, Ordering::Relaxed);
                        let batch_pieces = (batch_enabled && runs.len() > 1)
                            .then(|| u32::try_from(total_pieces_u64).ok())
                            .flatten()
                            .filter(|&t| t <= jobs_limit.saturating_sub(jobs_cursor));
                        if let Some(total_pieces) = batch_pieces {
                            let first_job = jobs_cursor;
                            jobs_cursor += total_pieces;
                            if bound_batch != Some(true) {
                                list.SetComputeRootSignature(&work.batch_root);
                                list.SetPipelineState(&work.batch_pso);
                                list.SetComputeRootShaderResourceView(2, jobs_gpu);
                                list.SetComputeRootUnorderedAccessView(4, differs_gpu);
                                bound_batch = Some(true);
                            }
                            list.SetComputeRootShaderResourceView(1, shadow.buffer_gpu());
                            list.SetComputeRootUnorderedAccessView(3, before_gpu);
                            let mut out = (work.jobs.1 as *mut [u32; 2]).add(first_job as usize);
                            for run in &runs {
                                for p in 0..run.pieces {
                                    out.write([run.first + p, 0]);
                                    out = out.add(1);
                                }
                            }
                            let dispatches = card_batch_pass(list, runs[0].skew, size as u32, first_job, total_pieces, 0);
                            CARD_PASSES[0].fetch_add(dispatches, Ordering::Relaxed);
                        } else {
                            if bound_batch != Some(false) {
                                list.SetComputeRootSignature(&work.root);
                                list.SetPipelineState(&work.pso);
                                list.SetComputeRootUnorderedAccessView(3, differs_gpu);
                                bound_batch = Some(false);
                            }
                            list.SetComputeRootShaderResourceView(1, shadow.buffer_gpu());
                            list.SetComputeRootUnorderedAccessView(2, before_gpu);
                            CARD_PASSES[0].fetch_add(runs.len() as u64, Ordering::Relaxed);
                            for run in runs {
                                card_pass(list, &run, size as u32, 0, 0);
                            }
                        }
                    }
                    crate::cardmeter::end(list, timed);
                    list.Close()?;
                    list.cast()
                })()
            };
            match recorded {
                Ok(cmd) => sync_cmd = Some(cmd),
                Err(e) => fail(format_args!("host copies in the card's memory could not be brought up to date ({e})")),
            }
            used.push((false, sync));
            CARD_SPLIT[1].fetch_add(sync_began.elapsed().as_nanos() as u64, Ordering::Relaxed);
        } else {
            // Nothing goes onto the queue from `card_dirty`, so release `QUEUE_ORDER` immediately.
            drop(order.take());
        }
        let check_began = std::time::Instant::now();
        let mut scratch = CardRecordScratchGuard::take();
        let mut plan = CardPlan {
            ranges: Vec::new(),
            check: None,
            _synced: synced_shadows,
            lists: used,
            sent_as,
            looks,
            sends: None,
            upload_slot,
            ring_id,
            capture: None,
        };
        // Each byte once, as the copy-back joins the declared ranges. The
        // results go behind those of plans still in the air.
        let mut at = differs_start;
        let first_result = at;
        for (shadow, ranges) in declared.iter() {
            let spans = normalized_ranges(ranges, &mut scratch.0.ranges);
            let twin = shadow.card_has_before();
            let lazy_copy = twin && lazy::on(shadow);
            let start = shadow.span().0 as usize;
            for &(from, to) in spans {
                let Some(span) = shadow.card_span(from, to) else {
                    continue;
                };
                if lazy_copy {
                    // Only what `lazy` picks; the rest is left pending.
                    for (i0, i1) in lazy::select(shadow, &span) {
                        let (lo, hi) = (shadow.card_piece(&span, i0).0, shadow.card_piece(&span, i1 - 1).1);
                        if lo >= hi {
                            continue;
                        }
                        let span = shadow.card_run(lo, hi);
                        let compared = at.saturating_add(span.pieces) <= differs_limit;
                        plan.ranges.push(CardRange {
                            shadow: shadow.clone(),
                            declared: (start + lo, start + hi),
                            span,
                            at,
                            compared,
                            picked: false,
                            lazy: true,
                        });
                        if compared {
                            at += span.pieces;
                        }
                    }
                    continue;
                }
                let compared = twin && at.saturating_add(span.pieces) <= differs_limit;
                plan.ranges.push(CardRange {
                    shadow: shadow.clone(),
                    declared: (from, to),
                    span,
                    at,
                    compared,
                    picked: false,
                    lazy: false,
                });
                if compared {
                    at += span.pieces;
                }
            }
        }
        // `lazy`: the pieces forced by a send and the sweep's next ones, of
        // the copies declared or sent up here.
        if lazy::min().is_some() {
            let mut copies: Vec<&Arc<crate::shadow::Shadow>> = Vec::new();
            for shadow in declared.iter().map(|d| &d.0).chain(plan._synced.iter()) {
                if lazy::on(shadow)
                    && shadow.card_has_before()
                    && !copies.iter().any(|s| Arc::ptr_eq(s, shadow))
                {
                    copies.push(shadow);
                }
            }
            for shadow in copies {
                let start = shadow.span().0 as usize;
                for span in lazy::sweep(shadow) {
                    let compared = at.saturating_add(span.pieces) <= differs_limit;
                    let (from, to) = (start + span.from as usize, start + span.to as usize);
                    plan.ranges.push(CardRange {
                        shadow: shadow.clone(),
                        declared: (from, to),
                        span,
                        at,
                        compared,
                        picked: false,
                        lazy: true,
                    });
                    if compared {
                        at += span.pieces;
                    }
                }
            }
        }
        for (shadow, from, len) in looked.iter(&declared) {
            let (from, len) = (*from, *len);
            let twin = shadow.card_has_before();
            if let Some(span) = shadow.card_span(from, from + len)
                && twin
                && at.saturating_add(span.pieces) <= differs_limit
            {
                plan.ranges.push(CardRange {
                    shadow: shadow.clone(),
                    declared: (from, from + len),
                    span,
                    at,
                    compared: true,
                    picked: true,
                    lazy: false,
                });
                at += span.pieces;
            }
        }
        // Keep each declared byte range for readback, sharing flags only for
        // identical pieces of the same copy and the same comparison mode.
        CARD_PASSES[3].fetch_add(plan.ranges.iter().filter(|r| r.compared).count() as u64, Ordering::Relaxed);
        CARD_PASSES[4].fetch_add(plan.ranges.iter().filter(|r| r.compared).map(|r| u64::from(r.span.pieces)).sum(), Ordering::Relaxed);
        let (compare_runs, at) = compact_card_compares(&mut plan.ranges, first_result);
        CARD_PASSES[5].fetch_add(compare_runs.iter().map(|r| u64::from(r.span.pieces)).sum(), Ordering::Relaxed);
        work.differs_ring.commit(ring_id, differs_start, at);
        // Slots for what the flown ranges' compares find differing
        // (`VICTORY_LAND_CAPTURE=1`); the counters are numbered with the plans out.
        if flown
            && !compare_runs.is_empty()
            && let Some(cap) = work.capture.as_mut()
        {
            let want: u32 = compare_runs.iter().filter(|r| !r.picked).map(|r| r.span.pieces).sum();
            let slots = (cap.capture.2 / CAPTURE_SLOT) as u32;
            if work.out < CAPTURE_COUNTERS
                && let Some(run) = cap.ring.take(want.min(slots / 8), slots)
            {
                let counter = ((work.differs.2 / 4) as u32 + cap.counter) * 4;
                cap.counter = (cap.counter + 1) % CAPTURE_COUNTERS;
                // SAFETY: inside the slots buffer's mapping; the plan that had
                // this counter last is done with (fewer than `CAPTURE_COUNTERS`
                // are ever out at once).
                unsafe { (cap.slots.1 as *mut u32).add(counter as usize / 4).write_volatile(0) };
                plan.capture = Some((Capture { counter, base: run.0, limit: run.1 }, run));
            }
        }
        if plan.ranges.iter().any(|r| r.compared) {
            let Some(check) = work.check.pop().or_else(|| self.make_prelude()) else {
                fail(format_args!("no host list for the compare of host copies in the card's memory"));
            };
            let (allocator, list) = &check;
            // SAFETY: the list's last run finished (its submission was
            // waited for, and it came back after that); live buffers; the
            // compare's own root signature.
            let recorded = unsafe {
                (|| -> windows::core::Result<ID3D12CommandList> {
                    allocator.Reset()?;
                    list.Reset(allocator, None)?;
                    let timed = crate::cardmeter::begin(list, crate::cardmeter::Kind::Check);
                    // What the submission's shaders wrote to the compared copies,
                    // plus the compare's hash and result buffers, first.
                    if place::narrow_groups() && !compare_runs.is_empty() {
                        let mut uav_targets: Vec<ID3D12Resource> = Vec::with_capacity(compare_runs.len() * 2 + 3);
                        for r in &compare_runs {
                            if r.span.pieces == 0 {
                                continue;
                            }
                            let Some((_, Some(before), _)) = r.shadow.card_sides() else {
                                continue;
                            };
                            uav_targets.push(r.shadow.buffer.clone());
                            uav_targets.push(before);
                        }
                        if !uav_targets.is_empty() {
                            uav_targets.push(work.differs.0.clone());
                            if plan.capture.is_some()
                                && let Some(cap) = work.capture.as_ref()
                            {
                                uav_targets.push(cap.slots.0.clone());
                                uav_targets.push(cap.capture.0.clone());
                            }
                            let uav = scoped_uav_barriers(uav_targets.iter());
                            list.ResourceBarrier(&uav);
                        }
                    } else {
                        list.ResourceBarrier(&[D3D12_RESOURCE_BARRIER {
                            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                                UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                                    pResource: std::mem::ManuallyDrop::new(None),
                                }),
                            },
                        }]);
                    }
                    let differs_gpu = work.differs.0.GetGPUVirtualAddress();
                    if let Some((cap_info, _)) = plan.capture
                        && let Some(cap) = work.capture.as_ref()
                    {
                        // A plan with capture slots uses single passes that
                        // capture differing pieces inline (`CARD_COMPARE_CAPTURE`).
                        list.SetComputeRootSignature(&cap.root);
                        list.SetPipelineState(&cap.pso);
                        list.SetComputeRootUnorderedAccessView(3, differs_gpu);
                        list.SetComputeRootUnorderedAccessView(4, cap.slots.0.GetGPUVirtualAddress());
                        list.SetComputeRootUnorderedAccessView(5, cap.capture.0.GetGPUVirtualAddress());
                        let mut last_bound = (0u64, 0u64);
                        for r in &compare_runs {
                            let (Some(before_gpu), size) = (r.shadow.card_before_gpu(), r.shadow.card_hash_size())
                            else {
                                continue;
                            };
                            let buf_gpu = r.shadow.buffer_gpu();
                            if last_bound != (buf_gpu, before_gpu) {
                                list.SetComputeRootShaderResourceView(1, buf_gpu);
                                list.SetComputeRootUnorderedAccessView(2, before_gpu);
                                last_bound = (buf_gpu, before_gpu);
                            }
                            let (mode, cap_consts) = if !r.picked {
                                (6, cap_info.constants())
                            } else {
                                (if r.lazy { 2 } else { 1 }, [0; 3])
                            };
                            card_capture_pass(list, &r.span, size as u32, r.at, mode, cap_consts);
                            CARD_PASSES[2].fetch_add(1, Ordering::Relaxed);
                        }
                    } else if card_batch() {
                        let batcher = &mut scratch.0.batcher;
                        for (idx, r) in compare_runs.iter().enumerate() {
                            if r.span.pieces == 0 {
                                continue;
                            }
                            let (Some(before_gpu), size) = (r.shadow.card_before_gpu(), r.shadow.card_hash_size())
                            else {
                                continue;
                            };
                            let mode = if r.lazy || (flown && !r.picked) { 2 } else { 1 };
                            let key = CardBatchKey {
                                buf_gpu: r.shadow.buffer_gpu(),
                                before_gpu,
                                skew: r.span.skew,
                                size: size as u32,
                                mode,
                            };
                            batcher.push(key, idx, u64::from(r.span.pieces));
                        }
                        let jobs_gpu = work.jobs.0.GetGPUVirtualAddress();
                        let mut bound_batch: Option<bool> = None;
                        let mut last_bound = (0u64, 0u64);
                        for group in batcher.groups() {
                            let key = group.key;
                            let batch_pieces = (group.count > 1)
                                .then(|| u32::try_from(group.pieces).ok())
                                .flatten()
                                .filter(|&t| t <= jobs_limit.saturating_sub(jobs_cursor));
                            if let Some(total_pieces) = batch_pieces {
                                let first_job = jobs_cursor;
                                jobs_cursor += total_pieces;
                                if bound_batch != Some(true) {
                                    list.SetComputeRootSignature(&work.batch_root);
                                    list.SetPipelineState(&work.batch_pso);
                                    list.SetComputeRootShaderResourceView(2, jobs_gpu);
                                    list.SetComputeRootUnorderedAccessView(4, differs_gpu);
                                    bound_batch = Some(true);
                                    last_bound = (0, 0);
                                }
                                if last_bound != (key.buf_gpu, key.before_gpu) {
                                    list.SetComputeRootShaderResourceView(1, key.buf_gpu);
                                    list.SetComputeRootUnorderedAccessView(3, key.before_gpu);
                                    last_bound = (key.buf_gpu, key.before_gpu);
                                }
                                let mut out = (work.jobs.1 as *mut [u32; 2]).add(first_job as usize);
                                for idx in batcher.iter_group(group) {
                                    let r = &compare_runs[idx];
                                    for p in 0..r.span.pieces {
                                        out.write([r.span.first + p, (r.at + p) * 4]);
                                        out = out.add(1);
                                    }
                                }
                                let dispatches =
                                    card_batch_pass(list, key.skew, key.size, first_job, total_pieces, key.mode);
                                CARD_PASSES[2].fetch_add(dispatches, Ordering::Relaxed);
                            } else {
                                if bound_batch != Some(false) {
                                    list.SetComputeRootSignature(&work.root);
                                    list.SetPipelineState(&work.pso);
                                    list.SetComputeRootUnorderedAccessView(3, differs_gpu);
                                    bound_batch = Some(false);
                                    last_bound = (0, 0);
                                }
                                if last_bound != (key.buf_gpu, key.before_gpu) {
                                    list.SetComputeRootShaderResourceView(1, key.buf_gpu);
                                    list.SetComputeRootUnorderedAccessView(2, key.before_gpu);
                                    last_bound = (key.buf_gpu, key.before_gpu);
                                }
                                for idx in batcher.iter_group(group) {
                                    let r = &compare_runs[idx];
                                    card_pass(list, &r.span, key.size, r.at, key.mode);
                                    CARD_PASSES[2].fetch_add(1, Ordering::Relaxed);
                                }
                            }
                        }
                    } else {
                        list.SetComputeRootSignature(&work.root);
                        list.SetPipelineState(&work.pso);
                        list.SetComputeRootUnorderedAccessView(3, differs_gpu);
                        let mut last_bound = (0u64, 0u64);
                        for r in &compare_runs {
                            let (Some(before_gpu), size) = (r.shadow.card_before_gpu(), r.shadow.card_hash_size())
                            else {
                                continue;
                            };
                            let buf_gpu = r.shadow.buffer_gpu();
                            if last_bound != (buf_gpu, before_gpu) {
                                list.SetComputeRootShaderResourceView(1, buf_gpu);
                                list.SetComputeRootUnorderedAccessView(2, before_gpu);
                                last_bound = (buf_gpu, before_gpu);
                            }
                            // (What is only looked at keeps its hashes: what
                            // changed there is the next declared range's to land.)
                            card_pass(list, &r.span, size as u32, r.at, if r.lazy || (flown && !r.picked) { 2 } else { 1 });
                            CARD_PASSES[2].fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    crate::cardmeter::end(list, timed);
                    list.Close()?;
                    list.cast()
                })()
            };
            match recorded {
                Ok(list) => plan.check = Some(list),
                Err(e) => fail(format_args!("the compare of host copies in the card's memory could not be recorded ({e})")),
            }
            plan.lists.push((true, check));
        }
        work.jobs_ring.commit(ring_id, jobs_start, jobs_cursor);
        CARD_SPLIT[2].fetch_add(check_began.elapsed().as_nanos() as u64, Ordering::Relaxed);
        work.out += 1;
        Some(CardBefore {
            plan,
            sync_cmd,
            order,
            own,
        })
    }

    /// With [`relay`]: whether the FIFO rings for compare results or batch jobs
    /// lack enough contiguous free room for another full submission.
    fn card_results_low(&self) -> bool {
        const MIN_FREE: u32 = 65_536;
        CARD_WORK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|work| {
                work.differs_ring.free_contiguous() < MIN_FREE
                    || work.jobs_ring.free_contiguous() < MIN_FREE
            })
    }

    /// The plan's submission has run and its results were read
    /// ([`Host::card_back`]): its lists and ring spans are free for reuse.
    fn card_done(&self, plan: CardPlan) {
        if let Some(slot) = plan.upload_slot {
            upq::give_back(slot);
        }
        if let Some(looks) = plan.looks {
            looks.read();
        }
        if let Some(memory) = plan.sends {
            send::give_back(memory);
        }
        let mut work = CARD_WORK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(work) = work.as_mut() else {
            return;
        };
        for (check, list) in plan.lists {
            if check { work.check.push(list) } else { work.sync.push(list) }
        }
        // Its captured pieces are merged (or it never ran).
        if let Some((_, run)) = plan.capture
            && let Some(cap) = work.capture.as_mut()
        {
            cap.ring.give_back(run);
        }
        work.out = work.out.saturating_sub(1);
        work.differs_ring.release(plan.ring_id);
        work.jobs_ring.release(plan.ring_id);
        if !relay() || work.out == 0 {
            work.differs_ring.reset();
            work.jobs_ring.reset();
        }
    }

    /// Shared high-priority copy queue for [`relay_copy`] fetches (and probed
    /// by [`split_send`] before publishing to ensure fetches never contend on
    /// the direct queue).
    fn relay_copying(&self) -> Option<ID3D12CommandQueue> {
        static QUEUE: OnceLock<Option<ID3D12CommandQueue>> = OnceLock::new();
        QUEUE
            .get_or_init(|| {
                if !relay_copy() {
                    return None;
                }
                // SAFETY: plain queue creation.
                match unsafe {
                    self.device.CreateCommandQueue::<ID3D12CommandQueue>(&D3D12_COMMAND_QUEUE_DESC {
                        Type: D3D12_COMMAND_LIST_TYPE_COPY,
                        Priority: D3D12_COMMAND_QUEUE_PRIORITY_HIGH.0,
                        ..Default::default()
                    })
                } {
                    Ok(queue) => Some(queue),
                    Err(e) => {
                        tracing::warn!(error = %e, "no copy queue: what shaders wrote to the card's memory is fetched on the drawing queue");
                        None
                    }
                }
            })
            .clone()
    }

    /// The relay's own list, fence, event for [`Host::relay_card_back`].
    fn make_relay_fetch(&self) -> Option<RelayFetch> {
        let queue = self.relay_copying();
        let (list, queue) = match queue {
            Some(queue) => {
                // SAFETY: plain copy-list creation.
                let made: windows::core::Result<Prelude> = unsafe {
                    (|| {
                        let allocator: ID3D12CommandAllocator = self.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY)?;
                        let list: ID3D12GraphicsCommandList =
                            self.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &allocator, None)?;
                        list.Close()?;
                        Ok((allocator, list))
                    })()
                };
                match made {
                    Ok(list) => (list, Some(queue)),
                    Err(e) => {
                        tracing::warn!(error = %e, "no copy list: what shaders wrote to the card's memory is fetched on the drawing queue");
                        (self.make_prelude()?, None)
                    }
                }
            }
            None => (self.make_prelude()?, None),
        };
        // SAFETY: plain objects of our own.
        unsafe {
            let fence: ID3D12Fence = self.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()?;
            let event = CreateEventW(None, false, false, None).ok()?;
            Some(RelayFetch {
                list,
                queue,
                fence,
                event,
                sent: 0,
                buffer: None,
                suspects: torn::Suspects::default(),
                had: crate::land::Had::default(),
            })
        }
    }

    /// [`land_capture`], in [`Host::relay_card_back`]: pieces the compares
    /// captured (offsets in the copy, where their bytes are, the send their
    /// flight ran behind) go into title memory as fetched pieces do, each as
    /// of its own flight's send (`Shadow::card_merge_relay`).
    fn land_captured(&self, taken: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize, usize, u64)>) {
        use crate::land;
        let merging = std::time::Instant::now();
        let _merging = crate::timeline::span("landing: merging captured pieces");
        let bytes: u64 = taken.iter().map(|t| (t.2 - t.1) as u64).sum();
        CAPTURE_STATS[0].fetch_add(taken.len() as u64, Ordering::Relaxed);
        CAPTURE_STATS[1].fetch_add(bytes, Ordering::Relaxed);
        let mut written = 0;
        if land::on() {
            // In the order they are landed, each byte of a copy once.
            let keys: Vec<land::Piece> =
                taken.iter().map(|(s, lo, hi, _, _)| (s.id(), s.span().0 as usize + lo, hi - lo)).collect();
            let taken: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize, usize, u64)> = land::ordered(&keys)
                .into_iter()
                .map(|(i, title, len)| {
                    let (shadow, lo, _, at, after) = &taken[i];
                    let from = title - shadow.span().0 as usize;
                    (shadow.clone(), from, from + len, at + (from - lo), *after)
                })
                .collect();
            let titles: Vec<(usize, usize)> =
                taken.iter().map(|(s, lo, hi, _, _)| (s.span().0 as usize + lo, hi - lo)).collect();
            let jobs = land::jobs(&titles);
            let put = std::sync::atomic::AtomicU64::new(0);
            land::each(jobs.len(), &|j| {
                let working = std::time::Instant::now();
                let mut notes = land::Notes::default();
                for run in taken[jobs[j].clone()].chunk_by(|a, b| std::sync::Arc::ptr_eq(&a.0, &b.0) && a.4 == b.4) {
                    let addressed: Vec<(usize, usize, usize)> =
                        run.iter().map(|(_, lo, hi, at, _)| (*lo, *hi, *at)).collect();
                    // SAFETY: the capture's mapping; the compares that wrote
                    // these slots have run (their flights are landing), and
                    // the slots are no other plan's before `card_done`.
                    let landed = unsafe { run[0].0.land_card(&addressed, run[0].4, &mut notes) };
                    put.fetch_add(landed, Ordering::Relaxed);
                }
                notes.flush();
                land::spent(land::stat::CARD_ALL, working);
            });
            land::count(land::stat::JOBS, jobs.len() as u64);
            written = put.into_inner();
        } else {
            let mut title = Vec::new();
            for (shadow, lo, hi, at, after) in &taken {
                // SAFETY: as above.
                let gpu = unsafe { std::slice::from_raw_parts(*at as *const u8, hi - lo) };
                let merged = shadow.card_merge_relay(*lo, gpu, *after, &mut title);
                shadow.walls_merged(gpu.len(), merged);
                written += merged as u64;
            }
        }
        land::spent(land::stat::CARD, merging);
        COPY_BACK[1].fetch_add(written, Ordering::Relaxed);
    }

    /// [`relay`], on the thread that lands flights: for the plans of the
    /// flights being landed (the card has run them), the pieces their
    /// compares flagged are fetched, once each, with a list and a wait of
    /// this thread's own, and what shaders wrote in them goes into title
    /// memory (`Shadow::card_merge_relay`). As [`Host::card_back`], but:
    /// no submission lock; a piece flagged under one range of a plan is
    /// fetched under all ([`flagged_pieces`]); the fetch runs behind
    /// whatever was sent meanwhile, so it may bring a later flight's
    /// bytes, which that flight's landing then finds merged already; and
    /// nothing is sent back up. `plans` come with the value signalled behind
    /// their flight. `meanwhile` is called while the fetch is on its way, if
    /// there is one.
    fn relay_card_back(&self, plans: &[(&CardPlan, u64)], fetch: &mut Option<RelayFetch>, meanwhile: &mut dyn FnMut()) {
        use crate::land;
        let gathering = std::time::Instant::now();
        let (differs, slots, capture) = {
            let work = CARD_WORK.lock().unwrap_or_else(|e| e.into_inner());
            let differs = work.as_ref().map(|w| (w.differs.1, (w.differs.2 / 4) as usize));
            let slots = work.as_ref().and_then(|w| w.capture.as_ref().map(|c| c.slots.1));
            let capture = work.as_ref().and_then(|w| w.capture.as_ref().map(|c| (c.capture.1, c.capture.2)));
            (differs, slots, capture)
        };
        let mut pieces: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize, u64)> = Vec::new();
        // Pieces the compares captured ([`land_capture`]): offsets in the
        // copy, where their bytes are, and the send they ran behind.
        let mut taken: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize, usize, u64)> = Vec::new();
        let mut total = 0u64;
        if let (Some(fetch), Some(first)) = (fetch.as_mut(), plans.iter().map(|p| p.1).min()) {
            fetch.had.landing(first);
        }
        // SAFETY: the mapping of the results. The compares of these plans
        // have run, and their dwords are given to no other plan before these
        // are done with (`card_done`).
        let differs = differs.map(|(differs, dwords)| unsafe { std::slice::from_raw_parts(differs as *const u32, dwords) });
        // SAFETY: as `differs` (the slots lie beside the results, dword for
        // dword).
        let slots = slots.zip(differs).map(|(slots, d)| unsafe { std::slice::from_raw_parts(slots as *const u32, d.len()) });
        // For each piece (copy, number) a plan of these found differing: where
        // the newest of them captured it, or `None` where it did not, and the
        // piece is fetched.
        let mut captured: std::collections::HashMap<(usize, u32), Option<(usize, u64)>> = std::collections::HashMap::new();
        if let (Some(differs), Some(slots), Some((data, bytes))) = (differs, slots, capture) {
            let at = |slot: u32| {
                let at = u64::from(slot.checked_sub(1)?) * CAPTURE_SLOT;
                (at + CAPTURE_SLOT <= bytes).then(|| data + at as usize)
            };
            for &(plan, _) in plans {
                let mut this: std::collections::HashMap<(usize, u32), Option<(usize, u64)>> = std::collections::HashMap::new();
                for r in plan.ranges.iter().filter(|r| !r.picked) {
                    for p in 0..r.span.pieces {
                        let i = (r.at + p) as usize;
                        if r.compared && !differs.get(i).is_none_or(|&d| torn::flagged(d)) {
                            continue;
                        }
                        let slot = if r.compared && plan.capture.is_some() { slots.get(i).copied().unwrap_or(0) } else { 0 };
                        let found = at(slot).map(|a| (a, plan.sent_as));
                        let key = (std::sync::Arc::as_ptr(&r.shadow) as usize, r.span.first + p);
                        // (A piece in two passes of a plan is captured by the
                        // first; the second finds it hashed already.)
                        if !matches!(this.get(&key), Some(Some(_))) {
                            this.insert(key, found);
                        }
                        if plan.capture.is_some() && r.compared && found.is_none() {
                            CAPTURE_STATS[2].fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                captured.extend(this);
            }
        }
        if let Some(differs) = differs {
            // Pieces caught while a later flight was at them (`torn`).
            let suspects = fetch.as_ref().map(|f| &f.suspects);
            let mut seen = std::collections::HashSet::new();
            for &(plan, behind) in plans {
                plan.lazy_found(differs);
                plan.picked_found(differs);
                let flags: Vec<(usize, u32, bool)> = plan
                    .ranges
                    .iter()
                    .filter(|r| !r.picked)
                    .flat_map(|r| {
                        (0..r.span.pieces).map(move |p| {
                            let flagged = !r.compared || differs.get((r.at + p) as usize).is_none_or(|&d| torn::flagged(d));
                            let wanted = suspects.map_or(flagged, |s| s.wanted((r.shadow.id(), r.span.first + p), flagged));
                            (std::sync::Arc::as_ptr(&r.shadow) as usize, r.span.first + p, wanted)
                        })
                    })
                    .collect();
                let fetched = flagged_pieces(&flags);
                for r in plan.ranges.iter().filter(|r| !r.picked) {
                    let copy = std::sync::Arc::as_ptr(&r.shadow) as usize;
                    if upcheck::on() {
                        upcheck::declared(r.shadow.id(), r.span.from as usize, r.span.to as usize);
                    }
                    for p in 0..r.span.pieces {
                        if fetched.binary_search(&(copy, r.span.first + p)).is_err() {
                            continue;
                        }
                        let (lo, hi) = r.shadow.card_piece(&r.span, p);
                        if lo < hi && !seen.contains(&(copy, lo, hi)) {
                            let key = (r.shadow.id(), r.shadow.span().0 as usize + lo, hi - lo);
                            if fetch.as_ref().is_some_and(|f| f.had.holds(behind, key)) {
                                land::count(land::stat::HAD, 1);
                                land::count(land::stat::HAD_BYTES, (hi - lo) as u64);
                                if land::skip_on() {
                                    continue;
                                }
                            }
                            if upcheck::on() {
                                upcheck::fetched(r.shadow.id(), lo);
                            }
                            seen.insert((copy, lo, hi));
                            let piece = r.span.first + p;
                            let (from, to) = r.shadow.card_hashed(piece);
                            match captured.get(&(copy, piece)) {
                                Some(&Some((bytes, after))) if from <= lo && hi <= to => {
                                    taken.push((r.shadow.clone(), lo, hi, bytes + (lo - from), after));
                                }
                                _ => {
                                    pieces.push((r.shadow.clone(), lo, hi, total));
                                    total += (hi - lo) as u64;
                                }
                            }
                        }
                    }
                    crate::shadow::CARD_STATS[2].fetch_add(u64::from(r.span.pieces), Ordering::Relaxed);
                }
            }
        }
        if land::on() {
            // In the order they are landed, each byte of a copy once.
            let keys: Vec<land::Piece> =
                pieces.iter().map(|(shadow, lo, hi, _)| (shadow.id(), shadow.span().0 as usize + lo, hi - lo)).collect();
            total = 0;
            pieces = land::ordered(&keys)
                .into_iter()
                .map(|(i, title, len)| {
                    let shadow = &pieces[i].0;
                    let lo = title - shadow.span().0 as usize;
                    let at = total;
                    total += len as u64;
                    (shadow.clone(), lo, lo + len, at)
                })
                .collect();
        }
        land::spent(land::stat::GATHER, gathering);
        // Captured pieces go in first, with no fetch; what is fetched below is
        // what the card holds now, as new as any of them or newer.
        if !taken.is_empty() {
            self.land_captured(taken);
        }
        if fetch.is_none() {
            *fetch = self.make_relay_fetch();
        }
        // On the copy queue a later flight may be at a piece while it is
        // fetched: the pieces come down whole, to be hashed.
        let check = (torn::on() && fetch.as_ref().is_some_and(|f| f.queue.is_some()))
            .then(|| torn::Check::new(plans.iter().map(|p| p.0), differs.unwrap_or_default(), &mut pieces));
        if let Some(check) = &check {
            total = check.total;
        }
        #[cfg(feature = "diagnostics")]
        for (shadow, lo, hi, _) in &pieces {
            traffic::moved(traffic::FETCHED, shadow.span(), std::iter::once((*lo, *hi)));
        }
        // The sends these flights ran behind, all a fetch on the copy queue
        // is known to have run behind.
        let behind = plans.iter().map(|p| p.0.sent_as).max().unwrap_or(0);
        // With captures a later flight's pieces are merged as of its own
        // send (its `sent_as`), which may be older than a fetch's: notes
        // of sends after these flights' stay for those merges.
        let noted = |after: u64| if land_capture() { after.min(behind) } else { after };
        if pieces.is_empty() {
            // Nothing to fetch: every send so far is older than the next
            // fetch, if that goes to the queue the sends went to.
            let after = match fetch.as_ref().is_some_and(|f| f.queue.is_some()) {
                true => behind,
                false => *QUEUE_ORDER.lock().unwrap_or_else(|e| e.into_inner()),
            };
            crate::shadow::relay_fetched(noted(after));
            return;
        }
        let Some(f) = fetch.as_mut() else {
            fail(format_args!("no list, fence or event to fetch what shaders wrote to the card's memory (VICTORY_RELAY=1)"));
        };
        if f.buffer.as_ref().is_none_or(|b| b.2 < total) {
            // The old one, too small, is let go first: its memory may be
            // what the new one needs (the last fetch on it was waited for).
            f.buffer = None;
            f.buffer = self.fetch_buffer(total);
        }
        let Some((buffer, data, _)) = f.buffer.clone() else {
            if !crate::fetchmem::on() {
                fail(format_args!("no memory to fetch what shaders wrote to the card's memory ({total} bytes, VICTORY_RELAY=1)"));
            }
            // Not fatal: the pieces stay as they were in title memory until
            // a later fetch of them, and the sends so far are older than that
            // fetch, as when there is nothing to fetch.
            crate::fetchmem::skipped("relay", total, pieces.len());
            let after = match f.queue.is_some() {
                true => behind,
                false => *QUEUE_ORDER.lock().unwrap_or_else(|e| e.into_inner()),
            };
            crate::shadow::relay_fetched(noted(after));
            return;
        };
        f.sent += 1;
        let ((allocator, list), fence, event, sent) = (f.list.clone(), f.fence.clone(), f.event, f.sent);
        let copy_queue = f.queue.clone();
        let waiting = std::time::Instant::now();
        // The flights the fetch runs behind: those in the line by now have
        // been given to the queue. On the copy queue, those landed here.
        let ahead = match copy_queue {
            Some(_) => 0,
            None => line().target,
        };
        // SAFETY: the list's last run was waited for by this thread; live
        // buffers (the copies are held by the plans); the fence and the
        // event are this thread's.
        let ran = unsafe {
            (|| -> windows::core::Result<u64> {
                allocator.Reset()?;
                list.Reset(&allocator, None)?;
                for (shadow, lo, hi, at) in check.as_ref().map_or(&pieces, |c| &c.copies) {
                    list.CopyBufferRegion(&buffer, *at, &shadow.buffer, *lo as u64, (*hi - *lo) as u64);
                }
                list.Close()?;
                let lists = [Some(list.cast::<ID3D12CommandList>()?)];
                let _fetching = crate::timeline::span("landing: fetching pieces");
                if let Some(queue) = &copy_queue {
                    queue.ExecuteCommandLists(&lists);
                    queue.Signal(&fence, sent)?;
                    meanwhile();
                    fence.SetEventOnCompletion(sent, event)?;
                    #[cfg(feature = "diagnostics")]
                    let _card = crate::timeline::card_wait(None);
                    cardwait::wait(event, "fetch copy behind", || {});
                    return Ok(behind);
                }
                // In the order of the queue: the sends of title bytes so
                // far are ahead of this fetch, every later one behind it.
                let order = QUEUE_ORDER.lock().unwrap_or_else(|e| e.into_inner());
                self.queue.ExecuteCommandLists(&lists);
                let after = *order;
                drop(order);
                self.card_sent();
                self.queue.Signal(&fence, sent)?;
                meanwhile();
                fence.SetEventOnCompletion(sent, event)?;
                #[cfg(feature = "diagnostics")]
                let _card = crate::timeline::card_wait(None);
                cardwait::wait(event, "fetch copy", || {});
                Ok(after)
            })()
        };
        let after = match ran {
            Ok(after) => after,
            Err(e) => fail(format_args!("what shaders wrote to the card's memory could not be fetched ({e}, VICTORY_RELAY=1)")),
        };
        let us = waiting.elapsed().as_micros() as u64;
        RELAY_STATS[3].fetch_add(us, Ordering::Relaxed);
        {
            use crate::shadow::CARD_STATS;
            CARD_STATS[3].fetch_add(pieces.len() as u64, Ordering::Relaxed);
            CARD_STATS[4].fetch_add(total, Ordering::Relaxed);
            CARD_STATS[5].fetch_add(1, Ordering::Relaxed);
            CARD_STATS[6].fetch_add(us, Ordering::Relaxed);
        }
        let merging = std::time::Instant::now();
        let _merging = crate::timeline::span("landing: merging fetched pieces");
        let mut written = 0;
        if land::on() {
            let titles: Vec<(usize, usize)> =
                pieces.iter().map(|(shadow, lo, hi, _)| (shadow.span().0 as usize + lo, hi - lo)).collect();
            let jobs = land::jobs(&titles);
            let put = std::sync::atomic::AtomicU64::new(0);
            land::each(jobs.len(), &|j| {
                let working = std::time::Instant::now();
                if let Some(check) = &check {
                    for i in jobs[j].clone() {
                        // SAFETY: as below.
                        unsafe { check.look(i, data) };
                    }
                }
                let mut notes = land::Notes::default();
                for run in pieces[jobs[j].clone()].chunk_by(|a, b| std::sync::Arc::ptr_eq(&a.0, &b.0)) {
                    let addressed: Vec<(usize, usize, usize)> =
                        run.iter().map(|(_, lo, hi, at)| (*lo, *hi, data + *at as usize)).collect();
                    // SAFETY: the mapping of the fetched bytes, `total` of
                    // them; the copy into it has run, and the next waits
                    // for this call.
                    put.fetch_add(unsafe { run[0].0.land_card(&addressed, after, &mut notes) }, Ordering::Relaxed);
                }
                notes.flush();
                land::spent(land::stat::CARD_ALL, working);
            });
            land::count(land::stat::JOBS, jobs.len() as u64);
            written = put.into_inner();
        } else {
            let mut title = Vec::new();
            for (i, (shadow, lo, hi, at)) in pieces.iter().enumerate() {
                if let Some(check) = &check {
                    // SAFETY: as below.
                    unsafe { check.look(i, data) };
                }
                // SAFETY: the mapping of the fetched bytes, `total` of them;
                // the copy into it has run.
                let gpu = unsafe { std::slice::from_raw_parts((data + *at as usize) as *const u8, hi - lo) };
                let merged = shadow.card_merge_relay(*lo, gpu, after, &mut title);
                shadow.walls_merged(gpu.len(), merged);
                written += merged as u64;
            }
        }
        land::spent(land::stat::CARD, merging);
        COPY_BACK[1].fetch_add(written, Ordering::Relaxed);
        if let Some(f) = fetch.as_mut() {
            if let Some(check) = &check {
                check.done(&mut f.suspects);
            }
            f.had.fetched(
                ahead,
                pieces.iter().map(|(shadow, lo, hi, _)| (shadow.id(), shadow.span().0 as usize + lo, hi - lo)),
            );
        }
        // Sends up to `after` are of no use to any later merge.
        crate::shadow::relay_fetched(noted(after));
    }

    /// [`relay`], on the thread that lands flights: `items` are the first
    /// things of the line, flights the card has run and what follows them.
    /// What their shaders wrote goes into title memory (copies in the
    /// card's memory first, then the others, each byte once whichever
    /// flights declared it); then every flight's ranges are done with;
    /// then, in the line's order, each flight's read-backs, its
    /// bottom-of-pipe writes and the fence signals behind it. Title memory
    /// is complete before the title is told anything.
    fn relay_land(&self, items: Vec<Late>, fetch: &mut Option<RelayFetch>) {
        let landed_items = items.len() as u64;
        let landing = std::time::Instant::now();
        let mut stage = crate::timeline::span("landing: what is to be looked through");
        {
            let flights: Vec<&Flight> = items
                .iter()
                .filter_map(|l| match l {
                    Late::Run(flight) => Some(flight),
                    _ => None,
                })
                .collect();
            if !flights.is_empty() {
                // SAFETY: a plain query.
                if unsafe { self.device.GetDeviceRemovedReason() }.is_err() {
                    let runs: Vec<&HostList> = flights.iter().flat_map(|f| f.order.iter().map(|&i| f.lists[i].host())).collect();
                    fail(format_args!(
                        "host GPU device removed after {} submissions sent ahead (VICTORY_RELAY=1) of {} lists{}{}",
                        flights.len(),
                        runs.len(),
                        self.removal_data(&runs),
                        last_notes(&runs)
                    ));
                }
                let plans: Vec<(&CardPlan, u64)> = flights.iter().filter_map(|f| Some((f.card.as_ref()?, f.fence))).collect();
                // (Each byte once: the ranges are joined.)
                let mut back: Vec<Declared> = Vec::new();
                for flight in &flights {
                    for (shadow, ranges) in flight.back.iter().filter(|(shadow, _)| !shadow.carded()) {
                        match back.iter_mut().find(|(s, _)| std::sync::Arc::ptr_eq(s, shadow)) {
                            Some((_, all)) => all.extend_from_slice(ranges),
                            None => back.push((shadow.clone(), ranges.clone())),
                        }
                    }
                }
                let mut hand_back = relay_hand_back(&back);
                stage.next("landing: copies in the card's memory");
                self.relay_card_back(&plans, fetch, &mut || {
                    if crate::land::on() {
                        let _looking = crate::timeline::span("landing: looking through copies, beside the fetch");
                        hand_back.look(crate::land::stat::SCAN_BESIDE);
                    }
                });
                stage.next("landing: copies in the PC's memory");
                hand_back.merge();
                stage.next("landing: ranges done with");
                let finishing = std::time::Instant::now();
                // Only now, and flight by flight: a range another flight
                // in the air declared too stays closed to refreshes.
                for flight in &flights {
                    for (shadow, ranges) in &flight.back {
                        shadow.copy_back_done(ranges);
                    }
                }
                crate::land::spent(crate::land::stat::DONE, finishing);
                COPY_BACK[0].fetch_add(landing.elapsed().as_micros() as u64, Ordering::Relaxed);
                RELAY_STATS[0].fetch_add(1, Ordering::Relaxed);
                RELAY_STATS[1].fetch_add(flights.len() as u64, Ordering::Relaxed);
            }
        }
        // In the order given: what tells the title the card is done.
        stage.next("landing: read-backs, telling the title");
        let mut last = 0;
        let mut landed = Vec::new();
        let mut telling = std::time::Instant::now();
        for item in items {
            telling = match item {
                Late::Run(mut flight) => {
                    last = flight.number;
                    for &i in &flight.order {
                        read_backs(flight.lists[i].host());
                    }
                    if let Some(card) = flight.card {
                        self.card_done(card);
                    }
                    if let Some(own) = flight.own {
                        own.landed();
                    }
                    for detached in &mut flight.lists {
                        detached.release_tables();
                    }
                    landed.push((flight.lists, flight.order));
                    crate::land::spent(crate::land::stat::READ_BACKS, telling)
                }
                Late::Write(at, what, bytes) => {
                    what.write(at as *mut u8, bytes);
                    crate::land::spent(crate::land::stat::TOLD, telling)
                }
                Late::Signal(fence, value) => {
                    crate::fence::set(fence.as_this(), value);
                    crate::land::spent(crate::land::stat::TOLD, telling)
                }
            };
        }
        if last > 0 {
            FINISHED.store(last, Ordering::Release);
            bury(last);
        }
        stage.next("landing: the rest");
        self.log_messages();
        crate::land::spent(crate::land::stat::REST, telling);
        RELAY_STATS[4].fetch_add(landing.elapsed().as_micros() as u64, Ordering::Relaxed);
        let drop_signals = {
            let mut line = line();
            let Line {
                line: items,
                written,
                narrow,
                lists,
                settling,
                poke,
                landed: kept,
                in_hand,
                in_hand_signals,
                landing,
                landed_seq,
                ..
            } = &mut *line;
            kept.extend(landed);
            if RECYCLE_ON.load(Ordering::Relaxed) && kept.len() > list_recycle_lag() {
                RECYCLE_MOVED.notify_one();
            }
            in_hand.clear();
            let drop_signals = std::mem::take(in_hand_signals);
            landing.clear();
            // What is still in the air, from the flights that are.
            written.clear();
            narrow.clear();
            *lists = 0;
            let mut ranges = Vec::new();
            let mut narrowed = Vec::new();
            for item in items.iter() {
                if let Late::Run(flight) = item {
                    *lists += flight.order.len().max(1);
                    ranges.extend(flight.back.iter().flat_map(|(_, r)| r.iter().copied()));
                    ranges.extend(flight.texture_back_ranges.iter().copied());
                    if lazy::narrow() {
                        narrowed.extend(flight.texture_back_ranges.iter().copied());
                        for (shadow, r) in &flight.back {
                            if lazy::on(shadow) {
                                for &(from, to) in r {
                                    lazy::hot_within(shadow, from, to, &mut narrowed);
                                }
                            } else {
                                narrowed.extend(r.iter().copied());
                            }
                        }
                    }
                }
            }
            join_ranges(written, ranges);
            join_ranges(narrow, narrowed);
            *landed_seq += landed_items;
            *settling = false;
            // The landed lists are reset, and what queues hold looked at,
            // by the helper thread (they take locks a waiter may hold).
            *poke = true;
            drop_signals
        };
        drop(drop_signals);
        LINE_MOVED.notify_all();
        LINE_LANDED.notify_all();
    }

    /// After a submission ran, for copies in the card's memory: the pieces
    /// of the declared ranges that the compare found differing (all of a
    /// range it did not compare) are fetched, with one more wait for the
    /// card, and what shaders wrote in them goes into title memory.
    /// `submitted` is the last value signalled on the fence. `seen` holds
    /// the pieces fetched already since the card was last waited for
    /// (several submissions settled together name the same ones).
    fn card_back(
        &self,
        plan: &CardPlan,
        submitted: &mut u64,
        seen: &mut std::collections::HashSet<(usize, usize, usize)>,
    ) {
        if plan.ranges.is_empty() {
            return;
        }
        let mut work = CARD_WORK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(work) = work.as_mut() else {
            return;
        };
        // SAFETY: the mapping of the results, which the compare (it has
        // run) wrote.
        let differs = unsafe { std::slice::from_raw_parts(work.differs.1 as *const u32, (work.differs.2 / 4) as usize) };
        // The pieces to fetch: the range, the offsets in its copy, and
        // where the bytes come down.
        let mut pieces: Vec<(usize, usize, usize, u64)> = Vec::new();
        let mut total = 0u64;
        plan.lazy_found(differs);
        plan.picked_found(differs);
        for (i, r) in plan.ranges.iter().enumerate().filter(|(_, r)| !r.picked) {
            for p in 0..r.span.pieces {
                if r.compared && !torn::flagged(differs[(r.at + p) as usize]) {
                    continue;
                }
                let (lo, hi) = r.shadow.card_piece(&r.span, p);
                if lo < hi && seen.insert((std::sync::Arc::as_ptr(&r.shadow) as usize, lo, hi)) {
                    pieces.push((i, lo, hi, total));
                    total += (hi - lo) as u64;
                }
            }
            crate::shadow::CARD_STATS[2].fetch_add(u64::from(r.span.pieces), Ordering::Relaxed);
        }
        let mut written = vec![0usize; plan.ranges.len()];
        if !pieces.is_empty() {
            if work.fetched.as_ref().is_none_or(|f| f.2 < total) {
                work.fetched = None;
                work.fetched = self.fetch_buffer(total);
            }
            let Some((fetched, data, _)) = &work.fetched else {
                if !crate::fetchmem::on() {
                    fail(format_args!("no memory to fetch what shaders wrote to the card's memory ({total} bytes)"));
                }
                // Not fatal: nothing is merged, and the pieces stay as they
                // were in title memory until a later fetch of them.
                crate::fetchmem::skipped("card back", total, pieces.len());
                return;
            };
            let waiting = std::time::Instant::now();
            let (allocator, list) = &work.fetch;
            // SAFETY: the list's last run was waited for; live buffers; the
            // fence and event are ours, under the submission lock.
            let ran = unsafe {
                (|| -> windows::core::Result<()> {
                    allocator.Reset()?;
                    list.Reset(allocator, None)?;
                    for &(i, lo, hi, at) in &pieces {
                        list.CopyBufferRegion(fetched, at, &plan.ranges[i].shadow.buffer, lo as u64, (hi - lo) as u64);
                    }
                    list.Close()?;
                    self.queue.ExecuteCommandLists(&[Some(list.cast()?)]);
                    self.card_sent();
                    *submitted += 1;
                    self.queue.Signal(&self.fence, *submitted)?;
                    self.fence.SetEventOnCompletion(*submitted, self.event)?;
                    let was_working = working(false);
                    cardwait::wait(self.event, "fetch readback", || {});
                    stood(waiting);
                    working(was_working);
                    Ok(())
                })()
            };
            if let Err(e) = ran {
                fail(format_args!("what shaders wrote to the card's memory could not be fetched ({e})"));
            }
            {
                use crate::shadow::CARD_STATS;
                CARD_STATS[3].fetch_add(pieces.len() as u64, Ordering::Relaxed);
                CARD_STATS[4].fetch_add(total, Ordering::Relaxed);
                CARD_STATS[5].fetch_add(1, Ordering::Relaxed);
                CARD_STATS[6].fetch_add(waiting.elapsed().as_micros() as u64, Ordering::Relaxed);
            }
            if wide_merge() && pieces.len() >= 8 {
                // The pieces are apart from one another (each its own bytes
                // of its copy and of title memory): several at a time.
                let fetched = *data;
                let counts: std::sync::Arc<Vec<std::sync::atomic::AtomicUsize>> =
                    std::sync::Arc::new((0..plan.ranges.len()).map(|_| std::sync::atomic::AtomicUsize::new(0)).collect());
                let each = pieces.len().div_ceil(8);
                let jobs: Vec<Box<dyn FnOnce() + Send>> = pieces
                    .chunks(each)
                    .map(|chunk| {
                        let chunk: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize, usize, u64)> =
                            chunk.iter().map(|&(i, lo, hi, at)| (plan.ranges[i].shadow.clone(), i, lo, hi, at)).collect();
                        let counts = counts.clone();
                        Box::new(move || {
                            let mut title = Vec::new();
                            for (shadow, i, lo, hi, at) in chunk {
                                // SAFETY: the mapping of the fetched bytes;
                                // the copy into it has run, and the caller
                                // waits for this job.
                                let gpu = unsafe { std::slice::from_raw_parts((fetched + at as usize) as *const u8, hi - lo) };
                                let merged = shadow.card_merge(lo, gpu, &mut title);
                                shadow.walls_merged(gpu.len(), merged);
                                counts[i].fetch_add(merged, Ordering::Relaxed);
                            }
                        }) as Box<dyn FnOnce() + Send>
                    })
                    .collect();
                crate::shadow::wide_run(jobs);
                for (written, count) in written.iter_mut().zip(counts.iter()) {
                    *written += count.load(Ordering::Relaxed);
                }
            } else {
                let mut title = Vec::new();
                for &(i, lo, hi, at) in &pieces {
                    // SAFETY: the mapping of the fetched bytes, `total` of
                    // them; the copy into it has run.
                    let gpu = unsafe { std::slice::from_raw_parts((*data + at as usize) as *const u8, hi - lo) };
                    let merged = plan.ranges[i].shadow.card_merge(lo, gpu, &mut title);
                    plan.ranges[i].shadow.walls_merged(gpu.len(), merged);
                    written[i] += merged;
                }
            }
        }
        for (r, written) in plan.ranges.iter().zip(written) {
            COPY_BACK[1].fetch_add(written as u64, Ordering::Relaxed);
            let (from, to) = r.declared;
            #[cfg(feature = "diagnostics")]
            crate::copystat::compared(from, to - from, written);
            let _ = (from, to);
        }
    }

    /// Runs closed lists and waits for them, and with [`late`] for
    /// everything sent to the card before them, which is settled first.
    pub(crate) fn execute(&self, runs: &[&HostList]) {
        // Behind what the title's queues were given before it.
        crate::queue::before_sync();
        let _ = self.submit(runs, &[], false, false, false);
    }

    /// Runs a closed internal upload-only host list synchronously without
    /// draining title queues (`queue::before_sync`), so it is deadlock-safe
    /// when invoked from `VICTORY_THIN=1` worker threads.
    ///
    /// For upload-only internal lists (e.g., decoration bake texture uploads,
    /// shader tests, DLSS probes) that carry no readbacks, fence writes,
    /// `Shadow` refreshes, or title-memory copies, executes directly on
    /// `self.queue` using a dedicated [`BakeSyncFence`] — avoiding `settle()`,
    /// `sweep()`, `begin_sync_heaps()`, and holding `self.submitted` across
    /// the GPU fence wait. Falls back to full [`Host::submit`] for any list
    /// carrying general deferred steps.
    pub(crate) fn execute_sync_internal(&self, list: &HostList) {
        let upload_only = {
            let d = list.deferred();
            d.backs.is_empty()
                && d.writes.is_empty()
                && d.gpu_written.is_empty()
                && d.texture_backs.is_empty()
                && !list.has_placed.load(Ordering::Relaxed)
                && !d.copies.iter().any(|s| {
                    matches!(
                        s,
                        Step::Copy(..)
                            | Step::Refresh(..)
                            | Step::Placed(..)
                            | Step::GpuWrite(..)
                            | Step::Run(..)
                    )
                })
        };
        let bake_sync = if upload_only {
            self.bake_sync
                .get_or_init(|| {
                    // SAFETY: valid device; creates an auto-reset unsignaled event and fence.
                    unsafe {
                        let fence: ID3D12Fence =
                            self.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()?;
                        let event = CreateEventW(None, false, false, None).ok()?;
                        Some(Mutex::new(BakeSyncFence { fence, event, next: 0 }))
                    }
                })
                .as_ref()
        } else {
            None
        };
        let Some(bake_sync) = bake_sync else {
            let _ = self.submit(&[list], &[], false, false, false);
            return;
        };
        // Prepare all CPU->staging texture/CBV copies outside `self.submitted`
        // so `victory-submit` is never stalled behind texture de-swizzling.
        let mut batch = Batch::default();
        list.run_deferred(&mut batch, &[], |_| false);
        let uploads = list.prelude_uploads(&mut batch);
        batch.fill();
        batch.flush();
        let mut bake = bake_sync.lock().unwrap_or_else(|e| e.into_inner());
        let val = {
            // Serialize `plan_prelude` (`copy.state` transitions) and
            // `self.queue.ExecuteCommandLists` with `submit()` / `victory-send`,
            // then drop `self.submitted` immediately before waiting on GPU.
            let _submitted = self.submitted.lock().unwrap_or_else(|e| e.into_inner());
            wait_sent();
            let mut cmds: Vec<Option<ID3D12CommandList>> = Vec::with_capacity(2);
            if let Some(plan) = list.plan_prelude(uploads, false)
                && let Some(cmd) = list.record_prelude(plan)
            {
                cmds.push(Some(cmd));
            }
            cmds.push(list.list.cast().ok());
            bake.next += 1;
            let val = bake.next;
            // SAFETY: closed host command lists; exclusive queue access under `self.submitted` after `wait_sent()`.
            let signalled = unsafe {
                self.queue.ExecuteCommandLists(&cmds);
                self.queue.Signal(&bake.fence, val)
            };
            awake::sent(&self.device);
            self.card_sent();
            if let Err(e) = signalled {
                fail(format_args!(
                    "an internal upload submission could not be followed by a signal ({e})"
                ));
            }
            val
        };
        // SAFETY: `bake.fence` and `bake.event` are owned exclusively under `bake`.
        let waited = unsafe { bake.fence.SetEventOnCompletion(val, bake.event) };
        match waited {
            Ok(()) => cardwait::wait(bake.event, "internal upload", || {}),
            Err(e) => fail(format_args!(
                "an internal upload submission could not be waited for ({e})"
            )),
        }
    }

    /// A queue's submission with [`late`]: the host lists `lists`, taken
    /// from the title's, go to the card in `order` and are not waited for.
    /// They join the line of flights and are settled, with the others in
    /// the air, at the next point where what they do can be observed
    /// ([`late`] lists those points); their host lists are reset and kept
    /// for reuse then, as a queue does for the lists it ran.
    pub(crate) fn execute_late(&self, lists: Vec<crate::list::Detached>, order: Vec<usize>) {
        self.execute_parts(lists, order, &[]);
    }

    /// [`Host::execute_late`] of parts of submissions in one: another begins
    /// at each place of `order` in `parts` ([`joins`]).
    pub(crate) fn execute_parts(&self, lists: Vec<crate::list::Detached>, order: Vec<usize>, parts: &[usize]) {
        if order.is_empty() {
            crate::list::recycle(lists, &order);
            return;
        }
        late_threads();
        if let Some(cut) = {
            let runs: Vec<&HostList> = order.iter().map(|&i| lists[i].host()).collect();
            card_steps::cut_for(&runs)
        } {
            match split(lists, order, cut) {
                Ok([(lists, order), (more, behind)]) => {
                    let first: Vec<usize> = parts.iter().copied().filter(|&p| p < cut).collect();
                    let second: Vec<usize> = parts.iter().filter(|&&p| p > cut).map(|p| p - cut).collect();
                    self.execute_parts(lists, order, &first);
                    self.execute_parts(more, behind, &second);
                }
                Err((lists, order)) => self.send_late(lists, order, parts),
            }
            return;
        }
        self.send_late(lists, order, parts);
    }

    fn send_late(&self, lists: Vec<crate::list::Detached>, order: Vec<usize>, parts: &[usize]) {
        let apart = split_send();
        let sent = {
            let runs: Vec<&HostList> = order.iter().map(|&i| lists[i].host()).collect();
            self.submit(&runs, parts, true, apart, true)
        };
        let Some((mut submitted, sent)) = sent else {
            // (Not reached: a submission sent ahead always comes back.)
            crate::list::recycle(lists, &order);
            return;
        };
        let told = !sent.writes.is_empty();
        let sizes = crate::memory::asked_sizes(order.iter().map(|&i| lists[i].host()));
        let most = {
            let mut line = line();
            line.joined(&sent.back, &sent.texture_back_ranges);
            let Line { line: items, lists: flying, target, pushed_seq, .. } = &mut *line;
            *flying += order.len();
            *target = *submitted;
            let added = 1 + sent.writes.len() as u64;
            items.push(Late::Run(Flight {
                number: sent.number,
                fence: *target,
                lists,
                order,
                card: sent.card,
                back: sent.back,
                own: sent.own,
                texture_back_ranges: sent.texture_back_ranges,
            }));
            items.extend(sent.writes.into_iter().map(|(at, what, bytes)| Late::Write(at, what, bytes)));
            *pushed_seq += added;
            *flying >= late_most()
        };
        // Flight is registered in `LINE`; hand off to `sender` so `flight.card`
        // is attached before `self.fence` is signalled.
        if let Some(handoff) = sent.handoff {
            publish(handoff);
        }
        LATE_STATS[0].fetch_add(1, Ordering::Relaxed);
        RELAY_MOVED.notify_one();
        if told && !late_writes() {
            self.settle(&mut submitted, WHY_WRITES);
        } else if sizes {
            self.settle(&mut submitted, WHY_READ);
        } else if most && relay_exact() {
            // Until there are fewer, not until there are none.
            relay_wait(WHY_MOST, |line| line.lists < late_most());
        } else if most {
            self.settle(&mut submitted, WHY_MOST);
        } else {
            LINE_MOVED.notify_one();
        }
        drop(submitted);
        let _landing = crate::timeline::span("landed lists reset and given back");
        land_async();
    }

    /// Sends `list`, a closed list of ours (the present's copy), as a
    /// flight ([`late_free_present`]): not waited for, settled with the
    /// others. The caller keeps the list and does not reset it before the
    /// submission whose number comes back has finished ([`FINISHED`]); 0 if
    /// it ran and was waited for after all.
    fn execute_own(&self, list: &HostList) -> u64 {
        late_threads();
        let Some((submitted, sent)) = self.submit(&[list], &[], true, false, false) else {
            return 0;
        };
        let number = sent.number;
        {
            let mut line = line();
            line.joined(&sent.back, &sent.texture_back_ranges);
            let Line { line: items, lists: flying, target, pushed_seq, .. } = &mut *line;
            *flying += 1;
            *target = *submitted;
            let added = 1 + sent.writes.len() as u64;
            items.push(Late::Run(Flight {
                number,
                fence: *target,
                lists: Vec::new(),
                order: Vec::new(),
                card: sent.card,
                back: sent.back,
                own: sent.own,
                texture_back_ranges: sent.texture_back_ranges,
            }));
            items.extend(sent.writes.into_iter().map(|(at, what, bytes)| Late::Write(at, what, bytes)));
            *pushed_seq += added;
        }
        LATE_STATS[0].fetch_add(1, Ordering::Relaxed);
        LINE_MOVED.notify_one();
        RELAY_MOVED.notify_one();
        drop(submitted);
        number
    }

    /// Lightweight async flight for a pure Present copy/compose list: submits
    /// directly onto the direct queue and registers a fence-only flight so
    /// `Present` never pays for full title-submission prep (`card_steps`,
    /// `ask_once`, `victory-heap-sync`, `card_before`, or 1.5 s `sweep` stalls).
    fn execute_present(&self, list: &HostList) -> u64 {
        late_threads();
        let mut submitted = self.submitted.lock().unwrap_or_else(|e| e.into_inner());
        wait_sent();
        let number = STARTED.fetch_add(1, Ordering::AcqRel) + 1;
        *submitted += 1;
        let target_fence = *submitted;
        let cmd: ID3D12CommandList = list.list.cast().expect("graphics list is a command list");
        // SAFETY: `list` is a closed host command list; `self.fence` is ours.
        let signalled = unsafe {
            self.queue.ExecuteCommandLists(&[Some(cmd)]);
            self.queue.Signal(&self.fence, target_fence)
        };
        awake::sent(&self.device);
        self.card_sent();
        if let Err(e) = signalled {
            fail(format_args!("a present submission could not be followed by a signal ({e})"));
        }
        {
            let mut line = line();
            let Line { line: items, lists: flying, target, pushed_seq, .. } = &mut *line;
            *flying += 1;
            *target = target_fence;
            items.push(Late::Run(Flight {
                number,
                fence: target_fence,
                lists: Vec::new(),
                order: Vec::new(),
                card: None,
                back: Vec::new(),
                own: None,
                texture_back_ranges: Vec::new(),
            }));
            *pushed_seq += 1;
        }
        LATE_STATS[0].fetch_add(1, Ordering::Relaxed);
        LINE_MOVED.notify_one();
        RELAY_MOVED.notify_one();
        drop(submitted);
        number
    }

    /// [`sender`]: executes the second half of [`Host::submit`] for a published
    /// submission ([`split_send`]) without holding the submission lock.
    fn send_published(&self, mut h: Handoff) {
        let began = std::time::Instant::now();
        let mut stage = crate::timeline::span("sending: copies in the card's memory");
        if h.flown && self.card_results_low() {
            let waiting = std::time::Instant::now();
            sender_wait(|line| {
                !line.settling && !line.line.iter().any(|l| matches!(l, Late::Run(f) if f.fence < h.fence))
            });
            SEND_STATS[2].fetch_add(waiting.elapsed().as_micros() as u64, Ordering::Relaxed);
        }
        let (mut card, card_sync_cmd, mut card_own) = match h.take.take().and_then(|take| self.card_record(take, None, h.flown)) {
            Some(cb) => (Some(cb.plan), cb.sync_cmd, cb.own),
            None => (None, None, None),
        };
        if let Some((plan, own)) = card.as_mut().zip(card_own.take()) {
            let wait_began = std::time::Instant::now();
            plan.sends = Some(own.memory());
            CARD_SPLIT[3].fetch_add(wait_began.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        if let Some(check) = card.as_ref().and_then(|c| c.check.clone()) {
            h.lists.push(Some(check));
        }
        // Attach the compare plan to its `Flight` BEFORE the card can reach `h.fence`.
        if let Some(card) = card {
            let mut line = line();
            match line.line.iter_mut().find_map(|l| match l {
                Late::Run(f) if f.number == h.number => Some(f),
                _ => None,
            }) {
                Some(flight) => flight.card = Some(card),
                None => fail(format_args!("a published submission is not in the line (VICTORY_SPLIT_SEND)")),
            }
        }
        stage.next("sending: waiting for the heaps' records");
        let heaps_began = std::time::Instant::now();
        drop(h.heaps);
        crate::port_journal::heaps_waited(heaps_began.elapsed().as_nanos() as u64, h.heaps_on);
        let post_heaps = std::time::Instant::now();
        // Make slots that waited for texture uploads, then write deferred
        // `card_steps` constant-buffer slots, then upload dirty VRAM table pages.
        crate::descriptor::make_waiting();
        if let Some(slots) = h.slots.take() {
            stage.next("sending: the slots steps on the card fill");
            slots.write();
        }
        let card_tables_sync = self.record_card_tables_prelude();
        SPLIT[19].fetch_add(post_heaps.elapsed().as_nanos() as u64, Ordering::Relaxed);
        // Record deferred state/upload preludes into `h.lists[slot_idx]` BEFORE
        // `card_tables_sync` / `card_sync_cmd` prepend entries at index 0.
        let send_preludes = self.record_send_preludes(&mut h.lists, &mut h.preludes);
        if let Some((ref cmd, _, _)) = card_tables_sync {
            h.lists.insert(0, Some(cmd.clone()));
            h.firsts.iter_mut().for_each(|first| *first += 1);
        }
        if let Some(ref sync_cmd) = card_sync_cmd {
            h.lists.insert(0, Some(sync_cmd.clone()));
            h.firsts.iter_mut().for_each(|first| *first += 1);
        }
        stage.next("sending: the lists");
        #[cfg(feature = "diagnostics")]
        let stamp = stamps::take();
        #[cfg(feature = "diagnostics")]
        if let Some((ahead, behind)) = stamp.and_then(stamps::lists) {
            h.lists.insert(0, Some(ahead));
            h.lists.push(Some(behind));
            h.firsts.iter_mut().for_each(|first| *first += 1);
        }
        #[cfg(feature = "diagnostics")]
        let sending = crate::timeline::ticks();
        #[cfg(feature = "diagnostics")]
        if let Some([front, behind]) = self.span_lists() {
            h.lists.insert(0, Some(front));
            h.lists.push(Some(behind));
            h.firsts.iter_mut().for_each(|first| *first += 1);
        }
        crate::tilepool::map_pending();
        let cuts: Vec<usize> = h.parts.iter().filter_map(|&n| h.firsts.get(n).copied()).collect();
        // SAFETY: closed lists; `h.fence` was assigned in strict publication order
        // under `self.submitted`, and this thread sends every published submission
        // in that exact order.
        let signalled = unsafe {
            let mut from = 0;
            for to in cuts.into_iter().chain([h.lists.len()]) {
                self.queue.ExecuteCommandLists(&h.lists[from..to]);
                from = to;
            }
            self.queue.Signal(&self.fence, h.fence)
        };
        if let Some((_, prelude, tables)) = card_tables_sync {
            self.return_card_tables_prelude(h.fence, prelude, tables);
        }
        if let Some(bundle) = send_preludes {
            self.return_send_preludes(h.fence, bundle);
        }
        awake::sent(&self.device);
        #[cfg(feature = "diagnostics")]
        crate::timeline::sent(sending, h.fence, stamp);
        self.card_sent();
        if let Err(e) = signalled {
            fail(format_args!("a submission sent ahead could not be followed by a signal ({e})"));
        }
        SEND_STATS[0].fetch_add(1, Ordering::Relaxed);
        SEND_STATS[1].fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
    }

    /// Waits for the card to run every flight in the air ([`late`]) and
    /// does what they left to do, as [`Host::execute`] does for one
    /// submission after its wait: the pieces their shaders wrote in copies
    /// in the card's memory are fetched and merged (each once), the ranges
    /// they declared in the other copies are compared and copied back
    /// (each byte once, whichever flights declared it), and then, in the
    /// order they were given: their bottom-of-pipe writes and the fence
    /// signals behind them. `submitted` is the submission lock's value;
    /// `why` one of the `WHY_` places. Nothing happens if nothing flies.
    ///
    /// Everything in the air is settled, never the first flights alone:
    /// the merge writes the copies' CPU side, which a flight still on the
    /// card may be writing too.
    fn settle(&self, submitted: &mut u64, why: usize) {
        if !late() {
            return;
        }
        wait_sent();
        if relay() {
            // Nothing is settled here: the thread that lands flights does
            // it, in order, and this waits until nothing is in the air and
            // nothing is being landed. Every point that settled before
            // comes here, so each still sees title memory, fences and
            // bottom-of-pipe values as after a settle.
            relay_wait(why, |line| line.line.is_empty() && !line.settling);
            return;
        }
        let was_working = working(true);
        let _settling = crate::timeline::span("settling flights");
        let mut counted = false;
        loop {
            let items = {
                let mut line = line();
                if line.line.is_empty() {
                    line.landed_seq = line.pushed_seq;
                    line.settling = false;
                    break;
                }
                line.settling = true;
                line.written.clear();
                line.narrow.clear();
                line.lists = 0;
                std::mem::take(&mut line.line)
            };
            let flights = items.iter().filter(|i| matches!(i, Late::Run(_))).count();
            if !counted {
                counted = true;
                LATE_STATS[1].fetch_add(1, Ordering::Relaxed);
                LATE_STATS[why].fetch_add(1, Ordering::Relaxed);
            }
            LATE_STATS[11].fetch_add(flights as u64, Ordering::Relaxed);
            if flights > 0 {
                submitting(2, flights);
                let waiting = std::time::Instant::now();
                // SAFETY: the fence and event are ours, under the
                // submission lock; `submitted` is the last value signalled.
                unsafe {
                    match self.fence.SetEventOnCompletion(*submitted, self.event) {
                        Ok(()) => {
                            working(false);
                            #[cfg(feature = "diagnostics")]
                            let _card = crate::timeline::card_wait(Some(*submitted));
                            cardwait::wait(self.event, "settle late", || {});
                            stood(waiting);
                            working(true);
                        }
                        Err(e) => tracing::warn!(error = %e, "submissions sent ahead not waited for"),
                    }
                }
                self.verify_texture_readback_fence(*submitted);
                let gpu = waiting.elapsed();
                LATE_STATS[12].fetch_add(gpu.as_micros() as u64, Ordering::Relaxed);
                LATE_WAITED[why.min(10)].fetch_add(gpu.as_micros() as u64, Ordering::Relaxed);
                SUBMISSION_US[1].fetch_add(gpu.as_micros() as u64, Ordering::Relaxed);
                #[cfg(feature = "diagnostics")]
                crate::copystat::card_waited(gpu.as_micros() as u64, || {
                    format!("{flights} submissions sent ahead, settled together")
                });
                // SAFETY: a plain query.
                if unsafe { self.device.GetDeviceRemovedReason() }.is_err() {
                    let runs: Vec<&HostList> = items
                        .iter()
                        .filter_map(|i| match i {
                            Late::Run(f) => Some(f),
                            _ => None,
                        })
                        .flat_map(|f| f.order.iter().map(|&i| f.lists[i].host()))
                        .collect();
                    fail(format_args!(
                        "host GPU device removed after {flights} submissions sent ahead (VICTORY_LATE_WAIT=1) of {} lists{}{}",
                        runs.len(),
                        self.removal_data(&runs),
                        last_notes(&runs)
                    ));
                }
                submitting(3, flights);
                let copying = std::time::Instant::now();
                let mut seen = std::collections::HashSet::new();
                let mut back: Vec<Declared> = Vec::new();
                for item in &items {
                    let Late::Run(flight) = item else {
                        continue;
                    };
                    if let Some(card) = &flight.card {
                        self.card_back(card, submitted, &mut seen);
                    }
                    for (shadow, ranges) in &flight.back {
                        match back.iter_mut().find(|(s, _)| std::sync::Arc::ptr_eq(s, shadow)) {
                            Some((_, all)) => {
                                for range in ranges {
                                    if !all.contains(range) {
                                        all.push(*range);
                                    }
                                }
                            }
                            None => back.push((shadow.clone(), ranges.clone())),
                        }
                    }
                }
                hand_back(&back);
                COPY_BACK[0].fetch_add(copying.elapsed().as_micros() as u64, Ordering::Relaxed);
            }
            // In the order given: what tells the title the card is done.
            let mut last = 0;
            let mut landed = Vec::new();
            for item in items {
                match item {
                    Late::Run(mut flight) => {
                        last = flight.number;
                        for &i in &flight.order {
                            read_backs(flight.lists[i].host());
                        }
                        if let Some(card) = flight.card {
                            self.card_done(card);
                        }
                        for detached in &mut flight.lists {
                            detached.release_tables();
                        }
                        landed.push((flight.lists, flight.order));
                    }
                    Late::Write(at, what, bytes) => what.write(at as *mut u8, bytes),
                    Late::Signal(fence, value) => crate::fence::set(fence.as_this(), value),
                }
            }
            if last > 0 {
                FINISHED.store(last, Ordering::Release);
                bury(last);
            }
            line().landed.extend(landed);
            if RECYCLE_ON.load(Ordering::Relaxed) {
                RECYCLE_MOVED.notify_one();
            }
        }
        if counted {
            self.log_messages();
            submitting(0, 0);
            // What was settled may be what a queue stands at, and the
            // caller may not be one that looks (a read-back, a present).
            if why != WHY_CARD_DONE {
                line().poke = true;
                LINE_MOVED.notify_one();
            }
        }
        working(was_working);
    }

    /// For a submission of `runs` that refreshes the ranges `stale` of host
    /// copies, which flights may be writing and the title wrote too
    /// ([`stale_under_flights`]): the flights land first. `ranges` are
    /// those of the submission's one asking, which is made again.
    ///
    /// With [`card_steps`] only the flights that declared them: a range of
    /// a copy nobody declared any more is refreshed like any other. What
    /// they landed is title memory written, so everything is asked and
    /// looked at again; what is left after three times waits as before.
    fn settle_stale(
        &self,
        submitted: &mut u64,
        runs: &[&HostList],
        mut stale: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
        ranges: &[(usize, usize)],
        view_ranges: &[(usize, usize)],
    ) {
        if relay_exact() && card_steps::stage() > 0 {
            for _ in 0..3 {
                #[cfg(feature = "diagnostics")]
                blame_stale(&stale);
                relay_wait(WHY_STALE, |_| stale.iter().all(|(shadow, from, to)| !shadow.writes_pending_in(*from, *to)));
                crate::watch::ask_once_all(ranges, view_ranges);
                stale = stale_under_flights(runs);
                if stale.is_empty() {
                    return;
                }
            }
        }
        #[cfg(feature = "diagnostics")]
        blame_stale(&stale);
        self.settle(submitted, WHY_STALE);
        crate::watch::ask_once_all(ranges, view_ranges);
    }

    /// [`Host::execute`], or with `late` the first half of
    /// [`Host::execute_late`]: the lists are prepared and sent, and what is
    /// to be done once they have run comes back with the submission lock
    /// still held.
    ///
    /// `parts`: the lists of `runs` at which another part begins
    /// ([`joins`]): those go to the queue in calls of their own, one after the
    /// other, as they would have.
    ///
    /// `title_runs`: the runs are the title's own detached lists (only then may
    /// an empty one be left out, A8). Internal lists — the present's copy, bake
    /// uploads, capture/compose/descriptor passes — come through `execute`,
    /// `execute_sync_internal` and `execute_own` with this false.
    fn submit<'a>(&'a self, runs: &[&HostList], parts: &[usize], late: bool, publish: bool, title_runs: bool) -> Option<(std::sync::MutexGuard<'a, u64>, Sent)> {
        let called = std::time::Instant::now();
        #[cfg(feature = "tracy")]
        let _zone = victory_tracy::zone!("submit");
        #[cfg(feature = "diagnostics")]
        crate::copystat::submission_begins();
        // One submission at a time from preparation to copy-back: snapshots
        // and the ranges shaders write are per host copy, not per submission.
        let mut stage = crate::timeline::span("submit: the submission lock");
        let mut submitted = self.submitted.lock().unwrap_or_else(|e| e.into_inner());
        if !publish {
            // Ensure all published submissions on `sender` are on the direct queue
            // before any synchronous or direct-queue submission runs.
            wait_sent();
        }
        // Upscalings these lists recorded, in submission order: the next
        // present tags the latest (frame generation).
        for run in runs {
            let id = run.take_upscale();
            if id != 0 {
                crate::streamline::submitted(id);
            }
            let id = run.take_hudless();
            if id != 0 {
                crate::streamline::hudless_submitted(id);
            }
        }
        let _hot = crate::shadow::hot();
        let was_working = working(true);
        submitting(1, runs.len());
        let heaps_on = crate::port_journal::on();
        let heaps_mark = if late { crate::port_journal::needed() } else { 0 };
        let first_heaps = (late && heaps_mark == 0 && heap_sync_first()).then(crate::descriptor::begin_sync_heaps);
        SPLIT[11].fetch_add(called.elapsed().as_nanos() as u64, Ordering::Relaxed);
        // Overlap kernel `GetWriteWatch` and coalesced view-guard checks
        // (`victory-ask`) with `card_steps` planning and flight checks
        // (`VICTORY_ASK_FIRST=1`). Each closed `HostList` already holds a
        // pre-computed `Arc<ListFront>` built on `victory-thin` worker threads
        // at `HostList::close()`, so collecting `orig_fronts` and launching
        // `victory-ask` takes <0.05 ms on the submitting thread.
        let scan_began = std::time::Instant::now();
        let orig_fronts = scan_fronts(runs, wide_textures());
        let mut early_scan_ns = scan_began.elapsed().as_nanos() as u64;
        let mut early_ask = (late && crate::watch::first()).then(|| {
            let ask_began = std::time::Instant::now();
            let (ranges, view_ranges, _) = extract_ask_and_pending(&orig_fronts, false);
            early_scan_ns += ask_began.elapsed().as_nanos() as u64;
            crate::watch::ask_first_all(ranges, view_ranges)
        });
        let ahead = Split::begin();
        stage.next("submit: steps given to the card");
        // Flights in the air ([`late`]): a submission that is waited for
        // settles them first, one sent ahead only if preparing it reads
        // what they write.
        // Or the reads are done on the card, behind the flights.
        let mut own = if late { self.card_steps(runs, publish && off_line()) } else { None };
        let mut own_slots = own.as_mut().and_then(card_steps::Taken::slots);
        let mut own_record = own.as_mut().and_then(card_steps::Taken::record);
        ahead.part(12);
        stage.next("submit: waiting for flights it reads from");
        let mut waited_for_flights = false;
        if let Some(taken) = &own
            && !taken.placed_wait().is_empty()
        {
            if let Some(first) = early_ask.take() {
                first.wait();
            }
            card_steps::wait_for_placed(taken.placed_wait());
            waited_for_flights = true;
        }
        if !late {
            if let Some(first) = early_ask.take() {
                first.wait();
            }
            self.settle(&mut submitted, WHY_SYNC);
            waited_for_flights = true;
        } else if own.is_none()
            && let Some(why) = late_blocked(runs)
        {
            if let Some(first) = early_ask.take() {
                first.wait();
            }
            waited_for_flights = true;
            if relay_exact() && why == WHY_READ {
                // Only until the flights that may write what is read have
                // landed: their copy-back's end, not the card's other work.
                relay_wait(why, |line| {
                    blocked_by(line.blocking(), runs, false).is_none() && !card_steps::copied_read(&card_steps::copies(line), runs)
                });
            } else {
                self.settle(&mut submitted, why);
            }
        }
        ahead.part(13);
        // Descriptors the title copied into placed heaps directly, before
        // command lists that index those slots are submitted.
        let heaps_synced = match first_heaps {
            Some(first) if !waited_for_flights => first,
            first => {
                if let Some(first) = first {
                    std::mem::forget(first);
                }
                if heaps_mark != 0 && !waited_for_flights {
                    crate::descriptor::begin_sync_heaps_after(heaps_mark)
                } else {
                    crate::descriptor::begin_sync_heaps()
                }
            }
        };
        // That list runs first, and is one of the submission's from here on.
        let with: Vec<&HostList>;
        let all_fronts: Vec<std::sync::Arc<ListFront>>;
        let runs = match &own {
            Some(own) => {
                with = std::iter::once(own.list()).chain(runs.iter().copied()).collect();
                let mut combined = Vec::with_capacity(orig_fronts.len() + 1);
                combined.push(own.list().front_summary(wide_textures()));
                combined.extend(orig_fronts);
                all_fronts = combined;
                &with[..]
            }
            None => {
                all_fronts = orig_fronts;
                runs
            }
        };
        let parts: Vec<usize> = parts.iter().map(|&n| n + usize::from(own.is_some())).collect();
        let parts = place::submission_parts(
            &parts,
            all_fronts.iter().map(|front| front.has_placed),
        );
        stage.next("submit: the sweep");
        let behind = late && flying();
        // Before this submission counts as started: what the sweep lets go
        // of is named by no list, and nothing runs now (behind flights the
        // sweep waits for a submission that finds none in the air: there is
        // one at every present).
        static SWEPT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        if !behind {
            if upcheck::on() {
                upcheck::at_rest(self);
            }
            sweep();
            SWEPT.store(now_ms(), Ordering::Relaxed);
        } else if late_free_present() && now_ms() > SWEPT.load(Ordering::Relaxed) + 1500 {
            // Every `sweep()` callee checks reference counts / idle age and
            // retires live GPU objects through `retire()`, so only the optional
            // `VICTORY_UPCHECK=1` consistency checker needs a synchronous drain.
            if upcheck::on() {
                self.settle(&mut submitted, WHY_SYNC);
                upcheck::at_rest(self);
            }
            sweep();
            SWEPT.store(now_ms(), Ordering::Relaxed);
        }
        let behind = late && flying();
        stage.next("submit: gathering what to ask about");
        let this_submission = STARTED.fetch_add(1, Ordering::AcqRel) + 1;
        // The ranges shaders write are counted for it (with the relay).
        crate::shadow::preparing(this_submission);
        let started = std::time::Instant::now();
        ahead.part(14);
        #[cfg(feature = "diagnostics")]
        let lock = (started - called).as_micros() as u64;
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::Submissions, 1);
        let mut lists: Vec<Option<ID3D12CommandList>> = Vec::with_capacity(2 * runs.len());
        // Where each run's lists start in `lists`.
        let mut firsts = Vec::with_capacity(runs.len());
        let mut batch = Batch::default();
        let split = Split::begin();
        // The time a settle of flights takes inside this preparing: the
        // wait for the card and the copy-back have their own places on the
        // frame line (run 92 showed them twice, "preparing" 250 ms for 135).
        let mut settled = std::time::Duration::ZERO;
        // One write-watch + view-guard asking for everything the submission
        // refreshes (`VICTORY_ASK_ONCE`), reusing the cached `ListFront`s built
        // at `HostList::close()`.
        let declared = declared_writes_from(&all_fronts);
        if crate::watch::once() {
            let (own_ask_ranges, own_view_ranges): (Vec<(usize, usize)>, Vec<(usize, usize)>) = if own.is_some() {
                let mut k = Vec::new();
                let mut v = Vec::new();
                for r in &all_fronts[0].refreshes {
                    if r.1.is_guarded() {
                        v.push((r.2, r.3));
                    } else if r.4 {
                        k.push((r.2, r.3));
                    }
                }
                (k, v)
            } else {
                (Vec::new(), Vec::new())
            };
            let (mut ranges, mut view_ranges, pending) = if early_ask.is_some() {
                (Vec::new(), Vec::new(), if behind { extract_pending(&all_fronts) } else { Vec::new() })
            } else {
                extract_ask_and_pending(&all_fronts, behind)
            };
            SPLIT[8].fetch_add(split.so_far() + early_scan_ns, Ordering::Relaxed);
            stage.next("submit: asking the write watch");
            if let Some(first) = early_ask.take() {
                first.wait();
                if !own_ask_ranges.is_empty() || !own_view_ranges.is_empty() {
                    crate::watch::ask_more_all(&own_ask_ranges, &own_view_ranges);
                }
            } else {
                crate::watch::ask_once_all(&ranges, &view_ranges);
            }
            split.part(0);
            stage.next("submit: title bytes under flights' writes");
            // Behind flights: the title wrote memory that a flight's shaders
            // may write too, and this submission refreshes it. The flights
            // are settled, and the asking made again: the copy-back wrote
            // title memory, which other copies of it must see.
            if upcheck::on() {
                upcheck::order(runs);
                if behind {
                    upcheck::reads(runs);
                }
            }
            let stale = if behind { filter_stale_under_flights(pending) } else { Vec::new() };
            if !stale.is_empty() {
                if ranges.is_empty() && view_ranges.is_empty() {
                    (ranges, view_ranges, _) = extract_ask_and_pending(&all_fronts, false);
                }
                let settling = std::time::Instant::now();
                self.settle_stale(&mut submitted, runs, stale, &ranges, &view_ranges);
                settled += settling.elapsed();
            }
        } else if behind && !stale_under_flights(runs).is_empty() {
            let settling = std::time::Instant::now();
            self.settle(&mut submitted, WHY_STALE);
            settled += settling.elapsed();
        }
        split.part(1);
        // What flights in the air may write.
        let air = line().written.clone();
        stage.next("submit: refreshes ahead of writes");
        if refresh_front() {
            batch.refresh_front_from(&all_fronts, &parts);
        } else if ahead_of_writes() {
            batch.refresh_ahead(runs, |list, i| own.as_ref().is_some_and(|own| own.takes(list, i)));
        }
        stage.next("submit: the lists' steps");
        let mut prelude_ns = 0u64;
        let mut planned_preludes: Vec<(usize, usize, Option<PreludePlan>)> = Vec::new();
        let mut deferred_preludes: Vec<(usize, SendWork)> = Vec::new();
        let mut prelude_seen = std::collections::HashSet::<usize, std::hash::BuildHasherDefault<AddressHash>>::default();
        let mut distinct_preludes = true;
        let need_cross_queue = if !runs.is_empty() {
            CROSS_QUEUE_BARRIER.swap(false, Ordering::AcqRel)
        } else {
            false
        };
        // A8: leave empty title lists out of the submission (opt-in, off by
        // default). Never while capturing frames, never the internal own list
        // at run 0, never a run that planned a prelude (it carries texture
        // transitions), and never the last run of a part — so every
        // `ExecuteCommandLists` slice between the cuts keeps at least one list.
        let skip_untouched = title_runs && skip_untouched_lists() && !capturing_frames();
        let keep_last = if skip_untouched { skip_keep_last(&parts, runs.len()) } else { Vec::new() };
        for (run_idx, list) in runs.iter().enumerate() {
            let taken_flags = own.as_ref().and_then(|o| o.for_list(list));
            list.run_deferred(&mut batch, &air, |i| {
                taken_flags.is_some_and(|flags| flags.get(i).copied().unwrap_or(false))
            });
            firsts.push(lists.len());
            let uploads = list.prelude_uploads(&mut batch);
            let prelude_began = std::time::Instant::now();
            let mut planned_here = false;
            if let Some(plan) = list.plan_prelude(uploads, need_cross_queue && run_idx == 0) {
                planned_here = true;
                if !publish {
                    let ptr = std::ptr::from_ref(*list) as usize;
                    if !prelude_seen.insert(ptr) {
                        distinct_preludes = false;
                    }
                }
                let slot_idx = lists.len();
                lists.push(None);
                planned_preludes.push((slot_idx, run_idx, Some(plan)));
            }
            prelude_ns += prelude_began.elapsed().as_nanos() as u64;
            if run_idx == 0
                && let Some(rec) = own_record.take()
            {
                let slot_idx = lists.len();
                lists.push(None);
                deferred_preludes.push((slot_idx, SendWork::CardSteps(rec)));
            } else if skip_untouched
                && !(own.is_some() && run_idx == 0)
                && !planned_here
                && !keep_last[run_idx]
                && list.skippable_for_submit()
            {
                // Nothing recorded does any work (`run_deferred` had no steps,
                // no direct barrier/query/indirect/marker either): leave the
                // list out. It stays in `runs` for its allocator reset, and
                // `firsts` keeps its entry, so the parts/cuts index structure
                // is unchanged — a skipped run simply contributes no slot.
                SKIPPED_UNTOUCHED.fetch_add(1, Ordering::Relaxed);
            } else {
                lists.push(list.list.cast().ok());
            }
        }
        if !planned_preludes.is_empty() {
            if publish {
                // Hand off D3D12 prelude recording to `victory-send` so the
                // preparing lane pays only the sequential state-swap plan.
                deferred_preludes.reserve(planned_preludes.len());
                for (slot_idx, _, plan) in planned_preludes {
                    if let Some(plan) = plan {
                        deferred_preludes.push((slot_idx, SendWork::Prelude(plan)));
                    }
                }
            } else {
                let record_began = std::time::Instant::now();
                if planned_preludes.len() >= 2 && distinct_preludes && wide_refresh() {
                    #[derive(Clone, Copy)]
                    struct RunPtrs(*const *const HostList, usize);
                    // SAFETY: `runs` and `run_ptrs` outlive `wide_each`, which joins before returning.
                    unsafe impl Send for RunPtrs {}
                    unsafe impl Sync for RunPtrs {}
                    struct PlanPtr(*mut (usize, usize, Option<PreludePlan>), usize);
                    impl PlanPtr {
                        /// # Safety
                        /// Task `i < self.1` has exclusive access to slot `i`.
                        #[inline]
                        unsafe fn take(&self, i: usize) -> (usize, PreludePlan) {
                            debug_assert!(i < self.1);
                            // SAFETY: disjoint slot `i` owned exclusively by task `i`.
                            let slot = unsafe { &mut *self.0.add(i) };
                            (slot.1, slot.2.take().expect("prelude plan present"))
                        }
                    }
                    // SAFETY: each task `i` accesses only its disjoint slot `i`.
                    unsafe impl Send for PlanPtr {}
                    unsafe impl Sync for PlanPtr {}
                    struct CmdSlots(*mut Option<ID3D12CommandList>, usize);
                    impl CmdSlots {
                        /// # Safety
                        /// Task `i < self.1` has exclusive access to slot `i`.
                        #[inline]
                        unsafe fn put(&self, i: usize, cmd: Option<ID3D12CommandList>) {
                            debug_assert!(i < self.1);
                            // SAFETY: disjoint slot `i` owned exclusively by task `i`.
                            unsafe { *self.0.add(i) = cmd };
                        }
                    }
                    // SAFETY: each task `i` writes only its disjoint slot `i`.
                    unsafe impl Send for CmdSlots {}
                    unsafe impl Sync for CmdSlots {}

                    let run_ptrs: Vec<*const HostList> = runs.iter().map(|&l| std::ptr::from_ref(l)).collect();
                    let count = planned_preludes.len();
                    let mut cmds: Vec<Option<ID3D12CommandList>> = vec![None; count];
                    let ptrs = RunPtrs(run_ptrs.as_ptr(), run_ptrs.len());
                    let plans = PlanPtr(planned_preludes.as_mut_ptr(), count);
                    let out = CmdSlots(cmds.as_mut_ptr(), count);
                    crate::shadow::wide_each(count, move |i| {
                        let ptrs = ptrs;
                        // SAFETY: task `i` exclusively owns slot `i`; `run_idx < ptrs.1`.
                        let (run_idx, plan) = unsafe { plans.take(i) };
                        debug_assert!(run_idx < ptrs.1);
                        // SAFETY: `runs` outlives `wide_each`, and all `planned_preludes` target distinct `HostList`s.
                        let list = unsafe { &**ptrs.0.add(run_idx) };
                        let cmd = list.record_prelude(plan);
                        // SAFETY: task `i` exclusively owns slot `i`.
                        unsafe { out.put(i, cmd) };
                    });
                    drop(run_ptrs);
                    for ((slot_idx, _, _), cmd) in planned_preludes.into_iter().zip(cmds) {
                        lists[slot_idx] = cmd;
                    }
                } else {
                    for (slot_idx, run_idx, plan) in planned_preludes {
                        if let Some(plan) = plan {
                            lists[slot_idx] = runs[run_idx].record_prelude(plan);
                        }
                    }
                }
                prelude_ns += record_began.elapsed().as_nanos() as u64;
            }
        }
        if prelude_ns != 0 {
            SPLIT[18].fetch_add(prelude_ns, Ordering::Relaxed);
        }
        batch.fill();
        stage.next("submit: the last refreshes");
        batch.flush();
        crate::watch::ask_once_end();
        split.part(2);
        stage.next("submit: snapshots");
        // The snapshots of the ranges shaders may write, if they were left
        // for now (`crate::shadow::wide_back`): the refreshes are done, the
        // lists have not gone to the card. With `VICTORY_SNAP_BESIDE=1` they
        // run on the kept worker threads while this thread prepares card copies.
        let mut snapping: Option<crate::shadow::Beside> = None;
        {
            #[cfg(feature = "diagnostics")]
            let snapshots = std::time::Instant::now();
            if snap_beside() {
                snapping = Some(crate::shadow::snapshots_beside());
            } else {
                crate::shadow::take_snapshots();
            }
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::SnapshotUs, snapshots.elapsed().as_micros() as u64);
        }
        let snapped = |snapping: &mut Option<crate::shadow::Beside>| {
            if let Some(s) = snapping.take() {
                #[cfg(feature = "diagnostics")]
                let waiting = std::time::Instant::now();
                s.join();
                #[cfg(feature = "diagnostics")]
                crate::copystat::add(crate::copystat::C::SnapshotUs, waiting.elapsed().as_micros() as u64);
            }
        };
        split.part(3);
        stage.next("submit: copies in the card's memory");
        // Copies in the card's memory: what changed on their CPU side goes
        // up ahead of the lists, and a compare of what the shaders may
        // write follows them in the same submission.
        let flown = late && relay();
        if flown && !publish && self.card_results_low() {
            snapped(&mut snapping);
            let settling = std::time::Instant::now();
            self.settle(&mut submitted, WHY_MOST);
            settled += settling.elapsed();
        }
        // What shaders may write through views they pick: last, so that no
        // refresh of this submission leaves it alone.
        let picked = crate::picked::declare(runs);
        for (shadow, at, len) in &picked.written {
            shadow.writing(*at, *len);
        }
        let (mut card, card_sync_cmd, mut card_order, mut card_own, card_take) = if publish {
            let take = self.card_take(
                &declared,
                &picked,
                Some(&mut *QUEUE_ORDER.lock().unwrap_or_else(|e| e.into_inner())),
            );
            (None, None, None, None, take)
        } else {
            match self.card_before(&declared, &picked, flown) {
                Some(cb) => (Some(cb.plan), cb.sync_cmd, cb.order, cb.own, None),
                None => (None, None, None, None, None),
            }
        };
        let tail_began = std::time::Instant::now();
        // Ensure all background snapshots finished before the submission executes
        // or modifies placed copies.
        snapped(&mut snapping);
        // The sends are taken: from here on the references hold what the
        // copies in the lists put.
        for (shadow, at, bytes) in batch.placed.drain(..) {
            shadow.placed_copy(at, &bytes);
        }
        CARD_SPLIT[3].fetch_add(tail_began.elapsed().as_nanos() as u64, Ordering::Relaxed);
        if let Some(check) = card.as_ref().and_then(|c| c.check.clone()) {
            lists.push(Some(check));
        }
        split.part(4);
        if publish {
            *submitted += 1;
            let back = crate::picked::with(declared, &picked.written);
            let mut texture_back_ranges = Vec::new();
            for list in runs {
                texture_back_ranges.extend(list.deferred().texture_backs.iter().map(crate::texback::Back::range));
            }
            let writes = runs.iter().flat_map(|l| l.deferred().writes.clone()).collect();
            let prep_us = started.elapsed().saturating_sub(settled).as_micros() as u64;
            SUBMISSION_US[0].fetch_add(prep_us, Ordering::Relaxed);
            note_hitch_us(HITCH_PREP, prep_us);
            submitting(0, 0);
            #[cfg(feature = "diagnostics")]
            crate::copystat::submission_ends(lock);
            let handoff = Handoff {
                number: this_submission,
                fence: *submitted,
                lists,
                preludes: deferred_preludes,
                firsts,
                parts,
                take: card_take,
                flown,
                heaps: heaps_synced,
                heaps_on,
                slots: own_slots.take(),
            };
            let sent = Sent {
                number: this_submission,
                card: None,
                back,
                own,
                texture_back_ranges,
                writes,
                handoff: Some(Box::new(handoff)),
            };
            working(was_working);
            return Some((submitted, sent));
        }
        stage.next("submit: waiting for the heaps' records");
        let heaps_began = std::time::Instant::now();
        drop(heaps_synced);
        crate::port_journal::heaps_waited(heaps_began.elapsed().as_nanos() as u64, heaps_on);
        let post_heaps = std::time::Instant::now();
        // The slots that waited for a texture's host copy, before the
        // lists that may read them run.
        crate::descriptor::make_waiting();
        // Sync dirty 4 KiB pages of `DEFAULT` VRAM shader metadata tables
        // (`SLOT_STRIDES`, `SLOT_VIEW_ADDRESSES`) before the lists read them.
        let card_tables_sync = self.record_card_tables_prelude();
        SPLIT[19].fetch_add(post_heaps.elapsed().as_nanos() as u64, Ordering::Relaxed);
        if let Some((ref cmd, _, _)) = card_tables_sync {
            lists.insert(0, Some(cmd.clone()));
            firsts.iter_mut().for_each(|first| *first += 1);
        }
        if let Some(ref sync_cmd) = card_sync_cmd {
            lists.insert(0, Some(sync_cmd.clone()));
            firsts.iter_mut().for_each(|first| *first += 1);
        }
        if let Some((plan, own)) = card.as_mut().zip(card_own.take()) {
            let wait_began = std::time::Instant::now();
            plan.sends = Some(own.memory());
            CARD_SPLIT[3].fetch_add(wait_began.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        split.part(15);
        let prepared = std::time::Instant::now();
        stage.next("submit: sending");
        // When it runs on the card, for the timeline.
        #[cfg(feature = "diagnostics")]
        let stamp = stamps::take();
        #[cfg(feature = "diagnostics")]
        if let Some((ahead, behind)) = stamp.and_then(stamps::lists) {
            lists.insert(0, Some(ahead));
            lists.push(Some(behind));
            firsts.iter_mut().for_each(|first| *first += 1);
        }
        #[cfg(feature = "diagnostics")]
        let sending = crate::timeline::ticks();
        crate::tilepool::map_pending();
        if late {
            *submitted += 1;
            #[cfg(feature = "diagnostics")]
            if let Some([front, behind]) = self.span_lists() {
                lists.insert(0, Some(front));
                lists.push(Some(behind));
                firsts.iter_mut().for_each(|first| *first += 1);
            }
            let cuts: Vec<usize> = parts.iter().filter_map(|&n| firsts.get(n).copied()).collect();
            // SAFETY: closed lists; the fence is ours.
            let signalled = unsafe {
                let mut from = 0;
                for to in cuts.into_iter().chain([lists.len()]) {
                    self.queue.ExecuteCommandLists(&lists[from..to]);
                    // `card_sync_cmd` is in the first slice (`lists[0..]`); release `QUEUE_ORDER` as soon as it is queued.
                    drop(card_order.take());
                    from = to;
                }
                drop(card_order.take());
                self.queue.Signal(&self.fence, *submitted)
            };
            if let Some((_, prelude, tables)) = card_tables_sync {
                self.return_card_tables_prelude(*submitted, prelude, tables);
            }
            awake::sent(&self.device);
            #[cfg(feature = "diagnostics")]
            crate::timeline::sent(sending, *submitted, stamp);
            self.card_sent();
            stage.next("submit: noting what is in the air");
            if let Err(e) = signalled {
                fail(format_args!("a submission sent ahead could not be followed by a signal ({e})"));
            }
            split.part(5);
            let back = crate::picked::with(declared, &picked.written);
            let mut texture_back_ranges = Vec::new();
            for list in runs {
                texture_back_ranges.extend(list.deferred().texture_backs.iter().map(crate::texback::Back::range));
            }
            let writes = runs.iter().flat_map(|l| l.deferred().writes.clone()).collect();
            let prep_us = (prepared - started).saturating_sub(settled).as_micros() as u64;
            SUBMISSION_US[0].fetch_add(prep_us, Ordering::Relaxed);
            note_hitch_us(HITCH_PREP, prep_us);
            submitting(0, 0);
            #[cfg(feature = "diagnostics")]
            crate::copystat::submission_ends(lock);
            let sent = Sent {
                number: this_submission,
                card,
                back,
                own,
                texture_back_ranges,
                writes,
                handoff: None,
            };
            let _ = card_take;
            working(was_working);
            return Some((submitted, sent));
        }
        // Diagnostics: each list on its own, timed (`VICTORY_GPU_TIMING`).
        let cuts: Vec<usize> = parts.iter().filter_map(|&n| firsts.get(n).copied()).collect();
        #[cfg(feature = "diagnostics")]
        let groups: Vec<&[Option<ID3D12CommandList>]> = if timing() {
            if let Some(ref sync_cmd) = card_sync_cmd {
                // SAFETY: closed upload sync list executed before individual timed lists.
                unsafe { self.queue.ExecuteCommandLists(&[Some(sync_cmd.clone())]) };
                drop(card_order.take());
            }
            if let Some((ref cmd, _, _)) = card_tables_sync {
                // SAFETY: closed prelude list synced before individual timed lists.
                unsafe { self.queue.ExecuteCommandLists(&[Some(cmd.clone())]) };
            }
            firsts
                .iter()
                .zip(firsts.iter().skip(1).chain([&lists.len()]))
                .map(|(&a, &b)| &lists[a..b])
                .collect()
        } else {
            std::iter::once(0)
                .chain(cuts.iter().copied())
                .zip(cuts.iter().copied().chain([lists.len()]))
                .map(|(a, b)| &lists[a..b])
                .collect()
        };
        #[cfg(not(feature = "diagnostics"))]
        let groups: Vec<&[Option<ID3D12CommandList>]> = std::iter::once(0)
            .chain(cuts.iter().copied())
            .zip(cuts.iter().copied().chain([lists.len()]))
            .map(|(a, b)| &lists[a..b])
            .collect();
        #[cfg(feature = "diagnostics")]
        let individual = timing();
        #[cfg(not(feature = "diagnostics"))]
        let individual = false;
        submitting(2, runs.len());
        for (i, group) in groups.iter().enumerate() {
            // A skipped empty title list (A8) contributes no slot: with
            // per-list timing its group is empty, and there is nothing to send
            // or measure. Never empty when the skip flag is off.
            if group.is_empty() {
                continue;
            }
            let started = std::time::Instant::now();
            // SAFETY: closed lists; the fence and event are ours.
            unsafe {
                self.queue.ExecuteCommandLists(group);
                drop(card_order.take());
                // The call boundary orders the GPU and decays buffers;
                // no CPU wait is needed between these groups.
                if !individual && i + 1 < groups.len() {
                    continue;
                }
                *submitted += 1;
                self.card_sent();
                let waited = self
                    .queue
                    .Signal(&self.fence, *submitted)
                    .and_then(|()| self.fence.SetEventOnCompletion(*submitted, self.event));
                #[cfg(feature = "diagnostics")]
                crate::timeline::sent(sending, *submitted, stamp);
                match waited {
                    Ok(()) => {
                        working(false);
                        #[cfg(feature = "diagnostics")]
                        let _card = crate::timeline::card_wait(Some(*submitted));
                        cardwait::wait(self.event, "host submit", || {});
                        stood(started);
                        working(true);
                    }
                    Err(e) => tracing::warn!(error = %e, "host submission not waited for"),
                }
            }
            self.verify_texture_readback_fence(*submitted);
            // With timing on each group is one of `runs` (and the compare
            // of copies in the card's memory, with the last): every
            // command's time on the card goes to the sums by pipeline.
            #[cfg(feature = "diagnostics")]
            if timing() {
                // SAFETY: a plain query.
                let frequency = unsafe { self.queue.GetTimestampFrequency() }.unwrap_or(1);
                for (ms, op) in runs[i].slowest(frequency, usize::MAX) {
                    crate::copystat::command_took(&op, ms);
                }
            }
            // A submission of one list was never named here (`groups.len()
            // > 1` was the test): the two 50 ms lists of the gameplay
            // frame, each a submission of its own, printed nothing.
            #[cfg(feature = "diagnostics")]
            if timing() && started.elapsed() > std::time::Duration::from_millis(50) {
                // SAFETY: a plain query.
                let frequency = unsafe { self.queue.GetTimestampFrequency() }.unwrap_or(1);
                let commands = runs[i].notes.lock().unwrap_or_else(|e| e.into_inner()).len();
                tracing::warn!(ms = started.elapsed().as_millis(), commands, "slow host list");
                for (ms, op) in runs[i].slowest(frequency, 6) {
                    tracing::warn!("slow list command, {ms:.1} ms: {op}");
                }
            }
            let _ = (i, started);
        }
        if let Some((_, prelude, tables)) = card_tables_sync {
            // Synchronous submission has already completed on the GPU.
            self.return_card_tables_prelude(0, prelude, tables);
        }
        let _ = &firsts;
        FINISHED.store(this_submission, Ordering::Release);
        bury(this_submission);
        let gpu = prepared.elapsed();
        let prep_us = (prepared - started).as_micros() as u64;
        SUBMISSION_US[0].fetch_add(prep_us, Ordering::Relaxed);
        SUBMISSION_US[1].fetch_add(gpu.as_micros() as u64, Ordering::Relaxed);
        note_hitch_us(HITCH_PREP, prep_us);
        #[cfg(feature = "diagnostics")]
        crate::copystat::card_waited(gpu.as_micros() as u64, || {
            let pipelines: std::collections::BTreeSet<String> = runs
                .iter()
                .flat_map(|l| l.pipelines.lock().unwrap_or_else(|e| e.into_inner()).clone())
                .collect();
            let text = format!("{} lists, pipelines {pipelines:?}", runs.len());
            text.chars().take(1200).collect()
        });
        // The host resets a device whose submission runs for about 2 s.
        if gpu > std::time::Duration::from_millis(250) {
            let pipelines: std::collections::BTreeSet<String> = runs
                .iter()
                .flat_map(|l| l.pipelines.lock().unwrap_or_else(|e| e.into_inner()).clone())
                .collect();
            tracing::warn!(ms = gpu.as_millis(), lists = runs.len(), ?pipelines, "slow host submission");
        }
        // SAFETY: a plain query.
        if unsafe { self.device.GetDeviceRemovedReason() }.is_err() {
            fail(format_args!(
                "host GPU device removed after a submission of {} lists{}{}",
                runs.len(),
                self.removal_data(runs),
                last_notes(runs)
            ));
        }
        submitting(3, runs.len());
        stage.next("submit: copying back");
        // What shaders wrote goes back before the bottom-of-pipe writes,
        // which tell the title the GPU is done; each range once per
        // submission, however many dispatches declared it (the world's
        // passes declare the same big ranges dozens of times).
        let copying = std::time::Instant::now();
        // For copies in the card's memory the compare has run there: the
        // pieces that differ are fetched and merged.
        if let Some(card) = &card {
            self.card_back(card, &mut submitted, &mut std::collections::HashSet::new());
        }
        let back = crate::picked::with(declared, &picked.written);
        hand_back(&back);
        if let Some(card) = card {
            self.card_done(card);
        }
        #[cfg(feature = "diagnostics")]
        if !back.is_empty() {
            crate::copystat::add(crate::copystat::C::BackSubmissions, 1);
        }
        // Nothing of this submission goes back to the title: no range of
        // shader writes, no value written when it is done. The wait for
        // such a one is only for order and for what the card still holds.
        #[cfg(feature = "diagnostics")]
        if back.is_empty() && runs.iter().all(|l| l.deferred().writes.is_empty()) {
            use crate::copystat::{C, add};
            add(C::NothingBack, 1);
            add(C::NothingBackUs, gpu.as_micros() as u64);
        }
        COPY_BACK[0].fetch_add(copying.elapsed().as_micros() as u64, Ordering::Relaxed);
        for list in runs {
            // Read backs first: a value written at the bottom of the pipe
            // may be what tells the title that they are there.
            read_backs(list);
            for &(at, what, bytes) in &list.deferred().writes {
                what.write(at as *mut u8, bytes);
            }
        }
        self.log_messages();
        submitting(0, 0);
        #[cfg(feature = "diagnostics")]
        crate::copystat::submission_ends(lock);
        // With the relay: nothing is in the air now, so no fetch still to
        // be merged is older than the sends to card copies so far, and
        // their notes can go.
        if relay() {
            crate::shadow::relay_fetched(*QUEUE_ORDER.lock().unwrap_or_else(|e| e.into_inner()));
        }
        working(was_working);
        None
    }

    /// With `VICTORY_D3D12_DRED`: the faulting address and the allocations
    /// it lies in (by the names we give them) or the title memory copy just
    /// below it; for each list that did not finish, the command it stopped
    /// at and what the draws and dispatches in flight there run (or, in
    /// lists that never started, the pipelines they bind).
    fn removal_data(&self, runs: &[&HostList]) -> String {
        let Ok(dred) = self.device.cast::<ID3D12DeviceRemovedExtendedData1>() else {
            return String::new();
        };
        let mut text = String::new();
        let mut fault_va = None;
        // SAFETY: the outputs are the runtime's, valid while the device
        // lives; nodes are walked as linked, histories have their counts.
        unsafe {
            if let Ok(fault) = dred.GetPageFaultAllocationOutput1()
                && fault.PageFaultVA != 0
            {
                let va = fault.PageFaultVA;
                fault_va = Some(va);
                text.push_str(&format!("; page fault at {va:#x}"));
                for (what, head) in [
                    ("inside", fault.pHeadExistingAllocationNode),
                    ("inside freed", fault.pHeadRecentFreedAllocationNode),
                ] {
                    let mut names = Vec::new();
                    let mut node = head;
                    while let Some(n) = node.as_ref()
                        && names.len() < 8
                    {
                        let name = if n.ObjectNameW.is_null() {
                            "unnamed".to_owned()
                        } else {
                            n.ObjectNameW.to_string().unwrap_or_default()
                        };
                        names.push(format!("{name} (type {})", n.AllocationType.0));
                        node = n.pNext;
                    }
                    if !names.is_empty() {
                        text.push_str(&format!("; {what} {names:?}"));
                    }
                }
                text.push_str(&crate::shadow::near(va));
                text.push_str(&crate::descriptor::host::near_heaps(va));
                #[cfg(feature = "diagnostics")]
                text.push_str(&crate::book::at_loss(va));
            }
            // The plain output: the extended one (with marker texts) came
            // back without stopped lists on this host.
            if dred_faults() {
                return text;
            }
            let crumbs = match dred.GetAutoBreadcrumbsOutput() {
                Ok(crumbs) => crumbs,
                Err(e) => {
                    text.push_str(&format!("; no breadcrumbs ({e})"));
                    return text;
                }
            };
            // Every list's progress (done/count), in the runtime's order.
            let mut progress = Vec::new();
            let mut node = crumbs.pHeadAutoBreadcrumbNode;
            while let Some(p) = node.as_ref() {
                let done = p.pLastBreadcrumbValue.as_ref().copied().unwrap_or(0);
                let ours = p.pCommandList.as_ref().map(|l| l.as_raw());
                let index = runs.iter().position(|r| Some(r.list.as_raw()) == ours);
                progress.push(format!("{done}/{} {index:?}", p.BreadcrumbCount));
                node = p.pNext;
            }
            text.push_str(&format!("; breadcrumbs (done/count, list) {progress:?}"));
            let mut plain = crumbs.pHeadAutoBreadcrumbNode;
            while let Some(p) = plain.as_ref() {
                let done = p.pLastBreadcrumbValue.as_ref().copied().unwrap_or(0);
                if done < p.BreadcrumbCount && !p.pCommandHistory.is_null() {
                    let history =
                        std::slice::from_raw_parts(p.pCommandHistory, p.BreadcrumbCount as usize);
                    text.push_str(&format!(
                        "; a list stopped at command {done} of {} (op {})",
                        p.BreadcrumbCount, history[done as usize].0
                    ));
                    let list = p.pCommandList.as_ref().map(|l| l.as_raw());
                    let run = runs.iter().find(|r| Some(r.list.as_raw()) == list);
                    let named = [
                        (!p.pCommandListDebugNameW.is_null()).then(|| p.pCommandListDebugNameW.to_string().unwrap_or_default()),
                        (!p.pCommandListDebugNameA.is_null()).then(|| {
                            std::ffi::CStr::from_ptr(p.pCommandListDebugNameA.cast()).to_string_lossy().into_owned()
                        }),
                    ]
                    .into_iter()
                    .flatten()
                    .next()
                    .unwrap_or_default();
                    text.push_str(&format!(" of \"{named}\""));
                    // Not one of the caller's: by the name.
                    #[cfg(feature = "diagnostics")]
                    let by_name = list_number(&named).and_then(|n| {
                        let all = LIST_NOTES.lock().unwrap_or_else(|e| e.into_inner());
                        all.get(&n).map(|(notes, pipelines, _)| (notes.upgrade(), pipelines.upgrade()))
                    });
                    #[cfg(feature = "diagnostics")]
                    let indirects = run.map(|r| r.indirects.clone()).or_else(|| {
                        let n = list_number(&named)?;
                        LIST_NOTES.lock().unwrap_or_else(|e| e.into_inner()).get(&n)?.2.upgrade()
                    });
                    #[cfg(not(feature = "diagnostics"))]
                    #[allow(clippy::type_complexity)]
                    let by_name: Option<(Option<()>, Option<std::sync::Arc<Mutex<std::collections::BTreeSet<String>>>>)> = None;
                    #[cfg(feature = "diagnostics")]
                    let noted = run.map(|r| r.notes.clone()).or_else(|| by_name.as_ref().and_then(|b| b.0.clone()));
                    let bound = run.map(|r| r.pipelines.clone()).or_else(|| by_name.as_ref().and_then(|b| b.1.clone()));
                    // The k-th marker command is the k-th note.
                    #[cfg(feature = "diagnostics")]
                    let markers: Vec<(u32, String)> = noted.map_or_else(Vec::new, |notes| {
                        let notes = notes.lock().unwrap_or_else(|e| e.into_inner());
                        history
                            .iter()
                            .enumerate()
                            .filter(|(_, op)| **op == D3D12_AUTO_BREADCRUMB_OP_SETMARKER)
                            .zip(notes.iter())
                            .map(|((at, _), (note, range))| {
                                let place = fault_va.zip(*range).map(|(va, r)| fault_in(va, r));
                                (at as u32, format!("{note}{}", place.unwrap_or_default()))
                            })
                            .collect()
                    });
                    #[cfg(not(feature = "diagnostics"))]
                    let markers: Vec<(u32, String)> = Vec::new();
                    #[cfg(not(feature = "diagnostics"))]
                    let _ = fault_va;
                    if done > 0 {
                        text.push_str(&in_flight(history, &markers, done as usize));
                    }
                    #[cfg(feature = "diagnostics")]
                    if let Some(indirects) = indirects {
                        text.push_str(&indirects_around(history, done as usize, &indirects));
                    }
                    // (Without markers a list that stopped midway says what
                    // it may have been at only by what it binds.)
                    if (done == 0 || markers.is_empty())
                        && let Some(bound) = bound
                    {
                        let pipelines = bound.lock().unwrap_or_else(|e| e.into_inner());
                        text.push_str(&format!(", its pipelines {pipelines:?}"));
                    }
                }
                plain = p.pNext;
            }
        }
        text
    }

    /// Moves the debug layer's messages into our log; returns the first
    /// error among them.
    pub(crate) fn log_messages(&self) -> Option<String> {
        let Some(queue) = &self.messages else {
            return None;
        };
        let mut first_error = None;
        // SAFETY: each message is read into a buffer of the size the queue
        // reports, then the queue is emptied.
        unsafe {
            for i in 0..queue.GetNumStoredMessages() {
                let mut size = 0;
                if queue.GetMessage(i, None, &mut size).is_err() || size == 0 {
                    continue;
                }
                let mut buffer = vec![0u64; size.div_ceil(8)];
                let message = buffer.as_mut_ptr().cast::<D3D12_MESSAGE>();
                if queue.GetMessage(i, Some(message), &mut size).is_ok() {
                    let m = &*message;
                    let text = std::slice::from_raw_parts(m.pDescription, m.DescriptionByteLength);
                    let text = String::from_utf8_lossy(text);
                    let text = text.trim_end_matches('\0');
                    tracing::warn!(id = m.ID.0, severity = m.Severity.0, "D3D12: {text}");
                    if m.Severity.0 <= D3D12_MESSAGE_SEVERITY_ERROR.0 && first_error.is_none() {
                        first_error = Some(text.to_owned());
                    }
                }
            }
            queue.ClearStoredMessages();
        }
        first_error
    }

    /// Returns a cached root signature for `bytes`, creating one on first use.
    pub(crate) fn root_signature(&self, bytes: &[u8]) -> windows::core::Result<ID3D12RootSignature> {
        {
            let cache = self.root_signatures.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = cache.get(bytes) {
                return Ok(existing.clone());
            }
        }
        // SAFETY: `bytes` is a freshly serialized D3D12 root signature blob.
        let created: ID3D12RootSignature = unsafe { self.device.CreateRootSignature(0, bytes)? };
        let mut cache = self.root_signatures.lock().unwrap_or_else(|e| e.into_inner());
        Ok(cache.entry(bytes.to_vec()).or_insert(created).clone())
    }

    /// Whether the host GPU supports anisotropic filtering with point mip
    /// sampling (`D3D12_FEATURE_D3D12_OPTIONS19`), queried once per device.
    pub(crate) fn aniso_point_mip_supported(&self) -> bool {
        *self.aniso_point_mip.get_or_init(|| {
            let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS19::default();
            // SAFETY: the feature query writes the structure of the given size.
            // Older runtimes may not recognize OPTIONS19; that means no support.
            unsafe {
                self.device.CheckFeatureSupport(
                    D3D12_FEATURE_D3D12_OPTIONS19,
                    (&raw mut options).cast(),
                    size_of_val(&options) as u32,
                )
            }
            .is_ok()
                && options.AnisoFilterWithPointMipSupported.as_bool()
        })
    }

    /// A host render target view of `resource`, valid until it is recorded.
    pub(crate) fn rtv(
        &self,
        resource: Option<&ID3D12Resource>,
        desc: Option<&D3D12_RENDER_TARGET_VIEW_DESC>,
    ) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        let slot = self.next_rtv.fetch_add(1, Ordering::Relaxed) % RTV_RING;
        let handle = D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: self.rtv_start.ptr + (slot * self.rtv_size) as usize,
        };
        // SAFETY: a slot of our heap and a live resource, or none with a
        // description (a typed null view).
        unsafe {
            self.device
                .CreateRenderTargetView(resource, desc.map(|d| d as *const _), handle);
        }
        handle
    }

    /// A host depth view of `resource`, valid until it is recorded.
    pub(crate) fn dsv(
        &self,
        resource: &ID3D12Resource,
        desc: Option<&D3D12_DEPTH_STENCIL_VIEW_DESC>,
    ) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        let slot = self.next_dsv.fetch_add(1, Ordering::Relaxed) % RTV_RING;
        let handle = D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: self.dsv_start.ptr + (slot * self.dsv_size) as usize,
        };
        // SAFETY: a slot of our heap and a live resource.
        unsafe {
            self.device
                .CreateDepthStencilView(resource, desc.map(|d| d as *const _), handle);
        }
        handle
    }

    /// 1-descriptor shader-visible CBV/SRV/UAV fallback heap for directly-indexed root signatures.
    pub(crate) fn fallback_view_heap(&self) -> Option<&ID3D12DescriptorHeap> {
        self.fallback_view
            .get_or_init(|| {
                // SAFETY: plain 1-descriptor shader-visible heap + null SRV initialization.
                unsafe {
                    let heap: ID3D12DescriptorHeap = self
                        .device
                        .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                            Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                            NumDescriptors: 1,
                            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                            NodeMask: 0,
                        })
                        .ok()?;
                    let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                        Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_UINT,
                        ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                            Buffer: D3D12_BUFFER_SRV::default(),
                        },
                    };
                    self.device.CreateShaderResourceView(
                        None,
                        Some(&desc),
                        heap.GetCPUDescriptorHandleForHeapStart(),
                    );
                    Some(heap)
                }
            })
            .as_ref()
    }

    /// 1-descriptor shader-visible Sampler fallback heap for directly-indexed root signatures.
    pub(crate) fn fallback_sampler_heap(&self) -> Option<&ID3D12DescriptorHeap> {
        self.fallback_sampler
            .get_or_init(|| {
                // SAFETY: plain 1-descriptor shader-visible sampler heap initialization.
                unsafe {
                    let heap: ID3D12DescriptorHeap = self
                        .device
                        .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                            Type: D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER,
                            NumDescriptors: 1,
                            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                            NodeMask: 0,
                        })
                        .ok()?;
                    let desc = D3D12_SAMPLER_DESC {
                        Filter: D3D12_FILTER_MIN_MAG_MIP_POINT,
                        AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                        AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                        AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
                        MaxLOD: f32::MAX,
                        ..Default::default()
                    };
                    self.device
                        .CreateSampler(&desc, heap.GetCPUDescriptorHandleForHeapStart());
                    Some(heap)
                }
            })
            .as_ref()
    }
}

impl HostList {
    /// The timestamp heap and its read-back buffer (diagnostics, timing on).
    #[cfg(feature = "diagnostics")]
    fn stamps(&self) -> Option<&(ID3D12QueryHeap, ID3D12Resource)> {
        if !timing() {
            return None;
        }
        self.stamps
            .get_or_init(|| {
                let device = &host()?.device;
                let mut heap: Option<ID3D12QueryHeap> = None;
                let mut back: Option<ID3D12Resource> = None;
                let readback = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() };
                let desc = D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                    Width: u64::from(STAMPS) * 8,
                    Height: 1,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                    ..Default::default()
                };
                // SAFETY: plain object creation.
                unsafe {
                    device
                        .CreateQueryHeap(
                            &D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: STAMPS, NodeMask: 0 },
                            &mut heap,
                        )
                        .ok()?;
                    device
                        .CreateCommittedResource(
                            &readback,
                            D3D12_HEAP_FLAG_NONE,
                            &desc,
                            D3D12_RESOURCE_STATE_COPY_DEST,
                            None,
                            &mut back,
                        )
                        .ok()?;
                }
                Some((heap?, back?))
            })
            .as_ref()
    }

    /// The noted commands that took longest on the GPU, longest first, as
    /// (milliseconds, text) (diagnostics, timing on, after the list ran).
    #[cfg(feature = "diagnostics")]
    fn slowest(&self, frequency: u64, n: usize) -> Vec<(f64, String)> {
        let notes = self.notes.lock().unwrap_or_else(|e| e.into_inner());
        let (Some((_, back)), count) = (self.stamps(), notes.len().min(STAMPS as usize - 1)) else {
            return Vec::new();
        };
        let mut data = std::ptr::null_mut();
        let range = D3D12_RANGE { Begin: 0, End: (count + 1) * 8 };
        // SAFETY: a read-back buffer the finished list resolved into.
        let stamps: Vec<u64> = unsafe {
            if back.Map(0, Some(&range), Some(&mut data)).is_err() {
                return Vec::new();
            }
            let s = std::slice::from_raw_parts(data.cast::<u64>(), count + 1).to_vec();
            back.Unmap(0, None);
            s
        };
        let mut times: Vec<(f64, String)> = (0..count)
            .map(|i| {
                let ticks = stamps[i + 1].saturating_sub(stamps[i]);
                (ticks as f64 * 1e3 / frequency.max(1) as f64, notes[i].0.chars().take(300).collect())
            })
            .collect();
        times.sort_by(|a, b| b.0.total_cmp(&a.0));
        times.truncate(n);
        times
    }

    pub(crate) fn close(&self) {
        if crate::query::occlusion::enabled() {
            let mut queries = self.queries.lock().unwrap_or_else(|e| e.into_inner());
            if crate::query::occlusion::device_lost() {
                queries.taint();
            }
            queries.close(&self.list);
        }
        self.flush_indirect();
        self.left_open[0].store(0, Ordering::Release);
        self.left_open[1].store(0, Ordering::Release);
        let _closing = crate::timeline::span("closing a host list");
        self.twins_to_depth();
        self.textures_back();
        let scratch = self.indirect_args.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some((scratch, _)) = scratch {
            if close_lean() >= 2 {
                self.deferred().indirect_readable = 0;
            } else {
                self.indirect_common(&scratch);
            }
        }
        self.batches_common();
        self.card_budget_out();
        self.take_coming();
        // Pre-compute `ListFront` once here on the `victory-thin` worker thread
        // (off `victory-submit`) so `early_ask`, `card_steps`, `joinable`, and
        // `refresh_front_from` read it in O(1) without walking `copies`.
        {
            let mut deferred = self.deferred();
            let front = list_front(&deferred.copies, wide_textures());
            deferred.front = Some(std::sync::Arc::new(front));
        }
        crate::cardmeter::end(
            &self.list,
            crate::cardmeter::Span::from_raw(self.pipeline_meter.swap(u32::MAX, Ordering::Relaxed)),
        );
        crate::cardmeter::end_named(
            &self.list,
            crate::cardmeter::Span::from_raw(self.meter.swap(u32::MAX, Ordering::Relaxed)),
            &self.pipelines.lock().unwrap_or_else(|e| e.into_inner()),
        );
        #[cfg(feature = "diagnostics")]
        if let Some((heap, back)) = self.stamps() {
            let count = (self.notes.lock().unwrap_or_else(|e| e.into_inner()).len() as u32).min(STAMPS - 1);
            // SAFETY: an open list, our heap and read-back buffer.
            unsafe {
                self.list.EndQuery(heap, D3D12_QUERY_TYPE_TIMESTAMP, count);
                self.list.ResolveQueryData(heap, D3D12_QUERY_TYPE_TIMESTAMP, 0, count + 1, back, 0);
            }
        }
        // SAFETY: our list.
        if let Err(e) = unsafe { self.list.Close() } {
            fail(format_args!(
                "a host command list did not close ({e}): a command recorded into it was invalid"
            ));
        }
    }

    /// Returns this list's cached [`ListFront`] (built at [`HostList::close`]),
    /// or computes a fresh uncached summary if the list was not closed via
    /// [`HostList::close`] or lacks texture entries when `need_textures` is true.
    pub(super) fn front_summary(&self, need_textures: bool) -> std::sync::Arc<ListFront> {
        let deferred = self.deferred();
        if let Some(ref front) = deferred.front
            && (!need_textures || front.has_textures)
        {
            return front.clone();
        }
        std::sync::Arc::new(list_front(&deferred.copies, need_textures))
    }

    /// `work` finds, on a thread of ours, refreshes that belong at this
    /// place among the list's steps; they are there when the list is closed.
    pub(crate) fn refreshes_coming(&self, work: impl FnOnce() -> Vec<aside::Refresh> + Send + 'static) {
        self.take_coming();
        let at = self.deferred().copies.len();
        let coming = aside::begin(work);
        self.mark_dirty(DIRTY_COMING);
        *self.coming.lock().unwrap_or_else(|e| e.into_inner()) = Some((at, coming));
    }

    /// The refreshes that were still to come are put among the steps.
    fn take_coming(&self) {
        let Some((at, coming)) = self.coming.lock().unwrap_or_else(|e| e.into_inner()).take() else {
            return;
        };
        let found = coming.wait();
        let mut deferred = self.deferred();
        let at = at.min(deferred.copies.len());
        deferred
            .copies
            .splice(at..at, found.into_iter().map(|(shadow, from, to)| Step::Refresh(shadow, from as usize, (to - from) as usize)));
        // `splice` shifts indices at `>= at`, so drop cached indices into `copies`.
        deferred.refresh_idx.clear();
        deferred.constants.clear();
    }

    /// The list recorded upscaling `id` (`crate::streamline`).
    pub(crate) fn mark_upscale(&self, id: u64) {
        self.upscale.store(id, Ordering::Relaxed);
    }

    /// The upscaling the list recorded, taken (0 for none).
    pub(crate) fn take_upscale(&self) -> u64 {
        self.upscale.swap(0, Ordering::Relaxed)
    }

    /// The list recorded copy `id` of the colour without the interface
    /// (`crate::streamline`, frame generation).
    pub(crate) fn mark_hudless(&self, id: u64) {
        self.hudless.store(id, Ordering::Relaxed);
    }

    /// The copy the list recorded (0 for none).
    pub(crate) fn hudless(&self) -> u64 {
        self.hudless.load(Ordering::Relaxed)
    }

    /// As [`HostList::hudless`], taken.
    pub(crate) fn take_hudless(&self) -> u64 {
        self.hudless.swap(0, Ordering::Relaxed)
    }

    /// Leaves a freshly reset or created host list open and empty for the
    /// title's next reset (`VICTORY_FRESH_OPEN`), skipping a redundant
    /// close + allocator/list reset pair.
    pub(crate) fn leave_open(&self) {
        if !fresh_open() {
            self.close();
            return;
        }
        self.left_open[0].store(self.title_calls() + 1, Ordering::Release);
        self.left_open[1].store(self.epoch() + 1, Ordering::Release);
    }

    /// Closes the host list if [`HostList::leave_open`] left it open (e.g.
    /// when the title submits a list again without calling Reset).
    pub(crate) fn close_if_left_open(&self) {
        if self.left_open[0].load(Ordering::Acquire) != 0 {
            self.close();
        }
    }

    /// Returns this list's prelude to [`PRELUDES`] after its submission has
    /// finished (`VICTORY_PRELUDE_POOL`).
    pub(crate) fn give_prelude(&self) {
        if !prelude_pool() {
            return;
        }
        let Some(prelude) = self.prelude.lock().unwrap_or_else(|e| e.into_inner()).take() else {
            return;
        };
        let mut kept = PRELUDES.lock().unwrap_or_else(|e| e.into_inner());
        if kept.len() < PRELUDES_KEPT {
            kept.push(prelude);
        }
    }

    /// Marks `bit` in [`Self::dirty`] without an atomic RMW if already set.
    #[inline(always)]
    fn mark_dirty(&self, bit: u16) {
        if self.dirty.load(Ordering::Relaxed) & bit == 0 {
            self.dirty.fetch_or(bit, Ordering::Relaxed);
        }
    }

    /// Only after the list's last submission finished (every one is waited
    /// for).
    pub(crate) fn reset(&self) {
        self.reset_gen.fetch_add(1, Ordering::Relaxed);
        let calls = self.left_open[0].swap(0, Ordering::AcqRel);
        let epoch = self.left_open[1].swap(0, Ordering::AcqRel);
        if calls != 0
            && calls == self.title_calls() + 1
            && epoch == self.epoch() + 1
            && !self.holding.load(Ordering::Relaxed)
            && !self.has_recorded_work()
        {
            // Still freshly open and untouched since `leave_open`: skip D3D12
            // allocator/list reset driver overhead completely.
            self.changed_something();
            self.changed_buffers();
            self._alive.used();
            self.pipeline_meter.store(u32::MAX, Ordering::Relaxed);
            self.meter
                .store(crate::cardmeter::begin(&self.list, crate::cardmeter::Kind::Lists).raw(), Ordering::Relaxed);
            return;
        }
        if calls != 0 {
            // Something touched the open list without closing it first.
            self.flush_indirect();
            let _ = unsafe { self.list.Close() };
        }
        self.give_prelude();
        self.changed_something();
        self.changed_buffers();
        #[cfg(feature = "diagnostics")]
        let started = std::time::Instant::now();
        let _resetting = crate::timeline::span("resetting a host list");
        self._alive.used();
        self.upscale.store(0, Ordering::Relaxed);
        self.hudless.store(0, Ordering::Relaxed);
        self.holding.store(false, Ordering::Relaxed);
        let dirty = self.dirty.swap(0, Ordering::Relaxed);
        if dirty & DIRTY_INDIRECT_RUN != 0 {
            *self.indirect_run.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
        if dirty & DIRTY_COMING != 0 {
            *self.coming.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
        if crate::query::occlusion::enabled() {
            self.queries.lock().unwrap_or_else(|e| e.into_inner()).reset();
        }
        let (texture_backs, shared_uploads) = if dirty & DIRTY_DEFERRED != 0 {
            let mut taken = std::mem::take(
                &mut *self.deferred.lock().unwrap_or_else(|e| e.into_inner()),
            );
            // Drop COM resources and return pooled buffers completely outside
            // `self.deferred`'s mutex while preserving container capacity up to
            // `KEEP_BYTES`.
            let late_drops = taken.clear_and_take_drops();
            let mut slot = self.deferred.lock().unwrap_or_else(|e| e.into_inner());
            if slot.copies.is_empty() && slot.uploads.is_empty() && slot.kept.is_empty() {
                *slot = taken;
            }
            late_drops
        } else {
            (Vec::new(), Vec::new())
        };
        if dirty & DIRTY_STATES != 0 {
            self.states.lock().unwrap_or_else(|e| e.into_inner()).clear();
        }
        if dirty & DIRTY_TWINS != 0 {
            self.twins.lock().unwrap_or_else(|e| e.into_inner()).clear();
        }
        self.twins_writing.store(false, Ordering::Relaxed);
        self.has_twins.store(false, Ordering::Relaxed);
        self.has_prelude_uploads.store(false, Ordering::Relaxed);
        self.has_placed.store(false, Ordering::Relaxed);
        self.has_direct_barrier.store(false, Ordering::Relaxed);
        if dirty & DIRTY_PIPELINES != 0 {
            self.pipelines.lock().unwrap_or_else(|e| e.into_inner()).clear();
        }
        #[cfg(feature = "diagnostics")]
        if dirty & DIRTY_INDIRECTS != 0 {
            self.indirects.lock().unwrap_or_else(|e| e.into_inner()).clear();
        }
        #[cfg(feature = "diagnostics")]
        if dirty & DIRTY_NOTES != 0 {
            self.notes.lock().unwrap_or_else(|e| e.into_inner()).clear();
        }
        if dirty & DIRTY_SCRATCH != 0 {
            let mut scratch = self.scratch.lock().unwrap_or_else(|e| e.into_inner());
            (scratch.current, scratch.used) = (0, 0);
            // Every submission of the list has run: nothing reads its
            // scratch memory any more, and the next list to ask takes it.
            if scratch_pool() {
                give_chunks(&mut scratch.chunks);
            }
        }
        if dirty & DIRTY_CARD_SCRATCH != 0 {
            let mut cs = self.card_scratch.lock().unwrap_or_else(|e| e.into_inner());
            (cs.current, cs.used) = (0, 0);
            for chunk in &mut cs.chunks {
                chunk.2 = false;
            }
        }
        let mut held = self.allocator.lock().unwrap_or_else(|e| e.into_inner());
        let (allocator, made) = &mut *held;
        // (A new allocator holds nothing: no reset of its own.)
        let fresh = allocator_refresh(allocator, made, &ALLOCATOR_TRIMS[0]);
        // SAFETY: the list is not executing.
        let reset = unsafe {
            (if fresh { Ok(()) } else { allocator.Reset() }).and_then(|()| self.list.Reset(&*allocator, None))
        };
        drop(held);
        if let Err(e) = reset {
            fail(format_args!("a host command list did not reset ({e})"));
        }
        self.pipeline_meter.store(u32::MAX, Ordering::Relaxed);
        self.meter
            .store(crate::cardmeter::begin(&self.list, crate::cardmeter::Kind::Lists).raw(), Ordering::Relaxed);
        // Reuse only after the old native commands have been discarded.
        drop(texture_backs);
        drop(shared_uploads);
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::ResetNs, started.elapsed().as_nanos() as u64);
    }

    /// Monotonic reset counter bumped on every [`HostList::reset`], letting
    /// per-list recording state (`draw::State`) cache `first_use` metadata
    /// without locking `self.deferred()` on every draw.
    #[inline]
    pub(crate) fn reset_gen(&self) -> u64 {
        self.reset_gen.load(Ordering::Relaxed)
    }

    /// Something changed in this list that bringing a draw's textures and
    /// buffers up to date depends on: a texture's state, a twin, what was
    /// refreshed.
    pub(crate) fn changed_something(&self) {
        self.epoch.store(next_epoch(), Ordering::Relaxed);
    }

    /// See [`HostList::changed_something`].
    pub(crate) fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Relaxed)
    }

    /// Something changed in this list that cached buffer bindings/refreshes
    /// depend on (reset, deferred title write, deferred GPU write, placed copy).
    #[inline]
    pub(crate) fn changed_buffers(&self) {
        self.buf_epoch.store(next_epoch(), Ordering::Relaxed);
    }

    /// See [`HostList::changed_buffers`].
    #[inline]
    pub(crate) fn buf_epoch(&self) -> u64 {
        self.buf_epoch.load(Ordering::Relaxed)
    }

    /// A title call that may record into the list (all but indirect executions
    /// and calls that only change what the next draw or dispatch binds,
    /// `crate::list`): the indirect execution held back, if one is, is
    /// recorded first ([`crate::indirect::merge`]).
    pub(crate) fn title_call(&self) {
        self.title_calls.fetch_add(1, Ordering::Relaxed);
        self.flush_indirect();
    }

    /// The title calls recorded into the list so far.
    pub(crate) fn title_calls(&self) -> u64 {
        self.title_calls.load(Ordering::Relaxed)
    }

    /// Records the indirect execution held back, if one is: before
    /// anything else is recorded into the list.
    pub(crate) fn flush_indirect(&self) {
        if self.holding.load(Ordering::Relaxed) {
            self.record_held(&mut self.indirect_run());
        }
    }

    /// Flushes any held indirect execution and discards the active indirect
    /// merge run before `ClearState(None)` wipes command-list bindings.
    pub(crate) fn clear_indirect(&self) {
        let mut run = self.indirect_run();
        self.record_held(&mut run);
        self.holding.store(false, Ordering::Relaxed);
        *run = None;
    }

    /// As [`HostList::flush_indirect`], with the list's run in hand.
    pub(crate) fn record_held(
        &self,
        run: &mut Option<(crate::indirect::merge::Run, Option<crate::indirect::merge::Held>)>,
    ) {
        if let Some((run, held)) = run.as_mut()
            && let Some(held) = held.take()
        {
            self.holding.store(false, Ordering::Relaxed);
            held.record(&self.list, run);
        }
    }

    /// The list's run of indirect executions ([`crate::indirect::merge`]).
    pub(crate) fn indirect_run(
        &self,
    ) -> std::sync::MutexGuard<'_, Option<(crate::indirect::merge::Run, Option<crate::indirect::merge::Held>)>> {
        self.mark_dirty(DIRTY_INDIRECT_RUN);
        self.indirect_run.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The list's run holds its execution back from here on.
    pub(crate) fn hold_indirect(&self) {
        self.holding.store(true, Ordering::Relaxed);
    }

    /// Whether any deferred steps or texture state transitions have been
    /// recorded into this list since creation or its last [`HostList::reset`].
    pub(crate) fn has_recorded_work(&self) -> bool {
        self.has_prelude_uploads.load(Ordering::Relaxed)
            || !self.deferred().copies.is_empty()
            || !self.states.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
    }

    /// D3D12 resource states that write a texture (RTV, UAV, DSV_WRITE,
    /// COPY_DEST, RESOLVE_DEST). Pure read states on first use (`Entry::Vacant`)
    /// hoist to the list's prelude and never invalidate already-ready readers
    /// in this list.
    const WRITE_STATES: u32 = 0x4 | 0x8 | 0x10 | 0x400 | 0x1000;

    /// Moves a title texture's host copy to `wanted` (a host state) in this
    /// list: the host texture and the state it leaves, if that is a change.
    /// The list's first use of a texture records nothing: its prelude brings
    /// the texture there at submission.
    pub(crate) fn transition(
        &self,
        resource: crate::object::This,
        wanted: u32,
    ) -> Option<(&'static ID3D12Resource, u32)> {
        let copy = crate::resource::host_copy(resource)?;
        // SAFETY: as in `crate::resource::host_resource`; the list's states
        // hold the copy from here on.
        let texture: &'static ID3D12Resource = unsafe { &*std::ptr::from_ref(&copy.texture) };
        let wanted = legal_for(copy.flags(), wanted);
        self.mark_dirty(DIRTY_STATES);
        let mut states = self.states.lock().unwrap_or_else(|e| e.into_inner());
        match states.entry(std::sync::Arc::as_ptr(&copy) as usize) {
            std::collections::hash_map::Entry::Vacant(v) => {
                v.insert((wanted, wanted, copy));
                if wanted == 0 || (wanted & Self::WRITE_STATES) != 0 {
                    self.changed_something();
                }
                None
            }
            std::collections::hash_map::Entry::Occupied(mut o) => {
                let before = std::mem::replace(&mut o.get_mut().1, wanted);
                if before != wanted {
                    self.changed_something();
                }
                (before != wanted).then_some((texture, before))
            }
        }
    }

    /// Narrows an Enhanced `D3D12_TEXTURE_BARRIER` onto this list's per-texture
    /// legacy state tracker when safe (already tracked in a state matching
    /// `expected_before`, non-aliased, non-twin, whole-resource or single
    /// colour subresource). Returns [`BarrierTexTransition::Fallback`] whenever
    /// a `D3D12_GLOBAL_BARRIER` is required for safety — never hoists to the
    /// list prelude so earlier bindless accesses in this list stay ordered.
    pub(crate) fn try_transition_for_barrier(
        &self,
        resource: crate::object::This,
        expected_before: u32,
        wanted_after: u32,
        whole_subresource: bool,
    ) -> BarrierTexTransition {
        if expected_before == 0
            || wanted_after == 0
            || crate::resource::alias_of(resource).is_some()
            || crate::resource::is_alias_source(resource)
            || crate::resource::twin_resource(resource).is_some()
        {
            return BarrierTexTransition::Fallback;
        }
        let Some(copy) = crate::resource::made_copy(resource) else {
            return BarrierTexTransition::Fallback;
        };
        if !whole_subresource && !copy.single_subresource() {
            return BarrierTexTransition::Fallback;
        }
        let legal_before = legal_for(copy.flags(), expected_before);
        let legal_after = legal_for(copy.flags(), wanted_after);
        if legal_before == 0 || legal_after == 0 {
            return BarrierTexTransition::Fallback;
        }
        // SAFETY: as in `HostList::transition`; the list's `states` map holds `copy` alive.
        let texture: &'static ID3D12Resource = unsafe { &*std::ptr::from_ref(&copy.texture) };
        self.mark_dirty(DIRTY_STATES);
        let mut states = self.states.lock().unwrap_or_else(|e| e.into_inner());
        match states.entry(std::sync::Arc::as_ptr(&copy) as usize) {
            std::collections::hash_map::Entry::Occupied(mut o) => {
                let tracked = o.get().1;
                if tracked == legal_after {
                    return BarrierTexTransition::Same(texture, tracked);
                }
                // Only narrow onto a legacy per-texture transition when our
                // tracked state agrees with the title's `AccessBefore` (proving
                // no untracked bindless state divergence occurred in between).
                // Allow combined `DEPTH_READ | SRV` (0xE0) to match either read bit.
                let matches_before = tracked == legal_before
                    || (tracked == (0x20 | 0x40 | 0x80)
                        && (legal_before == (0x40 | 0x80) || legal_before == 0x20));
                if !matches_before {
                    return BarrierTexTransition::Fallback;
                }
                o.get_mut().1 = legal_after;
                self.changed_something();
                BarrierTexTransition::Transition(texture, tracked, legal_after)
            }
            std::collections::hash_map::Entry::Vacant(v) => {
                static VACANT_ON: OnceLock<bool> = OnceLock::new();
                let narrow_vacant = *VACANT_ON.get_or_init(|| {
                    std::env::var_os("VICTORY_NARROW_TEX_VACANT").is_none_or(|v| v != "0")
                });
                if narrow_vacant && legal_before != legal_after {
                    v.insert((legal_before, legal_after, copy));
                    self.changed_something();
                    BarrierTexTransition::Transition(texture, legal_before, legal_after)
                } else {
                    BarrierTexTransition::Fallback
                }
            }
        }
    }

    /// Moves host texture `copy` to `wanted` (a host state) in this list,
    /// as [`HostList::transition`] does a title resource's host copy, and
    /// records the barrier: for textures that are not a title resource's
    /// host copy (colour twins) and for the copies between the two.
    pub(crate) fn settle(&self, copy: &std::sync::Arc<crate::resource::HostTexture>, wanted: u32) {
        let wanted = legal_for(copy.flags(), wanted);
        self.mark_dirty(DIRTY_STATES);
        let mut states = self.states.lock().unwrap_or_else(|e| e.into_inner());
        let before = match states.entry(std::sync::Arc::as_ptr(copy) as usize) {
            std::collections::hash_map::Entry::Vacant(v) => {
                v.insert((wanted, wanted, copy.clone()));
                if wanted == 0 || (wanted & Self::WRITE_STATES) != 0 {
                    self.changed_something();
                }
                None
            }
            std::collections::hash_map::Entry::Occupied(mut o) => {
                let before = std::mem::replace(&mut o.get_mut().1, wanted);
                if before != wanted {
                    self.changed_something();
                }
                (before != wanted).then_some(before)
            }
        };
        drop(states);
        if let Some(before) = before {
            let barrier = transition(
                &copy.texture,
                D3D12_RESOURCE_STATES(before as i32),
                D3D12_RESOURCE_STATES(wanted as i32),
            );
            self.has_direct_barrier.store(true, Ordering::Relaxed);
            // SAFETY: an open list and a live texture.
            unsafe { self.list.ResourceBarrier(&[barrier]) };
        }
    }

    /// A use of title texture `resource` about to be recorded, if it is a
    /// depth texture with a colour twin (false if it is not): of the twin
    /// (`colour`: unordered access) or of the depth texture (depth target,
    /// clear, shader read, copy, resolve), writing it or only reading. The
    /// side used is first brought up to date: by a copy recorded here if
    /// this list wrote the other side since, by the list's prelude if the
    /// list uses the side as it finds it. The twin is left in the
    /// unordered access state; the caller moves the depth texture to the
    /// state its use needs, as for any texture. A twin still ahead when the
    /// list closes is copied then (`twins_to_depth`).
    /// shortcut: every depth target bound for a draw counts as written
    /// (also when the draw only tests), and every unordered access view a
    /// shader names as written; views a shader picks from the heap by a
    /// computed index are not seen here at all.
    pub(crate) fn twin_use(
        &self,
        resource: crate::object::This,
        colour: bool,
        write: bool,
    ) -> bool {
        const UNORDERED_ACCESS: u32 = 0x8;
        // Asked for every texture a draw reads: most have no twin.
        let Some(twin) = crate::resource::twin(resource) else {
            return false;
        };
        let Some(depth) = crate::resource::host_copy(resource) else {
            return false;
        };
        let side = usize::from(colour);
        self.mark_dirty(DIRTY_TWINS);
        let mut twins = self.twins.lock().unwrap_or_else(|e| e.into_inner());
        self.has_twins.store(true, Ordering::Relaxed);
        let u = twins
            .entry(std::sync::Arc::as_ptr(&twin) as usize)
            .or_insert_with(|| TwinUse {
                depth: depth.clone(),
                twin: twin.clone(),
                needs: [false; 2],
                behind: [None; 2],
                writing: false,
                late: false,
            });
        let was = (u.needs, u.behind, u.writing);
        let copy = match u.behind[side] {
            Some(behind) => behind,
            None => {
                u.needs[side] = true;
                false
            }
        };
        u.behind[side] = Some(false);
        match (write, colour) {
            // Shaders write the twin when the draw or dispatch runs: what
            // the same one reads of the depth texture is prepared before
            // (`twins_written`).
            (true, true) => {
                u.writing = true;
                self.twins_writing.store(true, Ordering::Release);
            }
            (true, false) => u.behind[1] = Some(true),
            (false, _) => {}
        }
        if was != (u.needs, u.behind, u.writing) || copy || colour {
            self.changed_something();
        }
        // shortcut: the depth plane's twin is not drawn into the plane
        // here: the pass sets a pipeline and a target of ours, which a list
        // still recording the title's commands cannot take. This use sees
        // the plane as it was; the pass runs when the list closes
        // (`twins_to_depth`). Counted.
        if copy && !colour && twin.plane.is_some() {
            u.late = true;
            crate::resource::PLANES[2].fetch_add(1, Ordering::Relaxed);
        }
        drop(twins);
        if copy {
            self.twin_copy(&depth, &twin, colour);
        } else if colour {
            self.settle(&twin.colour, UNORDERED_ACCESS);
        }
        // The depth plane's twin is written through unordered access too.
        if colour && let Some(plane) = &twin.plane {
            self.settle(plane, UNORDERED_ACCESS);
        }
        true
    }

    /// Records the pass that draws the twin of the depth plane of `depth`
    /// into the plane, if `twin` has one, with the moves to the states the
    /// pass needs; the twin is left in the unordered access state. Only
    /// for a list that records nothing of the title's afterwards
    /// (`record_plane_pass`).
    fn pass_plane(
        &self,
        depth: &std::sync::Arc<crate::resource::HostTexture>,
        twin: &crate::resource::Twin,
    ) {
        const UNORDERED_ACCESS: u32 = 0x8;
        const DEPTH_WRITE: u32 = 0x10;
        const PIXEL_SHADER_RESOURCE: u32 = 0x80;
        let Some(plane) = &twin.plane else { return };
        self.settle(depth, DEPTH_WRITE);
        self.settle(plane, PIXEL_SHADER_RESOURCE);
        record_plane_pass(&self.list, &depth.texture, &plane.texture);
        self.settle(plane, UNORDERED_ACCESS);
    }

    /// Records the copy of a depth texture into its colour twin (`colour`)
    /// or of the twin into the depth texture, with the moves to the copy
    /// states. The twin is left in the unordered access state.
    fn twin_copy(
        &self,
        depth: &std::sync::Arc<crate::resource::HostTexture>,
        twin: &crate::resource::Twin,
        colour: bool,
    ) {
        const UNORDERED_ACCESS: u32 = 0x8;
        const COPY_DEST: u32 = 0x400;
        const COPY_SOURCE: u32 = 0x800;
        let (from, to) = if colour {
            (depth, &twin.colour)
        } else {
            (&twin.colour, depth)
        };
        self.settle(from, COPY_SOURCE);
        self.settle(to, COPY_DEST);
        record_twin_copy(&self.list, &depth.texture, twin, colour);
        self.settle(&twin.colour, UNORDERED_ACCESS);
    }

    /// Before the list closes: the depth textures whose twins it wrote last
    /// are given what was written, and left readable by shaders. Shaders
    /// that pick a view from the heap by a computed index are not seen by
    /// `twin_use` and read the depth texture in lists that never name it
    /// (in a captured frame of the title no table names a shadow
    /// map for reading but the pass that fills the next one).
    fn twins_to_depth(&self) {
        const SHADER_RESOURCE: u32 = 0x40 | 0x80;
        let mut twins = self.twins.lock().unwrap_or_else(|e| e.into_inner());
        let written: Vec<_> = twins
            .values_mut()
            .filter(|u| u.behind[0] == Some(true) || u.late)
            .map(|u| {
                // Not copied again if the list copied since the last write
                // and only the depth plane's pass is left.
                let copy = u.behind[0] == Some(true);
                u.behind[0] = Some(false);
                u.late = false;
                (u.depth.clone(), u.twin.clone(), copy)
            })
            .collect();
        drop(twins);
        for (depth, twin, copy) in &written {
            if *copy {
                self.twin_copy(depth, twin, false);
            }
            // Nothing of the title's is recorded after this: the pass may
            // leave its own pipeline and target set.
            self.pass_plane(depth, twin);
            self.settle(depth, SHADER_RESOURCE);
        }
    }

    /// A draw or dispatch being prepared writes title texture `resource`
    /// through unordered access: if it is of a kind copied back
    /// ([`crate::texback`]), the list copies it when it closes.
    pub(crate) fn texture_written(&self, resource: crate::object::This) {
        if !crate::texback::wanted(resource) {
            return;
        }
        let mut deferred = self.deferred();
        // A target whose ticket went stale (the title reused or remapped the
        // memory it tiles into) must be re-registered, or the read-back
        // would be dropped as one of memory the texture no longer holds.
        let existing = deferred
            .back_wanted
            .iter_mut()
            .find(|target| target.owner() == resource as usize);
        match existing {
            Some(entry) if !entry.fresh() => {
                if let Some(target) = crate::texback::Target::new(resource) {
                    *entry = target;
                }
            }
            None => deferred.back_wanted.extend(crate::texback::Target::new(resource)),
            Some(_) => {}
        }
    }

    /// Before the list closes: the textures its shaders wrote that are copied
    /// back go into read-back buffers ([`crate::texback::record`]).
    fn textures_back(&self) {
        const COPY_SOURCE: u32 = 0x800;
        let wanted = std::mem::take(&mut self.deferred().back_wanted);
        for target in wanted {
            self.settle(&target.copy, COPY_SOURCE);
            if let Some(back) = crate::texback::record(&self.list, target) {
                self.deferred().texture_backs.push(back);
            }
        }
    }

    /// The draw or dispatch just prepared is recorded: the twins it writes
    /// now hold what their depth textures lack.
    pub(crate) fn twins_written(&self) {
        if !self.twins_writing.swap(false, Ordering::AcqRel) {
            return;
        }
        let mut twins = self.twins.lock().unwrap_or_else(|e| e.into_inner());
        for u in twins.values_mut().filter(|u| u.writing) {
            u.writing = false;
            u.behind[0] = Some(true);
            self.changed_something();
        }
    }

    /// For tests: whether the list's read-back wants a *fresh* target for
    /// `resource` — one whose ticket has not gone stale. A stale target is
    /// one the title's memory reuse invalidated, which the list must
    /// re-register on the next write of `resource`.
    #[cfg(test)]
    pub(crate) fn back_wanted_fresh(&self, resource: crate::object::This) -> bool {
        self.deferred()
            .back_wanted
            .iter()
            .any(|t| t.owner() == resource as usize && t.fresh())
    }

    /// For tests: how many texture read-backs the list recorded at its close.
    #[cfg(test)]
    pub(crate) fn texture_back_count(&self) -> usize {
        self.deferred().texture_backs.len()
    }
}

/// Prepared state transitions, twin copies, and texture uploads for one list's
/// prelude, computed sequentially in submission order so the D3D12 command list
/// recording ([`HostList::record_prelude`] or [`Host::record_send_preludes`])
/// can run in parallel or on [`sender`] with fully owned COM resource refs.
struct PreludePlan {
    /// Emit a full GPU global barrier before this submission's commands to
    /// satisfy a cross-queue `Queue::Wait` met in flight via [`late_signal_met`].
    cross_queue: bool,
    barriers: Vec<(ID3D12Resource, D3D12_RESOURCE_STATES, D3D12_RESOURCE_STATES)>,
    to_copy: Vec<(ID3D12Resource, D3D12_RESOURCE_STATES, D3D12_RESOURCE_STATES)>,
    aliasing: Vec<ID3D12Resource>,
    syncs: Vec<(std::sync::Arc<crate::resource::HostTexture>, std::sync::Arc<crate::resource::Twin>, bool)>,
    uploads: Vec<(crate::texture::PreludeUpload, bool)>,
}

// SAFETY: every resource inside `PreludePlan` is an owned COM reference
// (`ID3D12Resource` / `Arc<HostTexture>` / `PreludeUpload`); D3D12 interfaces
// are free-threaded.
unsafe impl Send for PreludePlan {}

/// Records `plan` into an open `list` (caller manages allocator/list Reset and
/// Close, and keeps `plan` alive through GPU execution).
///
/// # Safety
/// `list` must be open for recording and all resources inside `plan` must be
/// live through GPU execution.
unsafe fn record_prelude_into(list: &ID3D12GraphicsCommandList, plan: &PreludePlan) {
    if plan.cross_queue
        && let Some(host) = host()
    {
        // A cross-queue GPU fence wait (`late_signal_met`) was satisfied while
        // the signalling queue's submission is still in flight on our single
        // host queue: drain and flush all prior GPU work before this submission.
        // SAFETY: `list` is open.
        unsafe { place::wait_for_all(host, list) };
    }
    if !plan.aliasing.is_empty() {
        let aliasing: Vec<D3D12_RESOURCE_BARRIER> = plan
            .aliasing
            .iter()
            .map(|res| D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_ALIASING,
                Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                    Aliasing: std::mem::ManuallyDrop::new(D3D12_RESOURCE_ALIASING_BARRIER {
                        pResourceBefore: std::mem::ManuallyDrop::new(None),
                        // SAFETY: borrowed pointer kept alive by `plan`.
                        pResourceAfter: unsafe { std::mem::transmute_copy(res) },
                    }),
                },
            })
            .collect();
        // SAFETY: `list` is open and every resource in `plan.aliasing` is live.
        unsafe { list.ResourceBarrier(&aliasing) };
    }
    if !plan.to_copy.is_empty() {
        let to_copy: Vec<D3D12_RESOURCE_BARRIER> = plan
            .to_copy
            .iter()
            .map(|(res, before, after)| transition(res, *before, *after))
            .collect();
        // SAFETY: `list` is open and every resource in `plan.to_copy` is live.
        unsafe { list.ResourceBarrier(&to_copy) };
    }
    for (depth, twin, colour) in &plan.syncs {
        record_twin_copy(list, &depth.texture, twin, *colour);
    }
    for (upload, _) in &plan.uploads {
        upload.record(list);
    }
    if !plan.barriers.is_empty() {
        let barriers: Vec<D3D12_RESOURCE_BARRIER> = plan
            .barriers
            .iter()
            .map(|(res, before, after)| transition(res, *before, *after))
            .collect();
        // SAFETY: `list` is open and every resource in `plan.barriers` is live.
        unsafe { list.ResourceBarrier(&barriers) };
    }
}

impl HostList {
    /// Sequential planning half of a list's state prelude: updates each
    /// texture's tracked real state and each depth/colour twin's dirty bitmask
    /// in exact submission order and returns the commands to record, or `None`
    /// if no prelude list is needed.
    fn plan_prelude(&self, uploads: Vec<(crate::texture::PreludeUpload, bool)>, cross_queue: bool) -> Option<PreludePlan> {
        const COPY_DEST: u32 = 0x400;
        const COPY_SOURCE: u32 = 0x800;
        let host_state = |state: u32| D3D12_RESOURCE_STATES(state as i32);
        let states = self.states.lock().unwrap_or_else(|e| e.into_inner());
        // Common fast path (~98% of lists): no depth/colour twins and no prelude
        // texture uploads — skip locking `self.twins` and avoid allocating the
        // `copying` HashMap and copy/aliasing vectors completely.
        if uploads.is_empty() && !self.has_twins.load(Ordering::Relaxed) {
            if states.is_empty() && !cross_queue {
                return None;
            }
            let mut barriers = Vec::new();
            for (first, last, copy) in states.values() {
                let real = copy.state.swap(*last, Ordering::Relaxed);
                if real != *first {
                    barriers.push((copy.texture.clone(), host_state(real), host_state(*first)));
                }
            }
            drop(states);
            if barriers.is_empty() && !cross_queue {
                return None;
            }
            return Some(PreludePlan {
                cross_queue,
                barriers,
                to_copy: Vec::new(),
                aliasing: Vec::new(),
                syncs: Vec::new(),
                uploads,
            });
        }
        let twins = self.twins.lock().unwrap_or_else(|e| e.into_inner());
        if twins.is_empty() && uploads.is_empty() && states.is_empty() && !cross_queue {
            return None;
        }
        // The copies (depth texture, twin, whether into the twin); the
        // sides are then as this list leaves them.
        let mut syncs = Vec::new();
        for u in twins.values() {
            let real = u.twin.behind.load(Ordering::Relaxed);
            let mut behind = [real & 1 != 0, real & 2 != 0];
            for side in [0, 1] {
                if u.needs[side] && behind[side] {
                    syncs.push((u.depth.clone(), u.twin.clone(), side == 1));
                    behind = [false; 2];
                }
            }
            let left = [0, 1].map(|side| u.behind[side].unwrap_or(behind[side]));
            let left = u32::from(left[0]) | (u32::from(left[1]) << 1);
            u.twin.behind.store(left, Ordering::Relaxed);
        }
        drop(twins);
        // A copy runs with its textures in the copy states: each moves
        // there from its real state, and from there to the state the list
        // starts with (back to its real state if the list does not use it).
        let mut to_copy = Vec::new();
        let mut barriers = Vec::new();
        let mut copying = std::collections::HashMap::new();
        for (depth, twin, colour) in &syncs {
            let (from, to) = if *colour {
                (depth, &twin.colour)
            } else {
                (&twin.colour, depth)
            };
            for (texture, state) in [(from, COPY_SOURCE), (to, COPY_DEST)] {
                let key = std::sync::Arc::as_ptr(texture) as usize;
                let real = texture.state.load(Ordering::Relaxed);
                copying.insert(key, state);
                if real != state {
                    to_copy.push((texture.texture.clone(), host_state(real), host_state(state)));
                    if !states.contains_key(&key) {
                        barriers.push((texture.texture.clone(), host_state(state), host_state(real)));
                    }
                }
            }
        }
        let mut aliasing = Vec::new();
        for (upload, first_upload) in &uploads {
            let copy = &upload.copy;
            let key = std::sync::Arc::as_ptr(copy) as usize;
            if crate::pool::on() && *first_upload && in_card_heap(&copy.texture) {
                aliasing.push(copy.texture.clone());
            }
            let real = copying.get(&key).copied().unwrap_or_else(|| copy.state.load(Ordering::Relaxed));
            if real != COPY_DEST {
                to_copy.push((copy.texture.clone(), host_state(real), host_state(COPY_DEST)));
                if !states.contains_key(&key) {
                    barriers.push((copy.texture.clone(), host_state(COPY_DEST), host_state(real)));
                }
            }
            copying.insert(key, COPY_DEST);
        }
        barriers.extend(states.iter().filter_map(|(key, (first, last, copy))| {
            let real = copy.state.swap(*last, Ordering::Relaxed);
            let real = if copying.is_empty() { real } else { copying.get(key).copied().unwrap_or(real) };
            (real != *first)
                .then(|| (copy.texture.clone(), host_state(real), host_state(*first)))
        }));
        if barriers.is_empty() && syncs.is_empty() && uploads.is_empty() && !cross_queue {
            return None;
        }
        Some(PreludePlan {
            cross_queue,
            barriers,
            to_copy,
            aliasing,
            syncs,
            uploads,
        })
    }

    /// Parallel-safe recording half of a list's state prelude: resets this
    /// list's private prelude allocator & command list, records `plan`, and
    /// closes the list.
    fn record_prelude(&self, plan: PreludePlan) -> Option<ID3D12CommandList> {
        let mut slot = self.prelude.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            let taken = if prelude_pool() {
                PRELUDES.lock().unwrap_or_else(|e| e.into_inner()).pop()
            } else {
                None
            };
            *slot = taken.or_else(|| host().and_then(|h| h.make_prelude()));
        }
        let Some((allocator, list)) = slot.as_ref() else {
            fail(format_args!("no host list for a state prelude"));
        };
        // SAFETY: the prelude is not executing (every submission is waited
        // for or uses its own detached list); the textures are live.
        let recorded = unsafe {
            allocator.Reset().and_then(|()| {
                list.Reset(allocator, None)?;
                record_prelude_into(list, &plan);
                list.Close()
            })
        };
        if let Err(e) = recorded {
            fail(format_args!("a host state prelude did not record ({e})"));
        }
        list.cast().ok()
    }

    pub(crate) fn defer_prelude_upload(&self, upload: crate::texture::PreludeUpload) {
        self.has_prelude_uploads.store(true, Ordering::Relaxed);
        let mut deferred = self.deferred();
        deferred.copies.push(Step::Texture(upload.staging()));
        deferred.prelude_uploads.push(upload);
    }

    fn prelude_uploads(&self, batch: &mut Batch) -> Vec<(crate::texture::PreludeUpload, bool)> {
        if !self.has_prelude_uploads.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let waiting = self.deferred().prelude_uploads.clone();
        if waiting.is_empty() {
            return Vec::new();
        }
        batch.refresh_textures();
        waiting
            .into_iter()
            .filter_map(|upload| upload.finish_refresh().map(|first| (upload, first)))
            .collect()
    }

    /// Notes what the command about to be recorded does, as a marker
    /// command whose text the list keeps (diagnostics, with device-removed
    /// data on): the report pairs the breadcrumbs' marker commands with the
    /// texts in order and names the commands a fault stopped among.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn note_op(&self, what: impl FnOnce() -> String) {
        self.note(what, None);
    }

    /// As [`HostList::note_op`], for a copy that reads the host GPU range
    /// `(address, bytes)`: the report places the faulting address in it.
    #[cfg(feature = "diagnostics")]
    pub(crate) fn note_read(&self, what: impl FnOnce() -> String, range: (u64, u64)) {
        self.note(what, Some(range));
    }

    #[cfg(feature = "diagnostics")]
    fn note(&self, what: impl FnOnce() -> String, range: Option<(u64, u64)>) {
        if !dred_on() {
            crate::capture::op(std::ptr::from_ref(self) as usize, what);
            return;
        }
        {
            let started = std::time::Instant::now();
            let at = self.notes.lock().unwrap_or_else(|e| e.into_inner()).len() as u32;
            if let Some((heap, _)) = self.stamps() && at < STAMPS - 1 {
                // SAFETY: an open list and our query heap.
                unsafe { self.list.EndQuery(heap, D3D12_QUERY_TYPE_TIMESTAMP, at) };
            }
            let what = what();
            crate::capture::op(std::ptr::from_ref(self) as usize, || what.clone());
            let text: Vec<u16> = what.encode_utf16().chain([0]).collect();
            const UNICODE: u32 = 0;
            // SAFETY: an open list; the marker is copied when recorded.
            unsafe {
                self.list.SetMarker(UNICODE, Some(text.as_ptr().cast()), 2 * text.len() as u32)
            };
            self.mark_dirty(DIRTY_NOTES);
            self.notes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((what, range));
            crate::copystat::add(crate::copystat::C::NoteNs, started.elapsed().as_nanos() as u64);
        }
    }

    /// Whether nothing recorded since the list was opened does any work:
    /// no draw or dispatch (the first keeps its pipeline), no copy, clear,
    /// upload or resolve (they defer a step or move a texture's state), no
    /// bottom-of-pipe write. State set on the list does not count.
    pub(crate) fn untouched(&self) -> bool {
        {
            let deferred = self.deferred();
            if !(deferred.copies.is_empty()
                && deferred.uploads.is_empty()
                && deferred.pooled_uploads.is_empty()
                && deferred.prelude_uploads.is_empty()
                && deferred.shared_uploads.is_empty()
                && deferred.kept.is_empty()
                && deferred.held.is_empty()
                && deferred.textures.is_empty()
                && deferred.writes.is_empty()
                && deferred.backs.is_empty()
                && deferred.texture_backs.is_empty())
            {
                return false;
            }
        }
        self.states.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
            && self.twins.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
    }

    /// Whether this list may be left out of its submission entirely (A8,
    /// `VICTORY_SKIP_UNTOUCHED_LISTS=1`): nothing deferred does any work
    /// ([`HostList::untouched`], which also means `run_deferred` had no steps
    /// to run), and no work was recorded straight into the native list either
    /// — a direct barrier, an occlusion query, an indirect execution (held or
    /// already flushed), a marker/note, or a prelude upload. Conservative: any
    /// doubt keeps the list in the submission. The card meter's timestamps are
    /// diagnostics only and tolerate a list that never ran (`cardmeter::collect`
    /// drops unchanged read-back pairs), so they do not guard this.
    pub(crate) fn skippable_for_submit(&self) -> bool {
        if self.has_direct_barrier.load(Ordering::Relaxed)
            || self.holding.load(Ordering::Relaxed)
            || self.has_prelude_uploads.load(Ordering::Relaxed)
        {
            return false;
        }
        // Occlusion queries are recorded into `self.queries` from `crate::list`
        // (outside this file); its `Recording` keeps no emptiness accessor, so
        // when the feature is on we conservatively skip nothing at all.
        if crate::query::occlusion::enabled() {
            return false;
        }
        if self.indirect_run.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
            return false;
        }
        #[cfg(feature = "diagnostics")]
        if !self.notes.lock().unwrap_or_else(|e| e.into_inner()).is_empty() {
            return false;
        }
        !self.has_recorded_work() && self.untouched()
    }

    /// For tests: mark a direct barrier as recorded, as the native-list
    /// recording sites do (mirrors larp's `noted_barrier` test helper).
    #[cfg(test)]
    fn note_direct_barrier_for_test(&self) {
        self.has_direct_barrier.store(true, Ordering::Relaxed);
    }

    /// Notes an indirect execution, while device-removed data is kept
    /// ([`indirects`]).
    #[cfg(feature = "diagnostics")]
    pub(crate) fn ran_indirect(&self, pipeline: usize, name: &str, kind: u32, count: u32, user: &[u32]) {
        if dred_on() || dred_light() {
            self.mark_dirty(DIRTY_INDIRECTS);
            self.indirects.lock().unwrap_or_else(|e| e.into_inner()).note(pipeline, name, kind, count, user);
        }
    }

    /// Notes a pipeline the list binds.
    pub(crate) fn used_pipeline(&self, name: &str) {
        self.rotate_pipeline_meter(name);
        self.mark_dirty(DIRTY_PIPELINES);
        let mut pipelines = self.pipelines.lock().unwrap_or_else(|e| e.into_inner());
        if !pipelines.contains(name) {
            pipelines.insert(name.to_owned());
        }
    }

    #[inline]
    fn rotate_pipeline_meter(&self, name: &str) {
        if crate::cardmeter::pipelines() {
            crate::cardmeter::end(
                &self.list,
                crate::cardmeter::Span::from_raw(self.pipeline_meter.swap(u32::MAX, Ordering::Relaxed)),
            );
            self.pipeline_meter
                .store(crate::cardmeter::begin_named(&self.list, name).raw(), Ordering::Relaxed);
        }
    }

    /// The list binds a pipeline: it and its root signature are kept until
    /// the list is reset, and its name noted, the first time only (a kept
    /// pipeline's address names no other).
    pub(crate) fn bind_pipeline(&self, name: &str, pso: &ID3D12PipelineState, root: &ID3D12RootSignature) {
        {
            let mut deferred = self.deferred();
            if !deferred.bound.insert(pso.as_raw() as usize) {
                drop(deferred);
                self.rotate_pipeline_meter(name);
                return;
            }
            deferred.kept.push(pso.clone().into());
            deferred.kept.push(root.clone().into());
        }
        self.used_pipeline(name);
    }

    fn deferred(&self) -> std::sync::MutexGuard<'_, Deferred> {
        self.mark_dirty(DIRTY_DEFERRED);
        self.deferred.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Copies `len` bytes from `src` to `dst` when the list is submitted.
    pub(crate) fn defer_copy(&self, dst: *mut u8, src: *const u8, len: usize) {
        let mut deferred = self.deferred();
        COPIES_JOINED[0].fetch_add(1, Ordering::Relaxed);
        // A copy that goes on where the one recorded just before it ended,
        // source and destination both: with `join_copies` the two are one
        // step.
        if let Some(Step::Copy(d, s, n)) = deferred.copies.last_mut()
            && continues((*d, *s, *n), (dst as usize, src as usize, len))
        {
            COPIES_JOINED[1].fetch_add(1, Ordering::Relaxed);
            if join_copies() {
                *n += len;
                return;
            }
        }
        deferred
            .copies
            .push(Step::Copy(dst as usize, src as usize, len));
        deferred.title_written();
        self.changed_something();
        self.changed_buffers();
    }

    /// Copies `len` bytes of title memory at `src` into the list's upload
    /// memory at `dst` when the list is submitted.
    pub(crate) fn defer_fill(&self, dst: *mut u8, src: *const u8, len: usize) {
        let src = self.forward_fill(src as usize, len);
        self.deferred()
            .copies
            .push(Step::Fill(dst as usize, src, len, None));
    }

    /// Renderer port RT: where a fill of `[src, src + len)` recorded now
    /// takes its bytes. If the last step of this list that writes them is a
    /// copy at its place ([`place`]) that holds all of them and copies what
    /// the CPU takes out of its source at submission, and no step since
    /// writes the source or declares a shader write over either, the fill
    /// takes them out of that source: the same bytes the card has there when
    /// the list reads them (`crate::port_rt`). Else `src`.
    fn forward_fill(&self, src: usize, len: usize) -> usize {
        if !crate::port_rt::on() || len == 0 || !self.has_placed.load(Ordering::Acquire) {
            return src;
        }
        let Some(to) = src.checked_add(len) else {
            return src;
        };
        let deferred = self.deferred();
        if !deferred.placed_ranges.iter().any(|&(d, end)| d < to && src < end) {
            return src;
        }
        let seen = deferred.copies.iter().rev().map(|step| match step {
            Step::Placed(p) => crate::port_rt::Seen::Placed { dst: p.dst, src: p.src, len: p.len, from_upload: p.from_upload() },
            &Step::Copy(d, _, n) => crate::port_rt::Seen::Writes(d, d + n),
            &Step::GpuWrite(_, a, n) => crate::port_rt::Seen::Writes(a, a + n),
            Step::Run(_) => crate::port_rt::Seen::Anything,
            _ => crate::port_rt::Seen::Nothing,
        });
        match crate::port_rt::forwarded(seen, src, len) {
            Some(from) => {
                crate::port_rt::count(crate::port_rt::FORWARDED);
                from
            }
            None => src,
        }
    }

    /// Renderer port RT: if `[src, src + len)` was written earlier in this list
    /// by a copy at its place (`Step::Placed`) whose bytes cannot be forwarded
    /// from CPU upload memory (e.g. a GPU-to-GPU copy out of a shader-written
    /// buffer, or a partial overlap), snapshots the authoritative destination
    /// host copy directly on the card into a 256-byte-aligned device-local CBV
    /// scratch slice right here in the command list. Eliminates the deferred
    /// `Step::Fill` and the `SAME_LIST` submission stall.
    pub(crate) fn placed_card_cbv(&self, src: usize, len: usize) -> Option<(ID3D12Resource, u64)> {
        if !crate::port_rt::on()
            || !place::on()
            || len == 0
            || !self.has_placed.load(Ordering::Acquire)
        {
            return None;
        }
        let to = src.checked_add(len)?;
        let shadow = {
            let deferred = self.deferred();
            if !deferred.placed_ranges.iter().any(|&(d, end)| d < to && src < end) {
                return None;
            }
            // If CPU upload-source forwarding handles this cleanly, prefer that
            // (zero extra GPU copy/barrier in the list).
            let fwd_seen = deferred.copies.iter().rev().map(|step| match step {
                Step::Placed(p) => crate::port_rt::Seen::Placed {
                    dst: p.dst,
                    src: p.src,
                    len: p.len,
                    from_upload: p.from_upload(),
                },
                &Step::Copy(d, _, n) => crate::port_rt::Seen::Writes(d, d + n),
                &Step::GpuWrite(_, a, n) => crate::port_rt::Seen::Writes(a, a + n),
                Step::Run(_) => crate::port_rt::Seen::Anything,
                _ => crate::port_rt::Seen::Nothing,
            });
            if crate::port_rt::forwarded(fwd_seen, src, len).is_some() {
                return None;
            }
            let seen = deferred.copies.iter().rev().map(|step| match step {
                Step::Placed(p) => crate::port_rt::PlacedSeen::Placed {
                    dst: p.dst,
                    len: p.len,
                    shadow: std::sync::Arc::as_ptr(&p.shadow) as usize,
                },
                Step::GpuWrite(s, a, n) => crate::port_rt::PlacedSeen::GpuWrite {
                    shadow: std::sync::Arc::as_ptr(s) as usize,
                    from: *a,
                    to: *a + *n,
                },
                &Step::Copy(d, _, n) => crate::port_rt::PlacedSeen::CpuWrite(d, d + n),
                Step::Run(_) => crate::port_rt::PlacedSeen::Anything,
                _ => crate::port_rt::PlacedSeen::Nothing,
            });
            let shadow_id = crate::port_rt::placed_source(seen, src, len)?;
            deferred.copies.iter().rev().find_map(|step| match step {
                Step::Placed(p) if std::sync::Arc::as_ptr(&p.shadow) as usize == shadow_id => Some(p.shadow.clone()),
                _ => None,
            })?
        };
        let (start, span_len) = shadow.span();
        if shadow.in_place()
            || (src as u64) < start
            || (src as u64).checked_add(len as u64).is_none_or(|end| end > start + span_len)
        {
            return None;
        }
        let host = host()?;
        shadow.refresh(self, src as u64, len as u64);
        let (buf, offset, gpu, was_in_cbv) = self.card_scratch_at(host, len as u64)?;
        // A copy and its barriers go straight into the native list here (not
        // deferred): the list does real work even if no step was deferred.
        self.has_direct_barrier.store(true, Ordering::Relaxed);
        // SAFETY: open list; live buffers; offsets and lengths lie within both buffers.
        unsafe {
            let narrowed = place::narrow_place()
                && place::enhanced_barriers(host)
                && self.list.cast::<ID3D12GraphicsCommandList7>().is_ok_and(|list7| {
                    let mut bar = [D3D12_BUFFER_BARRIER {
                        SyncBefore: D3D12_BARRIER_SYNC_ALL,
                        SyncAfter: D3D12_BARRIER_SYNC_COPY,
                        AccessBefore: D3D12_BARRIER_ACCESS_COMMON,
                        AccessAfter: D3D12_BARRIER_ACCESS_COPY_SOURCE,
                        pResource: std::mem::ManuallyDrop::new(Some(shadow.buffer.clone())),
                        Offset: 0,
                        Size: u64::MAX,
                    }];
                    list7.Barrier(&[D3D12_BARRIER_GROUP {
                        Type: D3D12_BARRIER_TYPE_BUFFER,
                        NumBarriers: 1,
                        Anonymous: D3D12_BARRIER_GROUP_0 {
                            pBufferBarriers: bar.as_ptr(),
                        },
                    }]);
                    std::mem::ManuallyDrop::drop(&mut bar[0].pResource);
                    true
                });
            if !narrowed {
                place::wait_for_all(host, &self.list);
            }
            if was_in_cbv {
                self.list.ResourceBarrier(&[transition(
                    &buf,
                    D3D12_RESOURCE_STATE_VERTEX_AND_CONSTANT_BUFFER,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                )]);
            }
            self.list
                .CopyBufferRegion(&buf, offset, &shadow.buffer, shadow.offset(src as u64), len as u64);
            self.list.ResourceBarrier(&[transition(
                &buf,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_VERTEX_AND_CONSTANT_BUFFER,
            )]);
        }
        crate::port_rt::count(crate::port_rt::CARD_CBV);
        Some((buf, gpu))
    }

    fn card_scratch_at(&self, host: &Host, len: u64) -> Option<(ID3D12Resource, u64, u64, bool)> {
        let aligned = len.max(1).next_multiple_of(256);
        if aligned > CARD_SCRATCH_CHUNK {
            let alloc = uav_pool::uav_bucket_size(aligned);
            let buf = uav_pool::take_uav(host, alloc)?;
            name(&buf, || format!("list card cbv scratch {alloc:#x}"));
            // SAFETY: live buffer.
            let gpu = unsafe { buf.GetGPUVirtualAddress() };
            self.deferred().retired_uavs.push((buf.clone(), alloc));
            return Some((buf, 0, gpu, false));
        }
        self.mark_dirty(DIRTY_CARD_SCRATCH);
        let mut cs = self.card_scratch.lock().unwrap_or_else(|e| e.into_inner());
        while cs.current < cs.chunks.len() && cs.used + aligned > cs.chunks[cs.current].1 {
            (cs.current, cs.used) = (cs.current + 1, 0);
        }
        if cs.current == cs.chunks.len() {
            let buf = uav_pool::take_uav(host, CARD_SCRATCH_CHUNK)?;
            name(&buf, || "list card cbv scratch".into());
            cs.chunks.push((buf, CARD_SCRATCH_CHUNK, false));
            cs.used = 0;
        }
        let offset = cs.used;
        cs.used += aligned;
        let idx = cs.current;
        let was_in_cbv = cs.chunks[idx].2;
        cs.chunks[idx].2 = true;
        let buf = cs.chunks[idx].0.clone();
        // SAFETY: live buffer.
        let gpu = unsafe { buf.GetGPUVirtualAddress() } + offset;
        Some((buf, offset, gpu, was_in_cbv))
    }

    /// The host address of `len` bytes of scratch memory that hold the title
    /// memory at `src` as of the list's submission: one fill for every ask
    /// until the list next writes title memory.
    pub(crate) fn fill_scratch(&self, src: *const u8, len: u64) -> Option<u64> {
        let key = (src as usize, len as usize);
        let known = self.deferred().filled.get(&key).copied();
        if known.is_some() {
            return known;
        }
        if let Some((_, gpu)) = self.placed_card_cbv(src as usize, len as usize) {
            self.deferred().filled.insert(key, gpu);
            return Some(gpu);
        }
        let (gpu, to) = self.scratch(len)?;
        self.defer_fill(to, src, len as usize);
        self.deferred().filled.insert(key, gpu);
        Some(gpu)
    }

    /// Scratch memory that holds the `len` bytes of title memory at `src` as of
    /// the list's submission, for the constant view in `slot` (title heap and
    /// slot index): returns the upload buffer and GPU address.
    ///
    /// `VICTORY_CBV_ONCE=1`: constant views of the same `(src, len)` share one
    /// scratch copy and `Step::Fill` until the list next writes title memory,
    /// attaching every sharing descriptor slot via [`card_steps::FillTo::Slots`]
    /// so `card_steps` still handles overlapping GPU writes in a single copy
    /// with zero flight stalls.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn constants_held(&self, src: *const u8, len: u64, slot: (usize, u32)) -> Option<(ID3D12Resource, u64)> {
        self.with_constants_held(src, len, slot, |buffer, gpu| (buffer.clone(), gpu))
    }

    /// As [`HostList::constants_held`], passing a borrowed `&ID3D12Resource`
    /// and GPU virtual address to `f` under a single `self.deferred()` lock
    /// (avoiding COM `AddRef`/`Release` on dedup hits and cutting mutex ops in
    /// half on misses). `f` must not re-enter `HostList::deferred`.
    pub(crate) fn with_constants_held<R>(
        &self,
        src: *const u8,
        len: u64,
        slot: (usize, u32),
        f: impl FnOnce(&ID3D12Resource, u64) -> R,
    ) -> Option<R> {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let dedup = *ON.get_or_init(|| std::env::var_os("VICTORY_CBV_ONCE").is_some_and(|v| v == "1"));
        let forwarded = self.forward_fill(src as usize, len as usize);
        let key = (forwarded, len as usize);
        let aligned = len.max(1).next_multiple_of(256);
        let mut deferred = self.deferred();
        if dedup {
            let Deferred { constants, copies, .. } = &mut *deferred;
            if let Some((buffer, gpu, to, idx)) = constants.get(&key)
                && let Some(Step::Fill(dst, _, _, Some(fill_to))) = copies.get_mut(*idx)
                && *dst == *to
                && fill_to.add_slot(slot)
            {
                return Some(f(buffer, *gpu));
            }
        }
        let (buffer, gpu, to) = if aligned <= SCRATCH_CHUNK {
            self.scratch_at_small(aligned)?
        } else {
            drop(deferred);
            let allocated = self.scratch_held(len)?;
            deferred = self.deferred();
            allocated
        };
        let idx = deferred.copies.len();
        deferred.copies.push(Step::Fill(
            to as usize,
            forwarded,
            len as usize,
            Some(card_steps::FillTo::Slot(slot.0, slot.1)),
        ));
        let out = f(&buffer, gpu);
        if dedup {
            deferred.constants.insert(key, (buffer, gpu, to as usize, idx));
        }
        Some(out)
    }

    /// As [`HostList::defer_fill`], for upload memory that only `slot` (a
    /// title heap's address, and the slot) shows.
    #[allow(dead_code)]
    pub(crate) fn defer_constants(&self, dst: *mut u8, src: *const u8, len: usize, slot: (usize, u32)) {
        let src = self.forward_fill(src as usize, len);
        self.deferred()
            .copies
            .push(Step::Fill(dst as usize, src, len, Some(card_steps::FillTo::Slot(slot.0, slot.1))));
    }

    /// As [`HostList::defer_fill`], for the beginning of a buffer
    /// [`HostList::upload`] made.
    pub(crate) fn defer_fill_buffer(&self, buffer: &ID3D12Resource, dst: *mut u8, src: *const u8, len: usize) {
        let to = (card_steps::stage() > 1).then(|| card_steps::FillTo::Buffer(buffer.clone()));
        let src = self.forward_fill(src as usize, len);
        self.deferred().copies.push(Step::Fill(dst as usize, src, len, to));
    }

    /// Brings `[address, address + len)` of a buffer's host copy up to date
    /// when the list is submitted (merged per copy into its bounding span until
    /// a title copy or shader write on that copy intervenes), keeping the copy
    /// alive until the list is reset.
    pub(crate) fn defer_refresh(
        &self,
        shadow: &std::sync::Arc<crate::shadow::Shadow>,
        address: usize,
        len: usize,
    ) {
        let mut deferred = self.deferred();
        let key = std::sync::Arc::as_ptr(shadow) as usize;
        let end = address.saturating_add(len);
        if let Some(&idx) = deferred.refresh_idx.get(&key)
            && let Some(Step::Refresh(_, r_addr, r_len)) = deferred.copies.get_mut(idx)
        {
            let lo = (*r_addr).min(address);
            let hi = r_addr.saturating_add(*r_len).max(end);
            *r_addr = lo;
            *r_len = hi - lo;
            return;
        }
        let idx = deferred.copies.len();
        deferred
            .copies
            .push(Step::Refresh(shadow.clone(), address, len));
        deferred.refresh_idx.insert(key, idx);
    }

    /// Shaders of the list write `[address, address + len)` of a buffer's
    /// host copy: copied back into title memory once the list has run.
    /// Declared once until the list next writes title memory (but with
    /// `VICTORY_DECLARE_ONCE=0`): the dispatches of a frame declared the
    /// same ranges thousands of times, each a step of its own.
    pub(crate) fn defer_gpu_write(
        &self,
        shadow: &std::sync::Arc<crate::shadow::Shadow>,
        address: usize,
        len: usize,
    ) {
        let mut deferred = self.deferred();
        if let Some(log) = &mut deferred.batch_writes {
            log.note(address as u64, len as u64);
        }
        let shadow_key = std::sync::Arc::as_ptr(shadow) as usize;
        // Later refreshes of this copy must remain ordered after `Step::GpuWrite`.
        let removed_refresh = deferred.refresh_idx.remove(&shadow_key).is_some();
        let key = (shadow_key, address, len);
        let inserted = deferred.gpu_written.insert(key) || !declare_once();
        if inserted {
            deferred.copies.push(Step::GpuWrite(shadow.clone(), address, len));
        }
        drop(deferred);
        if inserted || removed_refresh {
            self.changed_buffers();
        }
    }

    /// A batched clamp was recorded: what shaders are declared to write
    /// from here on is noted for [`HostList::batch_written`]
    /// (`VICTORY_INDIRECT_BATCH=3`).
    pub(crate) fn batch_opened(&self) {
        self.deferred().batch_writes = Some(crate::indirect::batch::WriteLog::default());
    }

    /// Shaders of the list write `len` bytes from title `address` on, in
    /// memory no step is deferred for (in-place or write-combined card memory).
    pub(crate) fn note_batch_write(&self, address: u64, len: u64) {
        if let Some(log) = &mut self.deferred().batch_writes {
            log.note(address, len);
        }
    }

    /// Whether shaders may have written any of `len` bytes from title
    /// `address` on since the last batched clamp (true if none was noted).
    pub(crate) fn batch_written(&self, address: u64, len: u64) -> bool {
        self.deferred().batch_writes.as_ref().is_none_or(|log| log.touches(address, len))
    }

    /// A read back: once the list has run, `shape` slices/rows go from
    /// `buffer` (rows 256-byte pitched, see `PlacedFootprint::host_rows`)
    /// to title memory at `dst`. The buffer lives until the list is reset.
    pub(crate) fn defer_read_back(&self, buffer: ID3D12Resource, dst: *mut u8, shape: crate::resource::ReadbackRows) {
        self.deferred().backs.push((buffer, dst as usize, shape));
    }

    /// Stores `what` (`bytes` of it) at `dst` once the list has run.
    pub(crate) fn defer_write(&self, dst: *mut u8, what: crate::queue::Written, bytes: usize) {
        self.deferred().writes.push((dst as usize, what, bytes));
    }

    /// A mapped upload buffer of `size` bytes, alive until the list is
    /// reset. Pooled when `card_steps` uses shared buffers to avoid repeated
    /// `CreateCommittedResource` + `MakeResident` + `Aside::mapped` stalls.
    pub(crate) fn upload(&self, host: &Host, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
        // With [`card_steps`] the card may be the one that fills it.
        if card_steps::stage() > 1 {
            let limit = texture_readback_idle_limit();
            if limit != 0
                && let Some(global) = crate::host::host()
                && std::ptr::eq(host, global)
                && let Some(lease) = global.shared_uploads.take(size, limit, |bytes| {
                    let (buffer, data) = global.shared_buffer(bytes)?;
                    name(&buffer, || format!("list shared upload pool {bytes:#x}"));
                    // SAFETY: a live upload buffer.
                    let gpu = unsafe { buffer.GetGPUVirtualAddress() };
                    Some(Chunk { buffer, data: data as usize, gpu })
                })
            {
                let chunk = lease.resource();
                let out = (chunk.buffer.clone(), chunk.data as *mut u8);
                self.deferred().shared_uploads.push(lease);
                return Some(out);
            }
            let upload = take_list_upload(host, size, true)?;
            let out = (upload.buffer.clone(), upload.data as *mut u8);
            self.deferred().hold_pooled_upload(upload);
            return Some(out);
        }
        let upload = take_list_upload(host, size, false)?;
        let out = (upload.buffer.clone(), upload.data as *mut u8);
        self.deferred().hold_pooled_upload(upload);
        Some(out)
    }

    /// `len` bytes of upload memory (256-byte aligned) until the list is
    /// reset: the host GPU address and the CPU pointer.
    pub(crate) fn scratch(&self, len: u64) -> Option<(u64, *mut u8)> {
        let (_, gpu, data) = self.scratch_at(len)?;
        Some((gpu, data))
    }

    /// [`HostList::scratch`] and the buffer it lies in, for a descriptor
    /// slot to hold: the slot outlives the list's use of it.
    pub(crate) fn scratch_held(&self, len: u64) -> Option<(ID3D12Resource, u64, *mut u8)> {
        self.scratch_at(len)
    }

    /// [`HostList::scratch`]: the buffer, its GPU virtual address at the slice,
    /// and the CPU pointer.
    fn scratch_at(&self, len: u64) -> Option<(ID3D12Resource, u64, *mut u8)> {
        let len = len.max(1).next_multiple_of(256);
        if len > SCRATCH_CHUNK {
            let host = host()?;
            let (buffer, data) = if scratch_wb() {
                host.writeback_upload_buffer(len).or_else(|| host.upload_buffer(len))?
            } else {
                host.upload_buffer(len)?
            };
            name(&buffer, || format!("list scratch {len:#x}"));
            // SAFETY: a live upload buffer.
            let gpu = unsafe { buffer.GetGPUVirtualAddress() };
            self.deferred().hold_upload(buffer.clone(), len);
            return Some((buffer, gpu, data));
        }
        self.scratch_at_small(len)
    }

    /// Allocates a 256-byte-aligned scratch slice of `aligned_len <= SCRATCH_CHUNK`
    /// without touching `self.deferred()`, preserving strict `deferred -> scratch`
    /// lock order when called from [`HostList::with_constants_held`].
    fn scratch_at_small(&self, aligned_len: u64) -> Option<(ID3D12Resource, u64, *mut u8)> {
        debug_assert!(aligned_len <= SCRATCH_CHUNK && aligned_len.is_multiple_of(256));
        let host = host()?;
        self.mark_dirty(DIRTY_SCRATCH);
        let mut s = self.scratch.lock().unwrap_or_else(|e| e.into_inner());
        // The chunk in use while `aligned_len` fits in what is left of it, else
        // the next one (a list's first chunk may be a small one).
        while s.current < s.chunks.len() && s.used + aligned_len > s.chunks[s.current].1 {
            (s.current, s.used) = (s.current + 1, 0);
        }
        if s.current == s.chunks.len() {
            let size = if scratch_pool() && s.chunks.is_empty() && aligned_len <= SCRATCH_FIRST {
                SCRATCH_FIRST
            } else {
                SCRATCH_CHUNK
            };
            let chunk = take_chunk(host, size)?;
            s.chunks.push((chunk, size));
            s.used = 0;
        }
        let chunk = &s.chunks[s.current].0;
        let (data, gpu, buffer) = (chunk.data, chunk.gpu, chunk.buffer.clone());
        let at = s.used;
        s.used += aligned_len;
        Some((buffer, gpu + at, (data + at as usize) as *mut u8))
    }

    /// The bytes of scratch chunks the list holds now (after a reset:
    /// none while lists share their chunks).
    pub(crate) fn scratch_kept(&self) -> u64 {
        let scratch = self.scratch.lock().unwrap_or_else(|e| e.into_inner());
        scratch.chunks.iter().map(|c| c.1).sum()
    }

    /// The host address of the list's indirect-work budget, zeroed at each
    /// submission of the list from the first use after a reset on.
    pub(crate) fn budget(&self) -> Option<u64> {
        self.budget_with_resource().map(|(gpu, _, _)| gpu)
    }

    /// [`HostList::budget`] together with its backing host resource and whether
    /// it was freshly zeroed on this call (so the first clamp needs no extra
    /// budget UAV barrier).
    pub(crate) fn budget_with_resource(&self) -> Option<(u64, ID3D12Resource, bool)> {
        let (buffer, data) = self
            .budget
            .get_or_init(|| {
                let (b, d) = host()?.shared_buffer(256)?;
                Some((b, d as usize))
            })
            .as_ref()?;
        let card = self.card_budget.get_or_init(|| self.make_card_budget()).as_ref();
        let mut deferred = self.deferred();
        let freshly_zeroed = !deferred.budget_zeroed;
        if freshly_zeroed {
            deferred.budget_zeroed = true;
            let at = *data;
            // SAFETY: the list's own mapped words, written before it runs.
            // The words after the budget hold what the clamp noted about the
            // list's last run (mesh dispatches: the largest group count
            // asked for, the groups asked in all; the records refused, the
            // largest cost; with the card's copy, as
            // the list's end copied them here): taken, then zeroed.
            let notes = Box::new(move || unsafe {
                let words = at as *mut u32;
                let (largest, all) = (words.add(1).read_volatile(), words.add(2).read_volatile());
                MESH_GROUPS[0].fetch_max(u64::from(largest), Ordering::Relaxed);
                MESH_GROUPS[1].fetch_add(u64::from(all), Ordering::Relaxed);
                let (refused, biggest) = (words.add(3).read_volatile(), words.add(4).read_volatile());
                BUDGET_NOTES[0].fetch_add(u64::from(refused), Ordering::Relaxed);
                BUDGET_NOTES[1].fetch_max(u64::from(biggest), Ordering::Relaxed);
                for k in 0..5 {
                    words.add(k).write_volatile(0);
                }
            });
            deferred.copies.push(Step::Host(notes, (0, 0)));
            drop(deferred);
            if let Some(card) = card {
                self.zero_card_budget(card);
            }
        }
        let res = card.unwrap_or(buffer);
        // SAFETY: a live buffer.
        Some((unsafe { res.GetGPUVirtualAddress() }, res.clone(), freshly_zeroed))
    }

    /// The budget's words in the card's own memory ([`card_budget`]), if
    /// the list can zero them itself (`WriteBufferImmediate`).
    fn make_card_budget(&self) -> Option<ID3D12Resource> {
        if !card_budget() {
            return None;
        }
        self.list2.as_ref()?;
        let buffer = uav_pool::take_uav(host()?, uav_pool::CARD_BUDGET_BYTES)?;
        name(&buffer, || "indirect budget".to_owned());
        Some(buffer)
    }

    /// Records, before the list's first clamp, the zeroing of the card's
    /// copy of the budget: common, written as a copy, then left for
    /// unordered access until the list closes ([`HostList::card_budget_out`]).
    fn zero_card_budget(&self, card: &ID3D12Resource) {
        let Some(list2) = self.list2.as_ref() else {
            return;
        };
        // SAFETY: a live buffer.
        let at = unsafe { card.GetGPUVirtualAddress() };
        let zeros = [0u64, 4, 8, 12, 16].map(|offset| D3D12_WRITEBUFFERIMMEDIATE_PARAMETER {
            Dest: at + offset,
            Value: 0,
        });
        // WriteBufferImmediate and its ordering barriers are recorded straight
        // into the native list (both the Enhanced and the legacy path below).
        self.has_direct_barrier.store(true, Ordering::Relaxed);
        if place::enhanced_batch_barriers()
            && let Some(list7) = self.list7.as_ref()
        {
            // Under Enhanced Barriers the buffer stays in COMMON: WriteBufferImmediate
            // promotes implicitly from COMMON to COPY_DEST, then a single Enhanced
            // buffer barrier orders COPY_DEST -> COMPUTE UAV with no legacy state tracking.
            let mut post = [D3D12_BUFFER_BARRIER {
                SyncBefore: D3D12_BARRIER_SYNC_COPY,
                SyncAfter: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                AccessBefore: D3D12_BARRIER_ACCESS_COPY_DEST,
                AccessAfter: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                pResource: std::mem::ManuallyDrop::new(Some(card.clone())),
                Offset: 0,
                Size: u64::MAX,
            }];
            let group = [D3D12_BARRIER_GROUP {
                Type: D3D12_BARRIER_TYPE_BUFFER,
                NumBarriers: 1,
                Anonymous: D3D12_BARRIER_GROUP_0 {
                    pBufferBarriers: post.as_ptr(),
                },
            }];
            // SAFETY: an open list and live buffer owned by this list.
            unsafe {
                list2.WriteBufferImmediate(zeros.len() as u32, zeros.as_ptr(), None);
                list7.Barrier(&group);
                std::mem::ManuallyDrop::drop(&mut post[0].pResource);
            }
            return;
        }
        // SAFETY: an open list; the buffer is the list's own and in the
        // common state at the start of every recording.
        unsafe {
            self.list.ResourceBarrier(&[transition(
                card,
                D3D12_RESOURCE_STATE_COMMON,
                D3D12_RESOURCE_STATE_COPY_DEST,
            )]);
            list2.WriteBufferImmediate(zeros.len() as u32, zeros.as_ptr(), None);
            self.list.ResourceBarrier(&[transition(
                card,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            )]);
        }
    }

    /// Before the list closes, if this recording charged the card's copy
    /// of the budget: its notes on mesh records go to the mapped words
    /// (read at the next submission), and it goes back to common.
    fn card_budget_out(&self) {
        if !self.deferred().budget_zeroed || close_lean() >= 1 {
            return;
        }
        let (Some(Some(card)), Some(Some((mapped, _)))) =
            (self.card_budget.get(), self.budget.get())
        else {
            return;
        };
        // The budget's copy-back and its barriers go straight into the native
        // list (both the Enhanced and the legacy path below).
        self.has_direct_barrier.store(true, Ordering::Relaxed);
        if place::enhanced_batch_barriers()
            && let Some(list7) = self.list7.as_ref()
        {
            let mut pre = [D3D12_BUFFER_BARRIER {
                SyncBefore: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                SyncAfter: D3D12_BARRIER_SYNC_COPY,
                AccessBefore: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                AccessAfter: D3D12_BARRIER_ACCESS_COPY_SOURCE,
                pResource: std::mem::ManuallyDrop::new(Some(card.clone())),
                Offset: 0,
                Size: u64::MAX,
            }];
            let group = [D3D12_BARRIER_GROUP {
                Type: D3D12_BARRIER_TYPE_BUFFER,
                NumBarriers: 1,
                Anonymous: D3D12_BARRIER_GROUP_0 {
                    pBufferBarriers: pre.as_ptr(),
                },
            }];
            // SAFETY: an open list; both buffers are the list's own.
            unsafe {
                list7.Barrier(&group);
                std::mem::ManuallyDrop::drop(&mut pre[0].pResource);
                self.list.CopyBufferRegion(mapped, 4, card, 4, 16);
            }
            return;
        }
        // SAFETY: an open list; both buffers are the list's own. The
        // mapped one is promoted from common to the copy destination.
        unsafe {
            self.list.ResourceBarrier(&[transition(
                card,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            self.list.CopyBufferRegion(mapped, 4, card, 4, 16);
            self.list.ResourceBarrier(&[transition(
                card,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
                D3D12_RESOURCE_STATE_COMMON,
            )]);
        }
    }

    /// A device-local unordered-access buffer of at least `size` bytes for
    /// clamped indirect arguments, reused across executions and resets of the
    /// list. Smaller buffers replaced mid-list stay alive until
    /// [`HostList::reset`].
    pub(crate) fn indirect_scratch(&self, size: u64) -> Option<ID3D12Resource> {
        let needed = size.max(64 << 10);
        let mut slot = self.indirect_args.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((buffer, cap)) = &*slot
            && *cap >= needed
        {
            return Some(buffer.clone());
        }
        let prev = slot.as_ref().map_or(0, |(_, cap)| *cap);
        let alloc = uav_pool::uav_bucket_size(prev.saturating_mul(2).max(needed));
        let buffer = uav_pool::take_uav(host()?, alloc)?;
        name(&buffer, || format!("indirect arguments {alloc:#x}"));
        let old = slot.replace((buffer.clone(), alloc));
        drop(slot);
        if let Some((old_buf, old_cap)) = old {
            // It ends the list common, as every scratch buffer does.
            self.indirect_common(&old_buf);
            self.deferred().retired_uavs.push((old_buf, old_cap));
        }
        Some(buffer)
    }

    /// Where the next batch of clamped records goes: a device-local buffer
    /// the list keeps from recording to recording, the batch's place in it
    /// and the state the buffer is in. Alternates across pairs of 64 KiB
    /// buffers (`batch_ping_pong_slot`) so consecutive clamp batches do not
    /// stall on an `INDIRECT_ARGUMENT -> UNORDERED_ACCESS` transition draining
    /// the immediately preceding batch's indirect draws.
    pub(crate) fn batch_place(&self) -> Option<(ID3D12Resource, u32, D3D12_RESOURCE_STATES)> {
        use crate::indirect::batch::{JOBS, SLOT};
        let mut args = self.batch_args.lock().unwrap_or_else(|e| e.into_inner());
        let (buffer, slot) = batch_ping_pong_slot(args.1);
        while args.0.len() <= buffer {
            let size = uav_pool::BATCH_ARGS_BYTES;
            let made = uav_pool::take_uav(host()?, size)?;
            name(&made, || format!("indirect batches {size:#x}"));
            args.0.push(made);
        }
        args.1 += 1;
        // (Its first batch finds it as the recording before left it:
        // `batches_common`.)
        let state = if slot == 0 { D3D12_RESOURCE_STATE_COMMON } else { D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT };
        Some((args.0[buffer].clone(), slot * JOBS * SLOT, state))
    }

    /// Before the list closes: the scratch buffers of the batched clamps go
    /// back to the common state, where the next recording expects them.
    fn batches_common(&self) {
        let mut args = self.batch_args.lock().unwrap_or_else(|e| e.into_inner());
        let used = batch_buffers_used(std::mem::take(&mut args.1));
        if close_lean() >= 2 || (place::enhanced_batch_barriers() && self.list7.is_some()) {
            return;
        }
        let barriers: Vec<D3D12_RESOURCE_BARRIER> = args.0[..used]
            .iter()
            .map(|b| transition(b, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT, D3D12_RESOURCE_STATE_COMMON))
            .collect();
        if !barriers.is_empty() {
            self.has_direct_barrier.store(true, Ordering::Relaxed);
            // SAFETY: an open list and live buffers this recording left in
            // `INDIRECT_ARGUMENT`.
            unsafe { self.list.ResourceBarrier(&barriers) };
        }
    }

    /// Moves `scratch` back to the common state if a clamp left it readable
    /// as indirect arguments ([`HostList::indirect_readable`]): where the
    /// list's first clamp expects it. Done before the list closes and before
    /// a bigger scratch buffer replaces it: one barrier per list (where
    /// there was one per indirect execution), and the list ends as it
    /// begins however it is submitted.
    fn indirect_common(&self, scratch: &ID3D12Resource) {
        {
            let mut deferred = self.deferred();
            if deferred.indirect_readable != scratch.as_raw() as usize {
                return;
            }
            deferred.indirect_readable = 0;
        }
        if place::enhanced_batch_barriers() && self.list7.is_some() {
            return;
        }
        let barrier = transition(
            scratch,
            D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT,
            D3D12_RESOURCE_STATE_COMMON,
        );
        self.has_direct_barrier.store(true, Ordering::Relaxed);
        // SAFETY: an open list and a live buffer this recording left in
        // `INDIRECT_ARGUMENT`.
        unsafe { self.list.ResourceBarrier(&[barrier]) };
    }

    /// The state the list's indirect scratch buffer `scratch` is in at this
    /// point of the recording: indirect arguments if a clamp in this
    /// recording left it so ([`HostList::indirect_readable`]), otherwise
    /// common: the state a buffer is made in, and the one a recording
    /// leaves it in when it closes or replaces it ([`HostList::indirect_common`]).
    pub(crate) fn indirect_state(&self, scratch: &ID3D12Resource) -> D3D12_RESOURCE_STATES {
        if self.deferred().indirect_readable == scratch.as_raw() as usize {
            D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT
        } else {
            D3D12_RESOURCE_STATE_COMMON
        }
    }

    /// A clamp recorded in this list left `scratch` readable as indirect
    /// arguments. It stays so for every execution that reads it, until the
    /// next clamp moves it back to unordered access.
    pub(crate) fn indirect_readable(&self, scratch: &ID3D12Resource) {
        self.deferred().indirect_readable = scratch.as_raw() as usize;
    }

    /// A draw was dropped (`VICTORY_QUERIES=1`): the occlusion queries open now
    /// answer visible.
    #[allow(dead_code)]
    pub(crate) fn taint_queries(&self) {
        if crate::query::occlusion::enabled() {
            self.queries.lock().unwrap_or_else(|e| e.into_inner()).taint();
        }
    }

    /// Keeps `object` alive until the list is reset.
    pub(crate) fn keep(&self, object: &impl Interface) {
        if let Ok(object) = object.cast::<windows::core::IUnknown>() {
            self.deferred().kept.push(object);
        }
    }

    /// Keeps a Rust handle alive until the list is reset (after GPU completion
    /// and any `Late::Write` callbacks have finished).
    pub(crate) fn hold(&self, object: Box<dyn std::any::Any + Send>) {
        self.deferred().held.push(object);
    }

    /// Whether this is the first time since reset that `key` is registered for
    /// ray-tracing lifetime tracking on this list.
    pub(crate) fn first_rt(&self, key: usize) -> bool {
        self.deferred().rt_keys.insert(key)
    }

    /// Whether this is the first time since the reset that the list asks
    /// about `key` (a texture to bring up to date).
    pub(crate) fn first_use(&self, key: usize) -> bool {
        self.deferred().textures.insert(key)
    }

    /// Whether `key` was asked about ([`HostList::first_use`]) since the
    /// reset.
    pub(crate) fn used(&self, key: usize) -> bool {
        self.deferred().textures.contains(&key)
    }

    /// Runs `work` when the list is submitted, in order with its copies.
    /// `work` may write title memory (refreshes after it copy again).
    pub(crate) fn defer(&self, work: impl Fn() + Send + 'static) {
        let mut deferred = self.deferred();
        deferred.copies.push(Step::Run(Box::new(work)));
        deferred.title_written();
        drop(deferred);
        self.changed_something();
        self.changed_buffers();
    }

    /// As [`HostList::defer`], for work that writes only host memory.
    pub(crate) fn defer_host(&self, work: impl Fn() + Send + 'static) {
        self.deferred().copies.push(Step::Host(Box::new(work), (0, 0)));
    }

    /// As [`HostList::defer_host`], for work that reads `len` bytes of title
    /// memory at `from`.
    pub(crate) fn defer_host_read(&self, from: usize, len: usize, work: impl Fn() + Send + 'static) {
        self.deferred().copies.push(Step::Host(Box::new(work), (from, from + len)));
    }

    /// Brings a texture's staging buffer up to date when the list is
    /// submitted, keeping it alive until the list is reset.
    pub(crate) fn defer_texture(&self, staging: std::sync::Arc<crate::texture::Staging>) {
        self.deferred().copies.push(Step::Texture(staging));
    }

    pub(crate) fn defer_texture_ready(&self, staging: std::sync::Arc<crate::texture::Staging>) {
        self.deferred().copies.push(Step::TextureReady(staging));
    }

    /// A copy source owned exclusively by this list until reset after its
    /// last execution. A different list can prepare its movie plane concurrently.
    pub(crate) fn plane_upload(
        &self,
        size: u64,
        read: (usize, usize),
        fill: impl Fn(usize) + Send + 'static,
    ) -> Option<ID3D12Resource> {
        let chunk = take_chunk(host()?, size)?;
        let source = chunk.buffer.clone();
        let destination = chunk.data;
        let mut deferred = self.deferred();
        deferred.plane_uploads.push((chunk, size));
        deferred.copies.push(Step::Plane(read, Box::new(move || fill(destination))));
        Some(source)
    }

    /// Runs the list's submission-time steps; refreshes go into `batch`
    /// (the title's big buffers, a 174 MB one among them, are read by most
    /// lists of a submission, through many ranges). Copies and fills that
    /// `taken` names (by their place) are left out: they are done on the
    /// card ([`card_steps`]).
    fn run_deferred(&self, batch: &mut Batch, air: &[(usize, usize)], taken: impl Fn(usize) -> bool) {
        #[cfg(feature = "diagnostics")]
        use crate::copystat::{C, add};
        // The time and the bytes of the copies and fills, some 13,000 a
        // frame between 20,000 refreshes: summed here and added once.
        let (mut us, mut bytes) = (std::time::Duration::ZERO, 0u64);
        #[cfg(feature = "diagnostics")]
        let (mut copies, mut refreshes, mut refreshed) = (0u64, 0u64, 0u64);
        for (i, step) in self.deferred().copies.iter().enumerate() {
            if matches!(step, Step::Copy(..) | Step::Fill(..)) && taken(i) {
                continue;
            }
            let (started, copied) = match step {
                &Step::Copy(dst, src, len) => {
                    let started = std::time::Instant::now();
                    #[cfg(feature = "diagnostics")]
                    {
                        copies += 1;
                    }
                    batch.title_written_range(dst, len);
                    crate::port::copied(dst, src, len);
                    // Renderer port #7: into a heap's records, the rounds
                    // asked earlier did not see it.
                    if crate::descriptor::in_shader_heap(dst, len) {
                        crate::port_journal::prep_wrote();
                    }
                    copy_mapped(dst as *mut u8, src as *const u8, len, true);
                    // With the submission's one asking: the journal learns it.
                    crate::watch::wrote(dst, len);
                    // What the card holds there may be another value although
                    // ours did not change.
                    if send::own() {
                        crate::shadow::send_copied(dst, len);
                    }
                    (started, len)
                }
                &Step::Fill(dst, src, len, _) => {
                    #[cfg(feature = "diagnostics")]
                    {
                        copies += 1;
                    }
                    crate::port::filled(src, len);
                    if wide_fills() {
                        batch.fills.push((dst, src, len));
                        bytes += len as u64;
                        continue;
                    }
                    let started = std::time::Instant::now();
                    copy_mapped(dst as *mut u8, src as *const u8, len, false);
                    (started, len)
                }
                Step::Placed(p) => {
                    let started = std::time::Instant::now();
                    if crate::descriptor::in_shader_heap(p.dst, p.len) {
                        crate::port_journal::prep_wrote();
                    }
                    let free = !touches(air, p.src, p.src + p.len) && !touches(air, p.dst, p.dst + p.len);
                    if free {
                        batch.title_written_range(p.dst, p.len);
                    }
                    if let Some(bytes) = p.prepare(free) {
                        batch.placed.push((p.shadow.clone(), p.dst, bytes));
                    }
                    (started, p.len)
                }
                Step::Refresh(shadow, address, len) => {
                    #[cfg(feature = "diagnostics")]
                    {
                        refreshes += 1;
                        refreshed += *len as u64;
                    }
                    batch.add(shadow, *address, *len);
                    continue;
                }
                Step::Run(work) | Step::Host(work, _) => {
                    batch.fill();
                    #[cfg(feature = "diagnostics")]
                    let started = std::time::Instant::now();
                    if matches!(step, Step::Run(_)) {
                        batch.title_written();
                        // (It may write anywhere, a heap's records too.)
                        crate::port_journal::prep_wrote();
                    }
                    let _step = crate::timeline::span("a step of ours");
                    work();
                    // It wrote title memory, where is not known here: the
                    // submission's one asking ends, later refreshes ask anew.
                    if matches!(step, Step::Run(_)) {
                        crate::watch::ask_once_end();
                    }
                    #[cfg(feature = "diagnostics")]
                    {
                        add(C::Runs, 1);
                        add(C::RunUs, started.elapsed().as_micros() as u64);
                    }
                    continue;
                }
                Step::GpuWrite(shadow, address, len) => {
                    // The shaders start from the title's data: this copy's
                    // pending refresh first. The other copies' wait for
                    // the next flush of all (flushing all of them at every
                    // range a dispatch writes made thousands of write-watch
                    // askings a frame).
                    batch.flush_one(shadow);
                    #[cfg(feature = "diagnostics")]
                    let snapshot = std::time::Instant::now();
                    shadow.writing(*address, *len);
                    #[cfg(feature = "diagnostics")]
                    {
                        add(C::GpuWrites, 1);
                        add(C::SnapshotUs, snapshot.elapsed().as_micros() as u64);
                    }
                    continue;
                }
                Step::Texture(staging) => {
                    if batch.texture_due_staging(staging) {
                        batch.due.push(staging.clone());
                        if !wide_textures() {
                            batch.refresh_textures();
                        }
                    }
                    continue;
                }
                Step::TextureReady(staging) => {
                    // Sparse tile mappings must consume the mip mask from
                    // this refresh, rather than the preceding submission.
                    batch.refresh_textures();
                    if batch.texture_due_staging(staging) {
                        staging.refresh();
                    }
                    continue;
                }
                Step::Plane((_, len), fill) => {
                    let started = std::time::Instant::now();
                    fill();
                    PREPARING[2].fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
                    PREPARING[3].fetch_add(*len as u64, Ordering::Relaxed);
                    continue;
                }
            };
            us += started.elapsed();
            bytes += copied as u64;
        }
        PREPARING[0].fetch_add(us.as_micros() as u64, Ordering::Relaxed);
        PREPARING[1].fetch_add(bytes, Ordering::Relaxed);
        SPLIT[7].fetch_add(us.as_nanos() as u64, Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        {
            add(C::Copies, copies);
            add(C::CopyBytes, bytes);
            add(C::Refreshes, refreshes);
            add(C::RefreshBytes, refreshed);
        }
    }
}

/// The numbers of [`HostList::epoch`].
fn next_epoch() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// A table by a copy's address.
pub(crate) type ByCopy<T> = std::collections::HashMap<usize, T, std::hash::BuildHasherDefault<AddressHash>>;

/// A hash for addresses of ours: the bits that tell them apart, spread. The
/// tables it serves are asked 40,000 times a frame, and hold no one's keys
/// but our own.
#[derive(Default)]
pub(crate) struct AddressHash(u64);

impl std::hash::Hasher for AddressHash {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut chunks = bytes.chunks_exact(8);
        for chunk in &mut chunks {
            self.write_u64(u64::from_ne_bytes(chunk.try_into().expect("8-byte chunk")));
        }
        for &b in chunks.remainder() {
            self.write_u8(b);
        }
    }
    #[inline]
    fn write_usize(&mut self, n: usize) {
        let h = (self.0.rotate_left(5) ^ n as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        self.0 = h ^ (h >> 32);
    }
    #[inline]
    fn write_u64(&mut self, n: u64) {
        let h = (self.0.rotate_left(5) ^ n).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        self.0 = h ^ (h >> 32);
    }
    #[inline]
    fn write_u32(&mut self, n: u32) {
        self.write_u64(u64::from(n));
    }
    #[inline]
    fn write_u16(&mut self, n: u16) {
        self.write_u64(u64::from(n));
    }
    #[inline]
    fn write_u8(&mut self, n: u8) {
        self.write_u64(u64::from(n));
    }
}

/// Since the last frame-rate line, nanoseconds of the submitting thread's
/// preparing: the write-watch asking for a submission; the title's bytes put
/// in under flights' writes; the lists' steps, the refreshes among them; the
/// snapshots; what goes to copies in the card's memory; the lists sent; and
/// of the steps: the refreshes, and the copies and fills (those with the
/// refreshes a copy of title memory flushes). Of the asking, which ranges it
/// is of. Of the refreshes, those before ranges are given to shaders, one
/// copy at a time: nanoseconds, and how many. Ahead of all that: the wait for
/// the submission lock, the steps done on the card planned ([`card_steps`]),
/// the flights waited for, the heaps' records and what is swept; and, at the
/// end, the wait for the heaps' records.
static SPLIT: [std::sync::atomic::AtomicU64; 20] = [const { std::sync::atomic::AtomicU64::new(0) }; 20];

/// Since the last frame-rate line: flushes of refreshes, their refreshes,
/// those known to copy nothing, and those done on several threads.
static FLUSHES: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Counts into [`SPLIT`].
struct Split(std::cell::Cell<std::time::Instant>);

impl Split {
    fn begin() -> Split {
        Split(std::cell::Cell::new(std::time::Instant::now()))
    }

    /// Nanoseconds since the last part.
    fn so_far(&self) -> u64 {
        self.0.get().elapsed().as_nanos() as u64
    }

    /// What came since the last part was part `i`.
    fn part(&self, i: usize) {
        let now = std::time::Instant::now();
        SPLIT[i].fetch_add((now - self.0.replace(now)).as_nanos() as u64, Ordering::Relaxed);
    }
}

/// Whether per-frame submit split breakdown lines are emitted when INFO logging
/// is enabled (`VICTORY_SUBMIT_SPLIT=0` silences; on by default).
fn submit_split_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SUBMIT_SPLIT").is_none_or(|v| v != "0"))
}

/// Live VSync override (`0` = unset / read `VICTORY_VSYNC`, `1` = off, `2` = on).
static VSYNC_OVERRIDE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Live VSync toggle (`true` requests `Present(1, 0)` where supported).
pub fn set_vsync(on: bool) {
    VSYNC_OVERRIDE.store(if on { 2 } else { 1 }, Ordering::Release);
}

/// Whether explicit VSync (`VICTORY_VSYNC=1|on|true|yes` or [`set_vsync`]) is requested.
pub fn vsync_requested() -> bool {
    match VSYNC_OVERRIDE.load(Ordering::Acquire) {
        1 => return false,
        2 => return true,
        _ => {}
    }
    static ENV_VSYNC: OnceLock<bool> = OnceLock::new();
    *ENV_VSYNC.get_or_init(|| {
        std::env::var("VICTORY_VSYNC").is_ok_and(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "on" | "true" | "yes"
            )
        })
    })
}

/// Pure resolver for `(sync_interval, flags)` passed to `IDXGISwapChain::Present`.
fn resolve_present_params(
    vsync: bool,
    tearing: bool,
    dlssg_active: bool,
    dlssg_vsync_supported: Option<bool>,
) -> (u32, DXGI_PRESENT, bool) {
    if vsync {
        if dlssg_active && dlssg_vsync_supported == Some(false) {
            return (0, DXGI_PRESENT(0), true);
        }
        return (1, DXGI_PRESENT(0), false);
    }
    (
        0,
        if tearing {
            DXGI_PRESENT_ALLOW_TEARING
        } else {
            DXGI_PRESENT(0)
        },
        false,
    )
}

/// Resolved `(sync_interval, flags)` for `IDXGISwapChain::Present`.
/// When `VICTORY_VSYNC=1`, uses `Present(1, 0)` on plain/FSR paths and on
/// Streamline DLSS-G when `is_vsync_support_available` is supported (falling
/// back to `Present(0, 0)` if Streamline explicitly reports VSync unsupported).
pub(crate) fn present_params(tearing: bool) -> (u32, DXGI_PRESENT) {
    let (interval, flags, dlssg_blocked) = resolve_present_params(
        vsync_requested(),
        tearing,
        crate::streamline::fg_ready(),
        crate::streamline::dlssg_vsync_supported(),
    );
    if dlssg_blocked {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                "VSync: Streamline reports DLSS-G VSync unavailable on this driver/display \
                 (is_vsync_support_available=false); falling back to sync_interval=0 without tearing"
            );
        }
    }
    (interval, flags)
}

/// Whether tearing is forced off (`VICTORY_NO_TEARING=1|on|true`), even where
/// the OS supports `DXGI_PRESENT_ALLOW_TEARING`. Off by default: the current
/// auto-enable is unchanged. For focused borderless/direct-flip tear bands or
/// VRR conflicts; does not change the frame-rate cap. Leave unset when relying
/// on VRR (tearing off can add judder/latency at fps != refresh).
fn no_tearing() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("VICTORY_NO_TEARING")
            .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true"))
    })
}

/// Whether empty title lists are left out of their submission (A8,
/// `VICTORY_SKIP_UNTOUCHED_LISTS=1`). Off by default: enabling needs an A/B on
/// the rig (`victory-submit` timings and a visual check that no real work was
/// dropped). Only the exact value `1` turns it on.
fn skip_untouched_lists() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| parse_skip_untouched(std::env::var_os("VICTORY_SKIP_UNTOUCHED_LISTS")))
}

/// Only the exact value `1` enables the skip (A8); unset or anything else is off.
fn parse_skip_untouched(v: Option<std::ffi::OsString>) -> bool {
    v.is_some_and(|v| v == "1")
}

/// Whether frames are being captured to PNG (`VICTORY_CAPTURE`, diagnostics):
/// the analog of larp's `pix::capturing()`. While capturing, every list runs so
/// the saved frame reproduces what the title submitted. No capture module (and
/// no capture) in the plain build.
fn capturing_frames() -> bool {
    #[cfg(feature = "diagnostics")]
    {
        crate::capture::folder().is_some()
    }
    #[cfg(not(feature = "diagnostics"))]
    {
        false
    }
}

/// Empty title lists left out of submissions since the last frame line
/// (`SKIPPED_UNTOUCHED`, A8). Only grows while `skip_untouched_lists()` is on.
static SKIPPED_UNTOUCHED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The runs that must still go to the card when empty lists are skipped (A8):
/// the last run of each part (`parts` holds the boundaries where another part
/// begins) and the last run of the submission. Keeping them guarantees every
/// `ExecuteCommandLists` slice between the cuts derived from `firsts` holds at
/// least one list, so skipping never produces an empty call — including on the
/// `sender` path, which this file does not own. `firsts` still gets one entry
/// per run, so the index structure is unchanged.
fn skip_keep_last(parts: &[usize], nruns: usize) -> Vec<bool> {
    let mut keep = vec![false; nruns];
    for &n in parts {
        if n > 0 && n <= nruns {
            keep[n - 1] = true;
        }
    }
    if nruns > 0 {
        keep[nruns - 1] = true;
    }
    keep
}

/// The split of the preparing, per frame, for the frame-rate line.
fn split_line(frames: f64) {
    let ms: Vec<f64> = SPLIT.iter().map(|n| n.swap(0, Ordering::Relaxed) as f64 / 1e6 / frames).collect();
    let cs: Vec<f64> = CARD_SPLIT.iter().map(|n| n.swap(0, Ordering::Relaxed) as f64 / 1e6 / frames).collect();
    let f: Vec<f64> = FLUSHES.iter().map(|n| n.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    let e: Vec<f64> = crate::watch::early_asks().iter().map(|&n| n as f64 / frames).collect();
    let a: Vec<f64> = crate::watch::asks().iter().map(|&n| n as f64 / frames).collect();
    let h: Vec<f64> = crate::draw::HEAP_SPLIT.iter().map(|n| n.swap(0, Ordering::Relaxed) as f64 / 1e6 / frames).collect();
    let s: Vec<f64> = crate::shadow::send_stats().iter().map(|&n| n as f64 / frames).collect();
    if !submit_split_on() || !tracing::enabled!(tracing::Level::INFO) {
        let _ = aside::WAITED.swap(0, Ordering::Relaxed);
        return;
    }
    tracing::info!(
        "preparing per frame, the submitting thread: {:.1} ms asking the write watch ({:.1} of them finding what to ask), {:.1} putting the title's bytes under flights' \
         writes, {:.1} in the lists' steps (plan {:.1}, sift {:.1}, refreshes {:.1} in {:.0} flushes of {:.0}, {:.0} of them known to copy nothing, {:.0} on \
         several threads, {:.1} one at a time in {:.0} before shader writes; preludes {:.1}; copies and fills {:.1}, the refreshes before copies among them), {:.1} snapshots, {:.1} for copies in the \
         card's memory (dirty {:.1}, sync {:.1}, check {:.1}, tail {:.1}), {:.1} sending the lists (VICTORY_LIGHT_REFRESH is {}); ahead of these {:.1} waiting for the submission lock, {:.1} \
         planning steps done on the card, {:.1} waiting for flights, {:.1} the heaps' records and what is swept; at the end {:.1} waiting \
         for the heaps' records ({:.1} make_waiting+card_tables); asked early by a thread of its own {:.0} pieces of 2 MiB, {:.1} ms (VICTORY_ASK_EARLY)",
        ms[0],
        ms[8],
        ms[1],
        ms[2],
        ms[16],
        ms[17],
        ms[6],
        f[0],
        f[1],
        f[2],
        f[3],
        ms[9],
        ms[10] * 1e6,
        ms[18],
        ms[7],
        ms[3],
        ms[4],
        cs[0],
        cs[1],
        cs[2],
        cs[3],
        ms[5],
        if crate::watch::light() { "on" } else { "off" },
        ms[11],
        ms[12],
        ms[13],
        ms[14],
        ms[15],
        ms[19],
        e[0],
        e[1] / 1e3,
    );
    tracing::info!(
        "asking about title memory per frame, all threads: {:.0} kernel askings over {:.0} MB ({:.1} ms, {:.0} pages of 4 KiB found \
         written, {:.0} askings refused); {:.0} questions about holes; view ranges: {:.0} answered by their \
         bits, {:.0} by the guards whole, {:.0} block by block; {:.0} blocks made read-only, {:.0} opened by ourselves; {:.1} ms \
         waiting for the guards, {:.1} ms changing protections; pages taken for the card: {:.1} MB compared, {:.1} MB of them \
         as they were, {:.1} MB to go up in {:.0} runs (VICTORY_SEND_CHANGED)",
        a[0],
        a[1] / 1024.0,
        a[11] / 1e6,
        a[12],
        a[10],
        a[9],
        a[2],
        a[3],
        a[4],
        a[5],
        a[6],
        a[7] / 1e6,
        a[8] / 1e6,
        s[0] / 1048576.0,
        s[1] / 1048576.0,
        s[2] / 1048576.0,
        s[3],
    );
    tracing::info!(
        "the pass over the heap's views per frame: {:.1} ms looking at slots, {:.1} their copies' spans and refreshes, {:.1} textures; the \
         first two beside the recording (VICTORY_HEAP_PASS_ASIDE), {:.1} ms waited for at the lists' close",
        h[0],
        h[1],
        h[2],
        aside::WAITED.swap(0, Ordering::Relaxed) as f64 / 1e3 / frames,
    );
}

/// Whether a submission's refreshes of host copies run on several threads,
/// a copy to a thread (`VICTORY_WIDE_REFRESH=0` disables it; `=1` forces it).
///
/// A submission brings some sixty copies up to date, one after the other
/// on the submitting thread: for each, the pages the title wrote are asked
/// for and read through the kernel into the copy. That is the frame line's
/// "copies", 45-50 ms a frame, and the copies have nothing to do with one
/// another: each refresh writes its own copy and its own notes, and reads
/// title memory. With the switch the copies of a flush (four or more) are
/// spread over the threads kept for the snapshots (`crate::shadow::wide`).
/// The write-watch journal and the guards are behind their own locks, as
/// they are for the title's threads.
fn wide_refresh() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        wide_refresh_enabled(
            std::env::var("VICTORY_WIDE_REFRESH").ok().as_deref(),
            std::thread::available_parallelism().ok().map(|n| n.get()),
        )
    })
}

fn wide_refresh_enabled(setting: Option<&str>, logical_cpus: Option<usize>) -> bool {
    match setting {
        Some("1") => true,
        Some("0") => false,
        _ => logical_cpus.is_some_and(|n| n >= 4),
    }
}

#[cfg(test)]
mod wide_refresh_tests {
    use super::wide_refresh_enabled;

    #[test]
    fn parallel_refresh_is_default_on_multicore_and_can_be_overridden() {
        assert!(wide_refresh_enabled(None, Some(4)));
        assert!(wide_refresh_enabled(None, Some(16)));
        assert!(!wide_refresh_enabled(None, Some(2)));
        assert!(!wide_refresh_enabled(None, None));
        assert!(wide_refresh_enabled(Some("1"), Some(1)));
        assert!(!wide_refresh_enabled(Some("0"), Some(16)));
        assert!(wide_refresh_enabled(Some("auto"), Some(4)));
    }
}

/// A submission's refreshes not done yet, merged per buffer copy into the
/// range that covers them: done before a step that writes title memory or
/// gives a range to shaders, and before the lists run.
///
/// Also the textures brought up to date in the submission so far: most
/// lists of a world submission sample the same textures, and a texture in
/// physical-page memory is hashed whole each time it is checked. Checked
/// once, it is checked again only after a step that writes title memory.
#[derive(Default)]
struct Batch {
    refreshes: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
    /// Where each copy (by address) is in `refreshes`: the list that makes
    /// the heap's buffers ready adds some 4,100 copies, and searching them
    /// for every refresh of a submission was tens of millions of
    /// comparisons a frame.
    index: ByCopy<usize>,
    /// Staging buffers (by address) refreshed since the last title write,
    /// mapped to their title-memory `(start, end)` byte range so range-scoped
    /// title writes only evict overlapping textures.
    textures: ByCopy<(usize, usize)>,
    /// Those due ([`Batch::refresh_textures`]).
    due: Vec<std::sync::Arc<crate::texture::Staging>>,
    /// What copies at their place in the submission's lists put into title
    /// memory ([`place`]): the host copy, the title address, the bytes.
    placed: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, Vec<u8>)>,
    /// Fills not done yet (destination, source, bytes): [`wide_fills`].
    fills: Vec<(usize, usize, usize)>,
    /// Copies (by address) brought up to date ahead of the steps, and the
    /// range (from, to) ([`Batch::refresh_ahead`]).
    ahead: ByCopy<(usize, usize)>,
    /// `ahead` holds everything the submission refreshes
    /// ([`Batch::refresh_front`]).
    front: bool,
}

/// Whether the copies that a submission's shaders write are brought up to
/// date together, on several threads, ahead of its steps
/// (`VICTORY_REFRESH_AHEAD=0`: each before the step that gives it to them).
///
/// 580 copies a frame, one after the other on the submitting thread, 3.4 to
/// 6.5 ms (session play-1125-0203).
fn ahead_of_writes() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_REFRESH_AHEAD").is_none_or(|v| v != "0") && wide_refresh() && crate::watch::light())
}

/// Whether everything a submission refreshes is brought up to date in one go,
/// on several threads, ahead of its steps (`VICTORY_REFRESH_FRONT=1`, and with
/// `VICTORY_JOIN_PARTS`, which needs it; else in groups where the steps ask
/// for it). Measured on its own at nothing (run submit-1: refreshes 17.1 ms a
/// frame without, 18.3 with).
///
/// A submission's refreshes were done in up to five groups one after the other
/// (the copies its shaders write, those between its steps, what is left),
/// each ending with the threads waiting for the last copy; and the submitting
/// thread went over all the steps once for each question it has (what to ask
/// about, what flights may write too, what shaders write). A refresh may come
/// earlier than its step: the title's bytes are the same until a step writes
/// title memory, and behind such a step everything is asked for again, as it
/// was.
fn refresh_front() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    ahead_of_writes() && (joins_asked().0 > 1 || *ON.get_or_init(|| crate::switch::on("VICTORY_REFRESH_FRONT")))
}

/// Parallel sifting of large front-refresh batches before `ask_ahead`
/// (`VICTORY_FRONT_SIFT=0` disables; on by default).
fn front_sift() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_FRONT_SIFT").is_none_or(|v| v != "0"))
}

/// Parallel sifting of large mid-step refresh flushes before `ask_ahead`
/// (`VICTORY_FLUSH_SIFT=0` disables; on by default).
fn flush_sift() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_FLUSH_SIFT").is_none_or(|v| v != "0"))
}

/// Sifts out refreshes known to copy nothing on worker threads in parallel,
/// preserving order so clean buffers never inflate `GetWriteWatch` (`ask_ahead`)
/// ranges or worker dispatches. Acquires `JOURNAL.read()` once per worker
/// thread rather than per chunk.
fn sift_refreshes(
    refreshes: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
) -> Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> {
    const CHUNK: usize = 32;
    let total = refreshes.len();
    let refreshes = std::sync::Arc::new(refreshes);
    let keep: std::sync::Arc<Vec<AtomicBool>> =
        std::sync::Arc::new((0..total).map(|_| AtomicBool::new(false)).collect());
    let cursor = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let chunks = total.div_ceil(CHUNK);
    let workers = chunks.min(13);
    let (r, k) = (refreshes.clone(), keep.clone());
    crate::shadow::wide_each(workers, move |_| {
        let journal = crate::watch::journal_read();
        loop {
            let c = cursor.fetch_add(1, Ordering::Relaxed);
            if c >= chunks {
                break;
            }
            let lo = c * CHUNK;
            let hi = (lo + CHUNK).min(r.len());
            for i in lo..hi {
                let (shadow, from, to) = &r[i];
                if !shadow.nothing_new_in(&journal, *from, *to - *from) {
                    k[i].store(true, Ordering::Relaxed);
                }
            }
        }
    });
    let refreshes = std::sync::Arc::try_unwrap(refreshes).unwrap_or_else(|a| (*a).clone());
    let left: Vec<_> = refreshes
        .into_iter()
        .zip(keep.iter())
        .filter(|(_, k)| k.load(Ordering::Relaxed))
        .map(|(r, _)| r)
        .collect();
    let skipped = (total - left.len()) as u64;
    if skipped != 0 {
        FLUSHES[2].fetch_add(skipped, Ordering::Relaxed);
    }
    left
}

/// Per copy what is refreshed in front of a submission's steps, as
/// [`written_spans`]'s but of all copies, up to the copy's first write by
/// shaders in each part of the submission (`Touch::Part`: another begins).
/// What a part refreshes of a copy it has given to its shaders stays where it
/// stands: around what they write. What a later part refreshes is the
/// title's bytes of before either.
fn front_spans(steps: impl Iterator<Item = Touch>) -> Vec<(usize, usize, usize)> {
    let mut at: ByCopy<usize> = ByCopy::default();
    // (Copy, from, to), in the order they come, and the part that gave it to
    // shaders last.
    let mut spans: Vec<(usize, usize, usize)> = Vec::new();
    let mut given: Vec<u32> = Vec::new();
    let (mut part, mut last) = (1, usize::MAX);
    for step in steps {
        match step {
            Touch::Refresh(copy, from, to) => {
                // (Most come several times on end.)
                let i = if spans.get(last).is_some_and(|s| s.0 == copy) {
                    last
                } else {
                    *at.entry(copy).or_insert_with(|| {
                        spans.push((copy, usize::MAX, 0));
                        given.push(0);
                        spans.len() - 1
                    })
                };
                last = i;
                if given[i] != part {
                    let span = &mut spans[i];
                    (span.1, span.2) = (span.1.min(from), span.2.max(to));
                }
            }
            Touch::Write(copy) => {
                let i = *at.entry(copy).or_insert_with(|| {
                    spans.push((copy, usize::MAX, 0));
                    given.push(0);
                    spans.len() - 1
                });
                given[i] = part;
            }
            Touch::Part => part += 1,
            Touch::Title | Touch::Nothing => {}
        }
    }
    spans.retain(|s| s.1 < s.2);
    spans
}

/// Per-copy refresh summary inside one [`ListFront`]:
/// `(key, shadow, all_from, all_to, asked_ahead)`.
type FrontRefresh = (usize, std::sync::Arc<crate::shadow::Shadow>, usize, usize, bool);

/// Per-list deduplicated shader write declaration `(copy_key, shadow, from, to)`.
type FrontWrite = (usize, std::sync::Arc<crate::shadow::Shadow>, usize, usize);

/// One list's folded view of its deferred steps for `ask_once`,
/// `stale_under_flights`, [`declared_writes_from`], `blocked_by`, `card_steps`,
/// `joinable`, and [`Batch::refresh_front_from`] — built once at
/// [`HostList::close`] on `victory-thin` worker threads with a single `ByCopy`
/// table.
#[derive(Default)]
pub(super) struct ListFront {
    /// The copies it touches, in the order of their first touch, each with
    /// the span its refreshes cover before the list's first write of it by
    /// shaders (`usize::MAX, 0`: none) and whether it writes it: what
    /// [`join_fronts`] takes.
    copies: Vec<(usize, usize, usize, bool)>,
    /// Unique copies refreshed anywhere in this list (including after a shader
    /// write), with their full refresh span and cached `asked_ahead` flag for
    /// `ask_once` and `stale_under_flights`.
    refreshes: Vec<FrontRefresh>,
    /// Unique shader write declarations recorded in this list.
    gpu_writes: Vec<FrontWrite>,
    /// The textures to bring up to date, in order.
    textures: Vec<std::sync::Arc<crate::texture::Staging>>,
    /// Exact indices into `Deferred::copies` for non-refresh steps inspected by
    /// `blocked_by` and `card_steps::does_of` (`Copy`, `Fill`, `Texture`,
    /// `TextureReady`, `Plane`, `Placed`, `Run`, non-empty `Host`).
    pub(super) card_steps: Vec<u32>,
    /// Whether this list contains any `Step::Placed`.
    pub(super) has_placed: bool,
    /// Whether this list contains any `Step::Copy` or `Step::Run`.
    has_copy_or_run: bool,
    /// Whether this list contains any `Step::Plane` or `Step::TextureReady`.
    has_plane_or_ready: bool,
    /// Whether `textures` was populated during this scan (`wide_textures()`).
    has_textures: bool,
}

/// Folds one list's deferred steps in a single pass with a single `ByCopy` map.
fn list_front(steps: &[Step], textures: bool) -> ListFront {
    debug_assert!(steps.len() <= u32::MAX as usize);
    let mut copies: Vec<(usize, usize, usize, bool)> = Vec::new();
    let mut refreshes: Vec<FrontRefresh> = Vec::new();
    // Per entry in `copies`: index into `refreshes` (`u32::MAX` until refreshed).
    let mut refresh_at: Vec<u32> = Vec::new();
    let mut gpu_writes: Vec<FrontWrite> = Vec::new();
    let mut seen_writes: Option<std::collections::HashSet<(usize, usize, usize), std::hash::BuildHasherDefault<AddressHash>>> = None;
    let mut staged: Vec<std::sync::Arc<crate::texture::Staging>> = Vec::new();
    let mut card_steps: Vec<u32> = Vec::new();
    let mut has_placed = false;
    let mut has_copy_or_run = false;
    let mut has_plane_or_ready = false;
    let mut at: ByCopy<usize> = ByCopy::default();
    let mut last = usize::MAX;
    for (idx, step) in steps.iter().enumerate() {
        match step {
            Step::Refresh(shadow, from, len) => {
                let key = std::sync::Arc::as_ptr(shadow) as usize;
                let end = *from + *len;
                let i = if copies.get(last).is_some_and(|c| c.0 == key) {
                    last
                } else {
                    *at.entry(key).or_insert_with(|| {
                        copies.push((key, usize::MAX, 0, false));
                        refresh_at.push(u32::MAX);
                        copies.len() - 1
                    })
                };
                last = i;
                let c = &mut copies[i];
                if !c.3 {
                    (c.1, c.2) = (c.1.min(*from), c.2.max(end));
                }
                let r_idx = refresh_at[i];
                if r_idx == u32::MAX {
                    refresh_at[i] = refreshes.len() as u32;
                    refreshes.push((key, shadow.clone(), *from, end, shadow.asked_ahead()));
                } else {
                    let r = &mut refreshes[r_idx as usize];
                    (r.2, r.3) = (r.2.min(*from), r.3.max(end));
                }
            }
            Step::GpuWrite(shadow, address, len) => {
                let key = std::sync::Arc::as_ptr(shadow) as usize;
                let i = if copies.get(last).is_some_and(|c| c.0 == key) {
                    last
                } else {
                    *at.entry(key).or_insert_with(|| {
                        copies.push((key, usize::MAX, 0, false));
                        refresh_at.push(u32::MAX);
                        copies.len() - 1
                    })
                };
                last = i;
                copies[i].3 = true;
                let seen = seen_writes.get_or_insert_with(Default::default);
                if seen.insert((key, *address, *len)) {
                    gpu_writes.push((key, shadow.clone(), *address, *address + *len));
                }
            }
            Step::Texture(staging) => {
                card_steps.push(idx as u32);
                if textures {
                    staged.push(staging.clone());
                }
            }
            Step::TextureReady(_) | Step::Plane(..) => {
                has_plane_or_ready = true;
                card_steps.push(idx as u32);
            }
            Step::Copy(..) | Step::Run(_) => {
                has_copy_or_run = true;
                card_steps.push(idx as u32);
            }
            Step::Placed(_) => {
                has_placed = true;
                card_steps.push(idx as u32);
            }
            Step::Fill(..) => {
                card_steps.push(idx as u32);
            }
            Step::Host(_, (from, to)) if *from < *to => {
                card_steps.push(idx as u32);
            }
            Step::Host(..) => {}
        }
    }
    ListFront {
        copies,
        refreshes,
        gpu_writes,
        textures: staged,
        card_steps,
        has_placed,
        has_copy_or_run,
        has_plane_or_ready,
        has_textures: textures,
    }
}

/// Collects each list's [`ListFront`] summary (O(1) `Arc::clone` for lists
/// closed via [`HostList::close`]).
fn scan_fronts(runs: &[&HostList], textures: bool) -> Vec<std::sync::Arc<ListFront>> {
    runs.iter().map(|list| list.front_summary(textures)).collect()
}

/// Extracts `ask_once_all` kernel ranges, guarded view ranges, and in-flight
/// `pending` shadow spans from pre-scanned [`ListFront`]s without touching
/// `list.deferred()` again.
#[allow(clippy::type_complexity)]
fn extract_ask_and_pending(
    fronts: &[std::sync::Arc<ListFront>],
    behind: bool,
) -> (
    Vec<(usize, usize)>,
    Vec<(usize, usize)>,
    Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
) {
    let cap = fronts.iter().map(|f| f.refreshes.len()).max().unwrap_or(0);
    let mut spans: ByCopy<(usize, usize)> = ByCopy::with_capacity_and_hasher(cap, Default::default());
    let mut view_spans: ByCopy<(usize, usize)> = ByCopy::default();
    let mut pending: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> = Vec::new();
    let mut pending_places: ByCopy<usize> = ByCopy::default();
    for front in fronts {
        for &(key, ref shadow, from, to, asked_ahead) in &front.refreshes {
            if shadow.is_guarded() {
                let span = view_spans.entry(key).or_insert((from, to));
                *span = (span.0.min(from), span.1.max(to));
            } else if asked_ahead {
                let span = spans.entry(key).or_insert((from, to));
                *span = (span.0.min(from), span.1.max(to));
            }
            if behind && shadow.writes_pending() {
                match pending_places.entry(key) {
                    std::collections::hash_map::Entry::Occupied(e) => {
                        let s = &mut pending[*e.get()];
                        (s.1, s.2) = (s.1.min(from), s.2.max(to));
                    }
                    std::collections::hash_map::Entry::Vacant(e) => {
                        let idx = pending.len();
                        e.insert(idx);
                        pending.push((shadow.clone(), from, to));
                    }
                }
            }
        }
    }
    (spans.into_values().collect(), view_spans.into_values().collect(), pending)
}

/// Extracts only in-flight `pending` shadow spans from pre-scanned [`ListFront`]s
/// when `early_ask` already gathered kernel and view spans.
fn extract_pending(
    fronts: &[std::sync::Arc<ListFront>],
) -> Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> {
    let mut pending: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> = Vec::new();
    let mut pending_places: ByCopy<usize> = ByCopy::default();
    for front in fronts {
        for &(key, ref shadow, from, to, _) in &front.refreshes {
            if shadow.writes_pending() {
                match pending_places.entry(key) {
                    std::collections::hash_map::Entry::Occupied(e) => {
                        let s = &mut pending[*e.get()];
                        (s.1, s.2) = (s.1.min(from), s.2.max(to));
                    }
                    std::collections::hash_map::Entry::Vacant(e) => {
                        let idx = pending.len();
                        e.insert(idx);
                        pending.push((shadow.clone(), from, to));
                    }
                }
            }
        }
    }
    pending
}

/// Merges pre-scanned [`ListFront::gpu_writes`] into the exact same [`Declared`]
/// output as [`declared_writes`], avoiding a second sequential walk over every
/// list's `deferred().copies`.
fn declared_writes_from(fronts: &[std::sync::Arc<ListFront>]) -> Vec<Declared> {
    let mut back: Vec<Declared> = Vec::new();
    let mut places: ByCopy<usize> = ByCopy::default();
    let mut seen = std::collections::HashSet::<(usize, usize, usize), std::hash::BuildHasherDefault<AddressHash>>::default();
    for front in fronts {
        for &(key, ref shadow, from, to) in &front.gpu_writes {
            if !seen.insert((key, from, to)) {
                continue;
            }
            let i = *places.entry(key).or_insert_with(|| {
                back.push((shadow.clone(), Vec::new()));
                back.len() - 1
            });
            back[i].1.push((from, to));
        }
    }
    back
}

/// Touches of one list, per copy in the order of their first touch: the span
/// of its refreshes before its first write, and whether it is written.
#[cfg(test)]
fn fold_touches(touches: impl Iterator<Item = Touch>) -> Vec<(usize, usize, usize, bool)> {
    let mut at: ByCopy<usize> = ByCopy::default();
    let mut copies: Vec<(usize, usize, usize, bool)> = Vec::new();
    let mut last = usize::MAX;
    for touch in touches {
        let (key, range) = match touch {
            Touch::Refresh(key, from, to) => (key, Some((from, to))),
            Touch::Write(key) => (key, None),
            _ => continue,
        };
        // (Most come several times on end.)
        let i = if copies.get(last).is_some_and(|c| c.0 == key) {
            last
        } else {
            *at.entry(key).or_insert_with(|| {
                copies.push((key, usize::MAX, 0, false));
                copies.len() - 1
            })
        };
        last = i;
        let c = &mut copies[i];
        match range {
            Some((from, to)) if !c.3 => (c.1, c.2) = (c.1.min(from), c.2.max(to)),
            Some(_) => {}
            None => c.3 = true,
        }
    }
    copies
}

/// [`front_spans`] of the lists whose parts are `lists` ([`list_front`]), a
/// new part of the submission beginning at each of `parts`: the same spans,
/// in the same order (`front_tests`).
fn join_keys<'a>(lists: impl Iterator<Item = &'a [(usize, usize, usize, bool)]>, parts: &[usize]) -> Vec<(usize, usize, usize)> {
    let mut at: ByCopy<usize> = ByCopy::default();
    let mut spans: Vec<(usize, usize, usize)> = Vec::new();
    let mut given: Vec<u32> = Vec::new();
    let mut part = 1;
    for (n, copies) in lists.enumerate() {
        if parts.contains(&n) {
            part += 1;
        }
        for &(key, from, to, written) in copies {
            let i = *at.entry(key).or_insert_with(|| {
                spans.push((key, usize::MAX, 0));
                given.push(0);
                spans.len() - 1
            });
            // What the list refreshes before it writes the copy counts unless
            // an earlier list of this part gave the copy to shaders.
            if given[i] != part && from < to {
                (spans[i].1, spans[i].2) = (spans[i].1.min(from), spans[i].2.max(to));
            }
            if written {
                given[i] = part;
            }
        }
    }
    spans.retain(|s| s.1 < s.2);
    spans
}

/// [`join_keys`] of the lists' parts, with their copies.
fn join_fronts(fronts: &[std::sync::Arc<ListFront>], parts: &[usize]) -> Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)> {
    let cap = fronts.iter().map(|f| f.refreshes.len()).max().unwrap_or(0);
    let mut shadows: ByCopy<&std::sync::Arc<crate::shadow::Shadow>> =
        ByCopy::with_capacity_and_hasher(cap, Default::default());
    for front in fronts {
        for &(key, ref shadow, ..) in &front.refreshes {
            shadows.entry(key).or_insert(shadow);
        }
    }
    join_keys(fronts.iter().map(|f| f.copies.as_slice()), parts)
        .into_iter()
        .filter_map(|(key, from, to)| Some(((*shadows.get(&key)?).clone(), from, to)))
        .collect()
}

#[cfg(test)]
mod front_tests {
    use super::{Touch, fold_touches, front_spans, join_keys};

    /// Random submissions of lists (refreshes and shaders' writes of a few
    /// copies, new parts now and then): each list folded on its own and the
    /// folds joined in order give what the whole submission's touches give,
    /// span for span, in the same order (renderer port #6's planning).
    #[test]
    fn lists_folded_apart_and_joined_give_the_submissions_spans() {
        let mut seed = 0x9e37_79b9_u64;
        let mut next = |n: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) as usize % n
        };
        for _ in 0..3000 {
            let lists = 1 + next(8);
            let copies = 1 + next(6);
            let mut parts = Vec::new();
            let mut whole: Vec<Touch> = Vec::new();
            let mut folds = Vec::new();
            for n in 0..lists {
                if n > 0 && next(4) == 0 {
                    parts.push(n);
                    whole.push(Touch::Part);
                }
                let mut mine: Vec<Touch> = Vec::new();
                for _ in 0..next(12) {
                    let key = 0x1000 * (1 + next(copies));
                    if next(5) == 0 {
                        mine.push(Touch::Write(key));
                        whole.push(Touch::Write(key));
                    } else {
                        let from = next(100);
                        let to = from + 1 + next(50);
                        mine.push(Touch::Refresh(key, from, to));
                        whole.push(Touch::Refresh(key, from, to));
                    }
                }
                folds.push(fold_touches(mine.into_iter()));
            }
            let want = front_spans(whole.into_iter());
            let got = join_keys(folds.iter().map(|f| f.as_slice()), &parts);
            assert_eq!(got, want, "parts {parts:?}");
        }
    }

    #[test]
    fn list_front_unifies_ask_once_and_front_spans_even_when_write_precedes_refresh() {
        use super::{Step, extract_ask_and_pending, join_fronts, list_front};
        use std::sync::Arc;
        let mut backing_a = vec![0u8; 4096];
        let mut backing_b = vec![0u8; 4096];
        let a = crate::shadow::Shadow::unbacked(0x10_0000, backing_a.as_mut_ptr(), 4096, false);
        let b = crate::shadow::Shadow::unbacked(0x20_0000, backing_b.as_mut_ptr(), 4096, false);
        // List 0: GpuWrite(a) BEFORE Refresh(a, 100..200) -> must still appear in ask_once,
        // NOT in front_spans; Refresh(b, 10..50) + GpuWrite(b) + Refresh(b, 60..120) ->
        // ask_once sees full 10..120 while front_spans sees only pre-write 10..50.
        let steps0 = vec![
            Step::GpuWrite(a.clone(), 0x10_0000, 64),
            Step::Refresh(a.clone(), 0x10_0064, 100),
            Step::Refresh(b.clone(), 0x20_000a, 40),
            Step::GpuWrite(b.clone(), 0x20_0000, 32),
            Step::Refresh(b.clone(), 0x20_003c, 60),
        ];
        // List 1 (new part): Refresh(a, 0..32) + Refresh(b, 200..240)
        let steps1 = vec![
            Step::Refresh(a.clone(), 0x10_0000, 32),
            Step::Refresh(b.clone(), 0x20_00c8, 40),
        ];
        let fronts = vec![
            Arc::new(list_front(&steps0, false)),
            Arc::new(list_front(&steps1, false)),
        ];
        let (mut ranges, view_ranges, pending) = extract_ask_and_pending(&fronts, false);
        assert!(view_ranges.is_empty());
        assert!(pending.is_empty());
        ranges.sort_unstable();
        assert_eq!(
            ranges,
            vec![(0x10_0000, 0x10_00c8), (0x20_000a, 0x20_00f0)],
            "ask_once spans must cover all refreshes including post-GpuWrite ones"
        );
        // With no part cut (same part): a was written in list 0 so list 1's refresh is NOT in front_spans;
        // b was written in list 0 so only list 0's pre-write 0x20_000a..0x20_0032 is in front_spans.
        let joined_same = join_fronts(&fronts, &[]);
        assert_eq!(joined_same.len(), 1);
        assert!(Arc::ptr_eq(&joined_same[0].0, &b));
        assert_eq!((joined_same[0].1, joined_same[0].2), (0x20_000a, 0x20_0032));
        // With a part cut at list 1: list 1 starts a new part, so both a (0..32) and b (10..240) appear.
        let joined_cut = join_fronts(&fronts, &[1]);
        assert_eq!(joined_cut.len(), 2);
        assert!(Arc::ptr_eq(&joined_cut[0].0, &a));
        assert_eq!((joined_cut[0].1, joined_cut[0].2), (0x10_0000, 0x10_0020));
        assert!(Arc::ptr_eq(&joined_cut[1].0, &b));
        assert_eq!((joined_cut[1].1, joined_cut[1].2), (0x20_000a, 0x20_00f0));
    }

    #[test]
    fn declared_writes_from_fronts_deduplicates_across_lists() {
        use super::{Step, declared_writes_from, list_front};
        use std::sync::Arc;
        let mut backing_a = vec![0u8; 4096];
        let mut backing_b = vec![0u8; 4096];
        let a = crate::shadow::Shadow::unbacked(0x10_0000, backing_a.as_mut_ptr(), 4096, false);
        let b = crate::shadow::Shadow::unbacked(0x20_0000, backing_b.as_mut_ptr(), 4096, false);
        let steps0 = vec![
            Step::GpuWrite(a.clone(), 0x10_0000, 64),
            Step::GpuWrite(a.clone(), 0x10_0000, 64),
            Step::GpuWrite(b.clone(), 0x20_0100, 128),
        ];
        let steps1 = vec![
            Step::GpuWrite(a.clone(), 0x10_0000, 64),
            Step::GpuWrite(a.clone(), 0x10_0200, 32),
        ];
        let fronts = vec![
            Arc::new(list_front(&steps0, false)),
            Arc::new(list_front(&steps1, false)),
        ];
        let declared = declared_writes_from(&fronts);
        assert_eq!(declared.len(), 2);
        assert!(Arc::ptr_eq(&declared[0].0, &a));
        assert_eq!(declared[0].1, vec![(0x10_0000, 0x10_0040), (0x10_0200, 0x10_0220)]);
        assert!(Arc::ptr_eq(&declared[1].0, &b));
        assert_eq!(declared[1].1, vec![(0x20_0100, 0x20_0180)]);
    }

    #[test]
    fn list_front_tracks_card_steps_and_joinable_flags() {
        use super::{Step, list_front};
        let mut backing = vec![0u8; 4096];
        let s = crate::shadow::Shadow::unbacked(0x10_0000, backing.as_mut_ptr(), 4096, false);
        let steps = vec![
            Step::Refresh(s.clone(), 0x10_0000, 64),
            Step::Fill(0x20_0000, 0x10_0000, 64, None),
            Step::GpuWrite(s.clone(), 0x10_0000, 64),
            Step::Copy(0x30_0000, 0x10_0000, 32),
            Step::Host(Box::new(|| {}), (0, 0)),
            Step::Host(Box::new(|| {}), (0x10_0000, 0x10_0040)),
        ];
        let front = list_front(&steps, false);
        assert_eq!(front.card_steps, vec![1, 3, 5]);
        assert!(front.has_copy_or_run);
        assert!(!front.has_placed);
        assert!(!front.has_plane_or_ready);
    }

    #[test]
    fn title_written_range_evicts_only_overlapping_ahead_and_textures() {
        use super::Batch;
        let mut batch = Batch::default();
        batch.ahead.insert(1, (0x10_0000, 0x10_4000));
        batch.ahead.insert(2, (0x20_0000, 0x20_4000));
        batch.ahead.insert(3, (0x10_4000, 0x10_8000));
        batch.textures.insert(10, (0x10_1000, 0x10_2000));
        batch.textures.insert(20, (0x30_0000, 0x30_8000));
        // Write inside [0x10_0800, 0x10_1800) overlaps ahead[1] and textures[10] only.
        batch.title_written_range(0x10_0800, 0x1000);
        assert!(!batch.ahead.contains_key(&1), "overlapping ahead entry evicted");
        assert!(batch.ahead.contains_key(&2), "disjoint ahead entry preserved");
        assert!(batch.ahead.contains_key(&3), "adjacent non-overlapping ahead entry preserved");
        assert!(!batch.textures.contains_key(&10), "overlapping texture entry evicted");
        assert!(batch.textures.contains_key(&20), "disjoint texture entry preserved");
    }
}

/// What a step is to the copies' refreshes, for [`written_spans`].
enum Touch {
    /// A refresh of a copy (by address), from, to.
    Refresh(usize, usize, usize),
    /// The copy is given to shaders.
    Write(usize),
    /// Title memory is written.
    Title,
    Nothing,
    /// Another part of the submission begins.
    Part,
}

/// Of `steps`, up to the first that writes title memory: the copies given to
/// shaders, each with the range its refreshes before that cover.
fn written_spans(steps: impl Iterator<Item = Touch>) -> Vec<(usize, usize, usize)> {
    // (From, to, given to shaders.)
    let mut spans: ByCopy<(usize, usize, bool)> = ByCopy::default();
    for step in steps {
        match step {
            Touch::Refresh(copy, from, to) => {
                let span = spans.entry(copy).or_insert((from, to, false));
                if !span.2 {
                    (span.0, span.1) = (span.0.min(from), span.1.max(to));
                }
            }
            // (Not refreshed before: nothing of it is due.)
            Touch::Write(copy) => {
                if let Some(span) = spans.get_mut(&copy) {
                    span.2 = true;
                }
            }
            Touch::Title => break,
            Touch::Nothing | Touch::Part => {}
        }
    }
    spans.into_iter().filter(|(_, s)| s.2).map(|(copy, (from, to, _))| (copy, from, to)).collect()
}

#[cfg(test)]
mod written_spans_tests {
    use super::{Touch, front_spans, split, written_spans};

    #[test]
    fn everything_is_refreshed_in_front_but_what_a_part_gave_its_shaders() {
        use Touch::{Nothing, Part, Refresh, Title, Write};
        let found = front_spans(
            [
                Refresh(1, 10, 20),
                Refresh(1, 12, 25),
                Refresh(2, 0, 5),
                Nothing,
                Write(1),
                // (Around what the part's own shaders write.)
                Refresh(1, 0, 100),
                Write(3),
                Refresh(3, 1, 2),
                Title,
                Refresh(4, 7, 9),
                Part,
                // The next part's bytes under the first one's writes.
                Refresh(1, 30, 40),
                Write(4),
                Refresh(4, 0, 9),
            ]
            .into_iter(),
        );
        assert_eq!(found, [(1, 10, 40), (2, 0, 5), (4, 7, 9)]);
    }

    #[test]
    fn a_submission_is_cut_between_its_lists() {
        // Lists c and e are in neither half's order: they go with the first.
        let Ok([first, second]) = split(vec!['a', 'b', 'c', 'd', 'e'], vec![1, 3, 0], 1) else {
            panic!("no list is named twice");
        };
        let run = |(lists, order): &(Vec<char>, Vec<usize>)| order.iter().map(|&i| lists[i]).collect::<String>();
        assert_eq!((run(&first), run(&second)), ("b".into(), "da".into()));
        assert_eq!(first.0.len() + second.0.len(), 5);
        assert!(split(vec!['a', 'b'], vec![0, 1, 0], 2).is_err());
        assert!(split(vec!['a', 'b'], vec![0, 1], 0).is_err());
    }

    #[test]
    fn what_is_written_is_refreshed_ahead_up_to_its_write_and_to_title_writes() {
        use Touch::{Nothing, Refresh, Title, Write};
        let mut found = written_spans(
            [
                Refresh(1, 10, 20),
                Refresh(2, 0, 5),
                Nothing,
                Refresh(1, 30, 40),
                Write(1),
                Refresh(1, 0, 100),
                Write(3),
                Refresh(3, 1, 2),
                Refresh(4, 7, 9),
                Write(4),
                Title,
                Write(2),
            ]
            .into_iter(),
        );
        found.sort_unstable();
        assert_eq!(found, [(1, 10, 40), (4, 7, 9)]);
    }
}

/// Whether the fills of a submission's upload memory are done together on
/// several threads (`VICTORY_WIDE_FILLS=0`: one after the other, where the
/// lists name them).
///
/// They are 7,000 to 12,000 a frame, some 500 bytes each, 5 ms of the
/// submitting thread. Each reads title memory and writes memory of its own
/// that the card alone reads, when the lists run; they are done before the
/// next step that writes title memory or runs code of ours, and before the
/// submission goes on from its steps.
fn wide_fills() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WIDE_FILLS").is_none_or(|v| v != "0") && wide_refresh())
}

/// Whether a submission's textures are brought up to date on several
/// threads (`VICTORY_WIDE_TEXTURES=0`: one after the other, where the lists
/// name them, as before).
///
/// They are read, hashed and, if they changed, detiled into their staging
/// buffers: 5 ms a frame of the submitting thread, for some 16 MB. Each has
/// its own buffer, notes and lock, and is refreshed by the title's own
/// threads as it is. They are done before the next step that writes title
/// memory, as the copies' refreshes are, and before the lists go to the
/// card. What is new: the note of a list that its upload takes what the
/// buffer then holds (`texture.rs`, `dirty`) may come ahead of the refresh
/// an earlier list of the submission asked for, not behind it. The texture
/// is then uploaded by a later list too, once more than needed.
fn wide_textures() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WIDE_TEXTURES").is_none_or(|v| v != "0") && wide_refresh())
}

impl Batch {
    fn add(&mut self, shadow: &std::sync::Arc<crate::shadow::Shadow>, address: usize, len: usize) {
        let end = address + len;
        let key = std::sync::Arc::as_ptr(shadow) as usize;
        if self.ahead.get(&key).is_some_and(|&(from, to)| from <= address && end <= to) {
            return;
        }
        match self.index.get(&key) {
            Some(&at) => {
                let r = &mut self.refreshes[at];
                (r.1, r.2) = (r.1.min(address), r.2.max(end));
            }
            None => {
                self.index.insert(key, self.refreshes.len());
                self.refreshes.push((shadow.clone(), address, end));
            }
        }
    }

    /// Before shaders are given a range of `shadow`'s copy: its pending
    /// refresh is done, the others stay pending.
    fn flush_one(&mut self, shadow: &std::sync::Arc<crate::shadow::Shadow>) {
        // From here on it is refreshed around what the shaders write. (What
        // is in front of all the steps was, up to here.)
        if !self.front {
            self.ahead.remove(&(std::sync::Arc::as_ptr(shadow) as usize));
        }
        let Some(at) = self.index.remove(&(std::sync::Arc::as_ptr(shadow) as usize)) else {
            return;
        };
        let (shadow, from, to) = self.refreshes.swap_remove(at);
        // The last entry took its place.
        if let Some(moved) = self.refreshes.get(at) {
            self.index.insert(std::sync::Arc::as_ptr(&moved.0) as usize, at);
        }
        let started = std::time::Instant::now();
        if !(crate::watch::light() && shadow.nothing_new(from, to - from)) {
            Self::update(&shadow, from, to);
        }
        let ns = started.elapsed().as_nanos() as u64;
        SPLIT[6].fetch_add(ns, Ordering::Relaxed);
        SPLIT[9].fetch_add(ns, Ordering::Relaxed);
        SPLIT[10].fetch_add(1, Ordering::Relaxed);
    }

    /// Brings `[from, to)` of a copy up to date, timed.
    fn update(shadow: &crate::shadow::Shadow, from: usize, to: usize) {
        let started = std::time::Instant::now();
        let _one = crate::timeline::span("a copy's refresh");
        let copied = shadow.update(from, to - from);
        let us = started.elapsed().as_micros() as u64;
        #[cfg(feature = "diagnostics")]
        crate::copystat::range(from, to - from, us, 0);
        PREPARING[0].fetch_add(us, Ordering::Relaxed);
        PREPARING[1].fetch_add(copied as u64, Ordering::Relaxed);
    }

    /// Whether `staging` is still to be refreshed in this submission (and
    /// notes it refreshed, together with its title-memory span).
    fn texture_due_staging(&mut self, staging: &std::sync::Arc<crate::texture::Staging>) -> bool {
        let key = std::sync::Arc::as_ptr(staging) as usize;
        let (at, len) = staging.memory();
        self.textures.insert(key, (at, at.saturating_add(len))).is_none()
    }

    #[cfg(test)]
    fn texture_due<T>(&mut self, staging: &std::sync::Arc<T>) -> bool {
        self.textures
            .insert(std::sync::Arc::as_ptr(staging) as *const () as usize, (0, usize::MAX))
            .is_none()
    }

    /// Before a step that may write arbitrary title memory: pending refreshes
    /// are done first, and all cached refreshes and textures are cleared.
    fn title_written(&mut self) {
        self.flush();
        self.ahead.clear();
        self.textures.clear();
    }

    /// Flushes one pending refresh that overlaps an upcoming title write without
    /// altering `ahead` globally (caller evicts overlapping `ahead` entries).
    fn flush_overlapping(&mut self, shadow: &std::sync::Arc<crate::shadow::Shadow>) {
        let Some(at) = self.index.remove(&(std::sync::Arc::as_ptr(shadow) as usize)) else {
            return;
        };
        let (shadow, from, to) = self.refreshes.swap_remove(at);
        if let Some(moved) = self.refreshes.get(at) {
            self.index.insert(std::sync::Arc::as_ptr(&moved.0) as usize, at);
        }
        let started = std::time::Instant::now();
        if !(crate::watch::light() && shadow.nothing_new(from, to - from)) {
            Self::update(&shadow, from, to);
        }
        SPLIT[6].fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }

    /// Before a step that writes only title memory `[dst, dst + len)` (and any
    /// physical-page aliases): flushes only pending fills, refreshes, and due
    /// textures overlapping the written range, and evicts only overlapping
    /// entries from `ahead` and `textures` instead of invalidating the entire
    /// submission's pre-refreshed state.
    fn title_written_range(&mut self, dst: usize, len: usize) {
        if len == 0 {
            return;
        }
        let affected = crate::watch::affected_ranges(dst, len);
        let hits = |from: usize, to: usize| affected.iter().any(|&(a, b)| a < to && from < b);
        if self.fills.iter().any(|&(_, src, flen)| hits(src, src.saturating_add(flen))) {
            self.fill();
        }
        if !self.due.is_empty() {
            let mut i = 0;
            while i < self.due.len() {
                let (at, tlen) = self.due[i].memory();
                if hits(at, at.saturating_add(tlen)) {
                    let staging = self.due.remove(i);
                    staging.refresh();
                } else {
                    i += 1;
                }
            }
        }
        if !self.refreshes.is_empty() {
            let overlapping: Vec<std::sync::Arc<crate::shadow::Shadow>> = self
                .refreshes
                .iter()
                .filter(|(_, from, to)| hits(*from, *to))
                .map(|(shadow, _, _)| shadow.clone())
                .collect();
            for shadow in &overlapping {
                self.flush_overlapping(shadow);
            }
        }
        self.ahead.retain(|_, &mut (from, to)| !hits(from, to));
        self.textures.retain(|_, &mut (from, to)| !hits(from, to));
    }

    /// Before the steps of `runs` ([`refresh_front`]), a new part of the
    /// submission beginning at each of `parts`.
    #[cfg_attr(not(test), allow(dead_code))]
    fn refresh_front(&mut self, runs: &[&HostList], parts: &[usize]) {
        let plan_began = std::time::Instant::now();
        let fronts = scan_fronts(runs, wide_textures());
        SPLIT[16].fetch_add(plan_began.elapsed().as_nanos() as u64, Ordering::Relaxed);
        self.refresh_front_from(&fronts, parts);
    }

    /// Finishes [`refresh_front`] from cached [`ListFront`]s (shared with the
    /// submission's `ask_once` pass so `list.deferred().copies` is never walked
    /// on the submitting thread).
    fn refresh_front_from(&mut self, fronts: &[std::sync::Arc<ListFront>], parts: &[usize]) {
        let plan_began = std::time::Instant::now();
        let planning = crate::timeline::span("refreshes in front: the spans");
        let mut due = Vec::new();
        for front in fronts {
            for staging in &front.textures {
                if self.texture_due_staging(staging) {
                    due.push(staging.clone());
                }
            }
        }
        let spans = join_fronts(fronts, parts);
        SPLIT[16].fetch_add(plan_began.elapsed().as_nanos() as u64, Ordering::Relaxed);
        self.refresh_spans(spans, due, planning);
    }

    /// The rest of [`Batch::refresh_front`]: `spans` brought up to date in
    /// front, and the textures `due`.
    fn refresh_spans(
        &mut self,
        spans: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
        due: Vec<std::sync::Arc<crate::texture::Staging>>,
        planning: crate::timeline::Span,
    ) {
        planning.end();
        self.front = true;
        for (shadow, from, to) in &spans {
            self.ahead.insert(std::sync::Arc::as_ptr(shadow) as usize, (*from, *to));
        }
        FLUSHES[0].fetch_add(1, Ordering::Relaxed);
        FLUSHES[1].fetch_add(spans.len() as u64, Ordering::Relaxed);
        let _flush = crate::timeline::span("refreshes of copies");
        let started = std::time::Instant::now();
        let before = [0, 2].map(|i| PREPARING[i].load(Ordering::Relaxed));
        // Filter out spans known to copy nothing BEFORE `ask_ahead` and
        // `wide_each` so clean buffers never inflate `GetWriteWatch` ranges,
        // thread dispatch counts, or cross-core atomic contention on `FLUSHES[2]`.
        const FEW: usize = 64;
        let mut spans = spans;
        let sift_began = std::time::Instant::now();
        if front_sift() && spans.len() > FEW {
            let _known = crate::timeline::span("refreshes in front: those known to copy nothing");
            spans = sift_refreshes(spans);
        } else {
            let _known = crate::timeline::span("refreshes in front: those known to copy nothing");
            let all = spans.len();
            let journal = crate::watch::journal_read();
            spans.retain(|(shadow, from, to)| !shadow.nothing_new_in(&journal, *from, *to - *from));
            let skipped = (all - spans.len()) as u64;
            if skipped != 0 {
                FLUSHES[2].fetch_add(skipped, Ordering::Relaxed);
            }
        }
        SPLIT[17].fetch_add(sift_began.elapsed().as_nanos() as u64, Ordering::Relaxed);
        if spans.is_empty() && due.is_empty() {
            let took = started.elapsed();
            PREPARING[0].fetch_add(took.as_micros() as u64, Ordering::Relaxed);
            SPLIT[6].fetch_add(took.as_nanos() as u64, Ordering::Relaxed);
            return;
        }
        let ahead = spans.len() > 1 && !crate::watch::once_kept();
        if ahead {
            let ranges: Vec<(usize, usize)> = spans.iter().filter(|r| r.0.asked_ahead()).map(|r| (r.1, r.2)).collect();
            if !ranges.is_empty() {
                crate::watch::ask_ahead(&ranges);
            }
        }
        FLUSHES[3].fetch_add(spans.len() as u64, Ordering::Relaxed);
        // Dispatch largest textures and buffer spans first at t=0 so no huge
        // 4K texture or 174 MiB GPU heap becomes a late straggler tail in `wide_each`.
        let mut due = due;
        if due.len() > 1 {
            due.sort_unstable_by(|a, b| b.memory().1.cmp(&a.memory().1));
        }
        if spans.len() > 1 {
            spans.sort_unstable_by(|a, b| (b.2 - b.1).cmp(&(a.2 - a.1)));
        }
        crate::shadow::wide_each(spans.len() + due.len(), move |i| {
            // The textures first: they are the longer pieces.
            let Some(i) = i.checked_sub(due.len()) else {
                due[i].refresh();
                return;
            };
            let (shadow, from, to) = &spans[i];
            Self::update(shadow, *from, *to);
        });
        if ahead {
            crate::watch::ask_ahead_done();
        }
        // The time counted is the time it took, not the threads' sum.
        let took = started.elapsed().as_micros() as u64;
        let summed = [0, 2].map(|i| PREPARING[i].load(Ordering::Relaxed)).iter().zip(before).map(|(now, was)| now.saturating_sub(was)).collect::<Vec<_>>();
        PREPARING[2].fetch_sub(summed[1], Ordering::Relaxed);
        PREPARING[0].fetch_sub(summed[0], Ordering::Relaxed);
        PREPARING[0].fetch_add(took, Ordering::Relaxed);
        SPLIT[6].fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }

    /// Before the steps of `runs` ([`ahead_of_writes`]); copies and fills
    /// that `taken` names are not done on the CPU.
    fn refresh_ahead(&mut self, runs: &[&HostList], taken: impl Fn(&HostList, usize) -> bool) {
        thread_local! {
            static KEPT_TOUCHES: std::cell::Cell<Vec<Touch>> = const { std::cell::Cell::new(Vec::new()) };
        }
        let mut copies: ByCopy<std::sync::Arc<crate::shadow::Shadow>> = ByCopy::default();
        let mut touches = KEPT_TOUCHES.take();
        touches.clear();
        'steps: for list in runs {
            for (i, step) in list.deferred().copies.iter().enumerate() {
                touches.push(match step {
                    Step::Refresh(shadow, at, len) => {
                        let key = std::sync::Arc::as_ptr(shadow) as usize;
                        copies.entry(key).or_insert_with(|| shadow.clone());
                        Touch::Refresh(key, *at, *at + *len)
                    }
                    Step::GpuWrite(shadow, ..) => Touch::Write(std::sync::Arc::as_ptr(shadow) as usize),
                    Step::Copy(..) if taken(list, i) => Touch::Nothing,
                    Step::Copy(..) | Step::Run(_) | Step::Placed(_) => break 'steps,
                    _ => Touch::Nothing,
                });
            }
        }
        let due: Vec<_> = written_spans(touches.drain(..))
            .into_iter()
            .filter_map(|(key, from, to)| Some((copies.get(&key)?.clone(), from, to)))
            .collect();
        KEPT_TOUCHES.set(touches);
        for (shadow, from, to) in &due {
            self.ahead.insert(std::sync::Arc::as_ptr(shadow) as usize, (*from, *to));
        }
        let began = std::time::Instant::now();
        let started = std::time::Instant::now();
        let before = PREPARING[0].load(Ordering::Relaxed);
        crate::shadow::wide_each(due.len(), move |i| {
            let (shadow, from, to) = &due[i];
            if !shadow.nothing_new(*from, *to - *from) {
                Self::update(shadow, *from, *to);
            }
        });
        // The time counted is the time it took, not the threads' sum.
        let summed = PREPARING[0].load(Ordering::Relaxed).saturating_sub(before);
        PREPARING[0].fetch_sub(summed.saturating_sub(started.elapsed().as_micros() as u64), Ordering::Relaxed);
        let ns = began.elapsed().as_nanos() as u64;
        SPLIT[6].fetch_add(ns, Ordering::Relaxed);
        SPLIT[9].fetch_add(ns, Ordering::Relaxed);
    }

    /// The fills noted are done.
    fn fill(&mut self) {
        // Below this many the threads cost more than they save.
        const FEW: usize = 32;
        const PART: usize = 16;
        if self.fills.is_empty() {
            return;
        }
        let started = std::time::Instant::now();
        if self.fills.len() < FEW {
            for (dst, src, len) in self.fills.drain(..) {
                copy_mapped(dst as *mut u8, src as *const u8, len, false);
            }
        } else {
            let fills = std::mem::take(&mut self.fills);
            crate::shadow::wide_each(fills.len().div_ceil(PART), move |i| {
                for &(dst, src, len) in fills.iter().skip(i * PART).take(PART) {
                    copy_mapped(dst as *mut u8, src as *const u8, len, false);
                }
            });
        }
        let took = started.elapsed();
        PREPARING[0].fetch_add(took.as_micros() as u64, Ordering::Relaxed);
        SPLIT[7].fetch_add(took.as_nanos() as u64, Ordering::Relaxed);
    }

    /// The textures due are brought up to date.
    fn refresh_textures(&mut self) {
        if self.due.len() < 2 || !wide_textures() {
            self.due.drain(..).for_each(|staging| staging.refresh());
            return;
        }
        let _textures = crate::timeline::span("textures brought up to date");
        // The time counted is the time it took, not the threads' sum.
        let started = std::time::Instant::now();
        let before = PREPARING[2].load(Ordering::Relaxed);
        let due = std::mem::take(&mut self.due);
        crate::shadow::wide_each(due.len(), move |i| due[i].refresh());
        let summed = PREPARING[2].load(Ordering::Relaxed).saturating_sub(before);
        PREPARING[2].fetch_sub(summed.saturating_sub(started.elapsed().as_micros() as u64), Ordering::Relaxed);
    }

    fn flush(&mut self) {
        self.refresh_textures();
        self.index.clear();
        if self.refreshes.is_empty() {
            return;
        }
        let (began, all) = (std::time::Instant::now(), self.refreshes.len());
        let _flush = crate::timeline::span("refreshes of copies");
        self.flush_all();
        SPLIT[6].fetch_add(began.elapsed().as_nanos() as u64, Ordering::Relaxed);
        FLUSHES[0].fetch_add(1, Ordering::Relaxed);
        FLUSHES[1].fetch_add(all as u64, Ordering::Relaxed);
    }

    fn flush_all(&mut self) {
        // Filter out copies known to copy nothing BEFORE `ask_ahead` and
        // `wide_each` so clean buffers never inflate `GetWriteWatch` ranges.
        const FEW: usize = 64;
        let light = crate::watch::light();
        if light {
            let started = std::time::Instant::now();
            if flush_sift() && self.refreshes.len() > FEW {
                self.refreshes = sift_refreshes(std::mem::take(&mut self.refreshes));
            } else {
                let all = self.refreshes.len();
                let journal = crate::watch::journal_read();
                self.refreshes.retain(|(shadow, from, to)| !shadow.nothing_new_in(&journal, *from, *to - *from));
                let skipped = (all - self.refreshes.len()) as u64;
                if skipped != 0 {
                    FLUSHES[2].fetch_add(skipped, Ordering::Relaxed);
                }
            }
            let elapsed = started.elapsed();
            PREPARING[0].fetch_add(elapsed.as_micros() as u64, Ordering::Relaxed);
            SPLIT[17].fetch_add(elapsed.as_nanos() as u64, Ordering::Relaxed);
            if self.refreshes.is_empty() {
                return;
            }
        }
        // One write-watch asking for the copies that lie close together,
        // not one per copy.
        let ahead = self.refreshes.len() > 1 && !crate::watch::once_kept();
        if ahead {
            let started = std::time::Instant::now();
            let ranges: Vec<(usize, usize)> = self
                .refreshes
                .iter()
                .filter(|r| r.0.asked_ahead())
                .map(|r| (r.1, r.2))
                .collect();
            if !ranges.is_empty() {
                crate::watch::ask_ahead(&ranges);
            }
            PREPARING[0].fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
        }
        if wide_refresh() && self.refreshes.len() >= 4 {
            // Each copy on its own, several at a time: a copy's refresh
            // writes that copy and reads title memory, nothing of another's.
            // The time counted is the time it took, not the threads' sum.
            let started = std::time::Instant::now();
            let before = PREPARING[0].load(Ordering::Relaxed);
            FLUSHES[3].fetch_add(self.refreshes.len() as u64, Ordering::Relaxed);
            if light {
                // A number to a free thread, not a job to each copy; largest spans
                // start first so big heap copies never create tail stragglers.
                let mut refreshes = std::mem::take(&mut self.refreshes);
                if refreshes.len() >= 8 {
                    refreshes.sort_unstable_by(|a, b| (b.2 - b.1).cmp(&(a.2 - a.1)));
                }
                crate::shadow::wide_each(refreshes.len(), move |i| {
                    let (shadow, from, to) = &refreshes[i];
                    Self::update(shadow, *from, *to);
                });
            } else {
                let jobs: Vec<Box<dyn FnOnce() + Send>> = self
                    .refreshes
                    .drain(..)
                    .map(|(shadow, from, to)| Box::new(move || Self::update(&shadow, from, to)) as Box<dyn FnOnce() + Send>)
                    .collect();
                crate::shadow::wide_run(jobs);
            }
            let summed = PREPARING[0].load(Ordering::Relaxed).saturating_sub(before);
            PREPARING[0].fetch_sub(summed.saturating_sub(started.elapsed().as_micros() as u64), Ordering::Relaxed);
        } else {
            for (shadow, from, to) in self.refreshes.drain(..) {
                Self::update(&shadow, from, to);
            }
        }
        if ahead {
            crate::watch::ask_ahead_done();
        }
    }
}

/// Copies title memory at submission. The ranges were checked against their
/// resources when recorded, but the title may since have unmapped pages of
/// them (tiled memory, page mappings), which read as zeros here; a title
/// destination (`title_dst`) that is not all mapped is left alone.
///
/// The source is read through the kernel (`ReadProcessMemory`), which
/// reports an unmapped page instead of faulting. Asking `VirtualQuery` first
/// cost about 2 ms per copy in the title's big pools (it walks the page
/// tables to the region's end), which made copies run at 100-200 MB/s.
pub(crate) fn copy_mapped(dst: *mut u8, src: *const u8, len: usize, title_dst: bool) {
    #[cfg(feature = "diagnostics")]
    match crate::copystat::mode() {
        1 => {
            // SAFETY: timing only: the caller vouches for the source.
            unsafe { std::ptr::copy(src, dst, len) };
            return;
        }
        2 => return,
        _ => {}
    }
    if len == 0 {
        return;
    }
    // A title destination that is not all mapped is left alone. Asking
    // Windows first (`VirtualQuery`) walks the page tables to the end of
    // the destination's region: in the title's big blocks that is
    // milliseconds a copy, and it was a seventh of the submitting thread's
    // time in gameplay (run 60: 71 of 500 looks). The kernel's copy below
    // says the same when it fails, so the question is only asked then.
    // `VICTORY_COPY_ASK=1` asks first, as before.
    static ASK: OnceLock<bool> = OnceLock::new();
    let ask_first = title_dst
        && *ASK.get_or_init(|| std::env::var_os("VICTORY_COPY_ASK").is_some_and(|v| v == "1"));
    if ask_first && !crate::texture::committed(dst, len) {
        return;
    }
    if title_dst {
        // The kernel writes the destination: it must not be guarded, and must
        // be a mapping of the host's (`VICTORY_SOFT_VIEWS`).
        crate::watch::materialize(dst as usize, len);
        crate::watch::writing(dst as usize, len);
    }
    // A copy out of a big block with unmapped holes between placed views fails
    // on the first hole in `read`, triggering a page fault and fallback. Where
    // `inplace` knows the mapped views inside the source span, read only those
    // runs and probe the gaps directly (`VICTORY_COPY_BY_VIEWS=0`: as before).
    static BY_VIEWS: OnceLock<bool> = OnceLock::new();
    if !title_dst
        && len >= 4096
        && *BY_VIEWS.get_or_init(|| std::env::var_os("VICTORY_COPY_BY_VIEWS").is_none_or(|v| v != "0"))
    {
        let start = src as usize;
        let runs = crate::inplace::shown_runs(start, len);
        if !runs.is_empty() && runs[0] != (start, len) {
            read_around(src, dst, len, &runs);
            return;
        }
    }
    #[cfg(feature = "diagnostics")]
    let moved = std::time::Instant::now();
    let since = crate::watch::changes();
    // (A title destination that is away only while the runtime changes a
    // mapping beside it is written when that is done.)
    let whole = read(src, dst, len) || title_dst && crate::watch::again_after_change(since, || read(src, dst, len));
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::MoveUs, moved.elapsed().as_micros() as u64);
    if whole {
        return;
    }
    // The copy failed: a source page is not there, or the destination is
    // not all mapped. Then the destination stays as it is (the kernel may
    // have written its first pages).
    if title_dst && !ask_first && !crate::texture::committed(dst, len) {
        crate::watch::lost("a copy of the title's", dst as usize, len);
        return;
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::Fallbacks, 1);
    #[cfg(feature = "diagnostics")]
    let sparse = std::time::Instant::now();
    if !title_dst && len >= 64 << 10 {
        read_sparse(src, dst, len);
    } else {
        read_pieces(src, dst, len);
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::SparseUs, sparse.elapsed().as_micros() as u64);
}

/// Reads each mapped view run in `runs` directly, falling back to `read_pieces`
/// if a mapping changed since the lookup; gaps between views are read via
/// [`read_sparse`] (holes read as zeros; memory of another kind beside the
/// views is still read).
fn read_around(src: *const u8, dst: *mut u8, len: usize, runs: &[(usize, usize)]) {
    let start = src as usize;
    let between = |from: usize, to: usize| {
        if from < to {
            read_sparse(from as *const u8, dst.wrapping_add(from - start), to - from);
        }
    };
    let mut done = start;
    for &(at, n) in runs {
        between(done, at);
        let to = dst.wrapping_add(at - start);
        if !read(at as *const u8, to, n) {
            read_pieces(at as *const u8, to, n);
        }
        done = at + n;
    }
    between(done, start + len);
}

/// After a failed bulk read into host memory, skip contiguous holes. Never
/// cache the query across copies: the title may remap the same address.
fn read_sparse(src: *const u8, dst: *mut u8, len: usize) {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_NOACCESS, VirtualQuery,
    };
    let mut offset = 0;
    while offset < len {
        let at = src.wrapping_add(offset);
        let to = dst.wrapping_add(offset);
        let remaining = len - offset;
        let mut plain = remaining;
        if let Some(soft) = crate::watch::soft() {
            let (from_pages, n) = (soft.read)(at as usize, to, remaining);
            if from_pages && n != 0 {
                offset += n;
                continue;
            }
            if n != 0 {
                plain = n;
            }
        }
        // SAFETY: the query inspects an address and fills a local structure.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        let size = unsafe { VirtualQuery(at.cast(), &mut info, size_of_val(&info)) };
        let n = (info.BaseAddress as usize).saturating_add(info.RegionSize)
            .saturating_sub(at as usize).min(plain);
        if size != size_of_val(&info) || n == 0 {
            read_pieces(at, to, plain);
            offset += plain;
            continue;
        }
        if info.State != MEM_COMMIT || info.Protect == PAGE_NOACCESS {
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::Unmapped, n as u64);
            // SAFETY: this path is only used with a writable host destination.
            unsafe { to.write_bytes(0, n) };
        } else if !read(at, to, n) {
            // A mapping may change between query and read.
            read_pieces(at, to, n);
        }
        offset += n;
    }
}

fn read_pieces(src: *const u8, dst: *mut u8, len: usize) {
    // Something is unmapped: page by page (64 KiB, then 4 KiB in a piece
    // that fails), zeros for what cannot be read.
    for_pieces(src as usize, len, 64 << 10, |at, n| {
        let to = dst.wrapping_add(at - src as usize);
        if !read(at as *const u8, to, n) {
            for_pieces(at, n, 4 << 10, |at, n| {
                let to = dst.wrapping_add(at - src as usize);
                if !read(at as *const u8, to, n) {
                    #[cfg(feature = "diagnostics")]
                    crate::copystat::add(crate::copystat::C::Unmapped, n as u64);
                    zero(to, n);
                }
            });
        }
    });
}

/// Zeros at `to`, in one 4 KiB page or two. It may be title memory (the
/// destination of a title's copy), which can go between the question whether
/// it is there and this.
fn zero(to: *mut u8, n: usize) {
    static ZEROS: [u8; 4096] = [0; 4096];
    if n <= ZEROS.len() && crate::safecopy::on() {
        // SAFETY: a destination that is not there fails the copy.
        if !unsafe { crate::safecopy::copy(to, ZEROS.as_ptr(), n) } {
            crate::watch::lost("zeros", to as usize, n);
        }
        return;
    }
    // SAFETY: inside the destination, which is mapped.
    unsafe { to.write_bytes(0, n) };
}

/// Reads title memory at `src` into `dst`; false if a page of it is not
/// readable.
pub(crate) fn read_into(src: *const u8, dst: &mut [u8]) -> bool {
    read(src, dst.as_mut_ptr(), dst.len())
}

/// Reads what is there of the `dst.len()` bytes of title memory at `src`,
/// zeros for the rest; returns how many bytes were there. Safe while the
/// runtime remaps title memory (the kernel, or a copy that takes the fault,
/// reads). What the runtime's record says is mapped is read in one go each,
/// and by pieces where that fails; memory it has no record of by pieces.
pub(crate) fn read_there(src: *const u8, dst: &mut [u8]) -> usize {
    dst.fill(0);
    let (start, len) = (src as usize, dst.len());
    let mut got = 0;
    let mut read_part = |at: usize, n: usize| {
        let piece = &mut dst[at - start..at - start + n];
        if read_into(at as *const u8, piece) {
            got += n;
            return;
        }
        // (What failed may have written its first pages.)
        piece.fill(0);
        for_pieces(at, n, 64 << 10, |from, n| {
            let piece = &mut dst[from - start..from - start + n];
            if read_into(from as *const u8, piece) {
                got += n;
                return;
            }
            piece.fill(0);
            for_pieces(from, n, 4 << 10, |from, n| {
                let piece = &mut dst[from - start..from - start + n];
                if read_into(from as *const u8, piece) {
                    got += n;
                } else {
                    piece.fill(0);
                }
            });
        });
    };
    let mut next = start;
    let runs = crate::inplace::shown_runs(start, len);
    for (at, n) in runs {
        // The view map only covers physical views. Ordinary committed
        // memory may occupy any gap, including before the first view.
        if at > next {
            read_part(next, at - next);
        }
        read_part(at, n);
        next = at + n;
    }
    if next - start < len {
        read_part(next, start + len - next);
    }
    got
}

/// Copies `len` bytes from `src` to `dst` unless a source page is not
/// readable.
fn read(src: *const u8, dst: *mut u8, len: usize) -> bool {
    if let Some(soft) = crate::watch::soft() {
        let mut done = 0;
        while done < len {
            let (at, to) = (src.wrapping_add(done), dst.wrapping_add(done));
            let (mut from_pages, mut n) = (soft.read)(at as usize, to, len - done);
            if !from_pages && n != 0 && !read_plain(at, to, n) {
                (from_pages, n) = (soft.read)(at as usize, to, len - done);
                if !from_pages {
                    return false;
                }
            }
            if n == 0 {
                return false;
            }
            done += n;
        }
        return true;
    }
    crate::watch::materialize(src as usize, len);
    read_plain(src, dst, len)
}

fn read_plain(src: *const u8, dst: *mut u8, len: usize) -> bool {
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    if crate::safecopy::on() {
        // SAFETY: the destination is mapped writable memory of `len` bytes;
        // a source page that is not there fails the copy.
        return unsafe { crate::safecopy::copy(dst, src, len) };
    }
    let mut done = 0;
    // SAFETY: the destination is mapped writable memory of `len` bytes; the
    // kernel checks the source.
    unsafe { ReadProcessMemory(GetCurrentProcess(), src.cast(), dst.cast(), len, &mut done) != 0 }
}

#[link(name = "ntdll", kind = "raw-dylib")]
unsafe extern "system" {
    /// The kernel's write into a process's memory, `(process, address,
    /// bytes, length, written out)`: an NTSTATUS, negative when a page of
    /// the range is not there or not writable. It changes no protection.
    fn NtWriteVirtualMemory(
        process: *mut std::ffi::c_void,
        base: *mut std::ffi::c_void,
        buffer: *const std::ffi::c_void,
        size: usize,
        written: *mut usize,
    ) -> i32;
}

/// Whether title memory is written with the kernel's own call
/// (`NtWriteVirtualMemory`) and not `WriteProcessMemory`, which first asks
/// what the pages are (as `VirtualQuery` does: about 2 ms a call in the
/// title's big pools, see [`copy_mapped`]): putting back what shaders wrote
/// cost 1.2-1.9 s a frame for 430-800 pieces, 2 ms each whatever their size
/// (run 24). On by default; `VICTORY_DIRECT_WRITES=0` writes as before.
fn direct_writes() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_DIRECT_WRITES").is_none_or(|v| v != "0"))
}

/// Copies host memory into title memory after a submission (what shaders
/// wrote), leaving pages that are not mapped alone.
pub(crate) fn write_mapped(dst: *mut u8, src: *const u8, len: usize) {
    use windows_sys::Win32::System::Diagnostics::Debug::WriteProcessMemory;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    crate::watch::materialize(dst as usize, len);
    let direct = direct_writes();
    let since = crate::watch::changes();
    let write = |at: usize, n: usize| {
        let from = src.wrapping_add(at - dst as usize);
        if crate::safecopy::on() {
            // SAFETY: the source is ours; a destination page that is not
            // there, or not writable, fails the copy.
            return unsafe { crate::safecopy::copy(at as *mut u8, from, n) };
        }
        let mut done = 0;
        if direct {
            // SAFETY: as below; the kernel checks the destination and
            // writes nothing it cannot (the caller opened its guards:
            // `crate::watch::writing`).
            return unsafe {
                NtWriteVirtualMemory(GetCurrentProcess(), at as _, from.cast(), n, &mut done) >= 0
            };
        }
        // SAFETY: the source is our mapped host copy; the kernel checks the
        // destination.
        unsafe { WriteProcessMemory(GetCurrentProcess(), at as _, from.cast(), n, &mut done) != 0 }
    };
    if len == 0 || write(dst as usize, len) {
        return;
    }
    for_pieces(dst as usize, len, 64 << 10, |at, n| {
        if !write(at, n) {
            for_pieces(at, n, 4 << 10, |at, n| {
                if write(at, n) {
                    return;
                }
                // The kernel's write (`VICTORY_SAFE_COPY=0`) fails where a
                // refresh guarded the block again since the caller opened
                // it; and any where the runtime was changing a mapping.
                crate::watch::writing(at, n);
                if !write(at, n) && !crate::watch::again_after_change(since, || write(at, n)) {
                    crate::watch::lost("a host copy's bytes", at, n);
                }
            });
        }
    });
}

/// Calls `f` with the pieces of `[start, start + len)` cut at multiples of
/// `step`.
fn for_pieces(start: usize, len: usize, step: usize, mut f: impl FnMut(usize, usize)) {
    let end = start + len;
    let mut at = start;
    while at < end {
        let next = ((at / step + 1) * step).min(end);
        f(at, next - at);
        at = next;
    }
}

impl Host {
    /// The queue everything of ours runs on, for a call that must go to it
    /// in order with the lists (`crate::tiles`: a texture's levels are
    /// given memory ahead of the list that uploads them).
    pub(crate) fn queue(&self) -> &ID3D12CommandQueue {
        &self.queue
    }

    pub(crate) fn texture_readback_buffer(&'static self, size: u64) -> Option<TextureReadback> {
        self.texture_readbacks.take(size, texture_readback_idle_limit(), |bytes| {
            self.read_back_buffer(bytes)
        })
    }

    /// The synchronous wait paths can warn and proceed when setting the
    /// event fails. A pooled buffer cannot be retired on an unverified wait.
    /// The relay already selects flights by their completed fence value.
    fn verify_texture_readback_fence(&self, submitted: u64) {
        if texture_readback_idle_limit() != 0 {
            // SAFETY: a plain query. MAX is D3D12's device-removed sentinel.
            let completed = unsafe { self.fence.GetCompletedValue() };
            if completed < submitted || completed == u64::MAX {
                fail(format_args!(
                    "texture readback pool cannot retire before fence {submitted} (completed {completed})"
                ));
            }
        }
    }

    /// A buffer of `size` bytes the card writes and we read (a read back),
    /// in the state copies into it need.
    pub(crate) fn read_back_buffer(&self, size: u64) -> Option<ID3D12Resource> {
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_READBACK,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(1),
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
        let mut buffer: Option<ID3D12Resource> = None;
        let create = |buffer: &mut Option<ID3D12Resource>| {
            // SAFETY: plain creation of a read-back buffer.
            unsafe {
                self.device.CreateCommittedResource(
                    &heap,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    buffer,
                )
            }
        };
        let mut made = create(&mut buffer);
        if made.is_err() && crate::fetchmem::on() {
            // A small buffer must not cost the title its life: one more try
            // after a moment, while the card retires what it holds; the caller
            // goes on without a read-back.
            std::thread::sleep(std::time::Duration::from_millis(5));
            buffer = None;
            made = create(&mut buffer);
        }
        match made {
            Ok(()) => buffer,
            Err(e) => {
                tracing::warn!(error = %e, size, "no read-back buffer");
                None
            }
        }
    }

    /// A shared buffer of at least `total` bytes for fetching differing pieces
    /// of copies in the card's memory (`VICTORY_FETCH_MEM` caps rounding under
    /// pressure and retries once after 5 ms before letting the caller skip via
    /// [`crate::fetchmem::skipped`]).
    fn fetch_buffer(&self, total: u64) -> Option<(ID3D12Resource, usize, u64)> {
        crate::fetchmem::buffer(
            total,
            crate::residency::pressured(),
            |size| self.shared_buffer(size),
            || std::thread::sleep(std::time::Duration::from_millis(5)),
        )
        .map(|((buffer, data), size)| (buffer, data as usize, size))
    }

    /// A buffer in the upload heap, mapped for writing.
    pub(crate) fn upload_buffer(&self, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
        MADE[0].fetch_add(1, Ordering::Relaxed);
        MADE[1].fetch_add(size, Ordering::Relaxed);
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_UPLOAD,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(1),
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
        let mut buffer: Option<ID3D12Resource> = None;
        let mut data = std::ptr::null_mut();
        // SAFETY: plain creation and mapping of an upload buffer.
        let made = unsafe {
            self.device
                .CreateCommittedResource(
                    &heap,
                    not_resident(),
                    &desc,
                    D3D12_RESOURCE_STATE_GENERIC_READ,
                    None,
                    &mut buffer,
                )
                .and_then(|()| {
                    let b = buffer.as_ref().ok_or_else(windows::core::Error::empty)?;
                    resident(&self.device, b)?;
                    b.Map(0, None, Some(&mut data))
                })
        };
        #[cfg(feature = "diagnostics")]
        if made.is_ok()
            && let Some(b) = &buffer
        {
            crate::book::made(b, || "an upload buffer".into());
        }
        match made {
            Ok(()) => Some((buffer?, data.cast())),
            Err(e) => {
                crate::residency::allocation_error(&e);
                tracing::warn!(error = %e, size, "no upload buffer");
                None
            }
        }
    }

    /// A CPU write-back (`L0`) buffer mapped for CPU writing and GPU reading
    /// (`D3D12_HEAP_TYPE_CUSTOM`, initial state `COMMON`, implicitly promoted
    /// on first GPU use and decayed back to `COMMON` after submission). Lets
    /// hot small upload fills hit L3 cache instead of bypassing it through WC.
    pub(crate) fn writeback_upload_buffer(&self, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
        MADE[0].fetch_add(1, Ordering::Relaxed);
        MADE[1].fetch_add(size, Ordering::Relaxed);
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_CUSTOM,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
            MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(1),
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
        let mut buffer: Option<ID3D12Resource> = None;
        let mut data = std::ptr::null_mut();
        // SAFETY: plain creation and mapping of a CPU write-back L0 buffer.
        let made = unsafe {
            self.device
                .CreateCommittedResource(
                    &heap,
                    not_resident(),
                    &desc,
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut buffer,
                )
                .and_then(|()| {
                    let b = buffer.as_ref().ok_or_else(windows::core::Error::empty)?;
                    resident(&self.device, b)?;
                    b.Map(0, None, Some(&mut data))
                })
        };
        #[cfg(feature = "diagnostics")]
        if made.is_ok()
            && let Some(b) = &buffer
        {
            crate::book::made(b, || "a write-back upload buffer".into());
        }
        match made {
            Ok(()) => Some((buffer?, data.cast())),
            Err(e) => {
                crate::residency::allocation_error(&e);
                tracing::warn!(error = %e, size, "no write-back upload buffer");
                None
            }
        }
    }
}

/// The swap chain formats a presented texture can be copied into: its own
/// family's.
pub(crate) fn swap_format(format: DXGI_FORMAT) -> Option<DXGI_FORMAT> {
    Some(match format.0 {
        27..=32 => DXGI_FORMAT_R8G8B8A8_UNORM,
        87 | 90 | 91 => DXGI_FORMAT_B8G8R8A8_UNORM,
        23..=25 => DXGI_FORMAT_R10G10B10A2_UNORM,
        9..=14 => DXGI_FORMAT_R16G16B16A16_FLOAT,
        _ => return None,
    })
}

/// Swap chain format for `present_planes`: preserves `R10G10B10A2_UNORM` when
/// HDR10 is active on a 10-bit base plane (even when compositing an SDR UI
/// plane or black bars), while keeping SDR paths unchanged.
fn present_swap_format(
    desc_format: DXGI_FORMAT,
    composite: bool,
    exposure_only: bool,
    hdr_display: bool,
) -> Option<DXGI_FORMAT> {
    let base_swap = swap_format(desc_format);
    if hdr_display && base_swap == Some(DXGI_FORMAT_R10G10B10A2_UNORM) {
        return Some(DXGI_FORMAT_R10G10B10A2_UNORM);
    }
    if composite && !exposure_only {
        Some(DXGI_FORMAT_R8G8B8A8_UNORM)
    } else {
        base_swap
    }
}

fn parse_swap_buffers(raw: Option<&str>) -> u32 {
    raw.and_then(|v| v.trim().parse::<u32>().ok())
        .map_or(3, |n| n.clamp(2, 4))
}

/// Swap-chain back-buffer count (`VICTORY_SWAP_BUFFERS=2..=4`, default `3`;
/// kept at `>= 3` when Streamline frame generation proxies the swap chain).
fn swap_buffers(streamline_fg: bool) -> u32 {
    static ASKED: OnceLock<u32> = OnceLock::new();
    let asked = *ASKED.get_or_init(|| {
        let raw = std::env::var("VICTORY_SWAP_BUFFERS").ok();
        let count = parse_swap_buffers(raw.as_deref());
        if raw.is_some() {
            tracing::info!(
                buffers = count,
                "swap chain: back-buffer count (VICTORY_SWAP_BUFFERS)"
            );
        }
        count
    });
    if streamline_fg { asked.max(3) } else { asked }
}

struct Presenter {
    swap_chain: IDXGISwapChain3,
    /// Back-buffer count configured for this swap chain (`2..=4`).
    buffer_count: u32,
    /// Cached back-buffer handles; cleared before `ResizeBuffers`.
    buffers: Vec<ID3D12Resource>,
    /// Whether the swap chain was created with `DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING`
    /// (must be passed unchanged to `ResizeBuffers`).
    allow_tearing: bool,
    /// Whether `Present` still passes `DXGI_PRESENT_ALLOW_TEARING` (cleared if refused).
    presents_tearing: bool,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    copy: HostList,
    /// With presents sent ahead ([`late_free_present`]): a list for each
    /// present in the air, and the submission it last flew as (it is used
    /// again once that one has finished).
    ahead: Vec<(HostList, u64)>,
    hwnd: HWND,
    meter: Meter,
    composer: Option<crate::compose::Composer>,
    #[cfg(feature = "diagnostics")]
    panel: panel::Panel,
}

/// A copy counter pair (microseconds and bytes) tracked per frame for
/// `VICTORY_HITCH_MS` warnings (#315). The once-a-second report drains
/// `PREPARING`/`COPY_BACK` after a present; work between the frame sample and
/// the drain carries into the next frame.
///
/// Ported from VODKA (`larp-gpu/src/host.rs`, GPL-3.0-or-later).
#[derive(Default)]
struct HitchCopies {
    last: [u64; 2],
    carry: [u64; 2],
}

impl HitchCopies {
    fn sample(&mut self, now: [u64; 2]) -> [u64; 2] {
        let last = std::mem::replace(&mut self.last, now);
        let carry = std::mem::take(&mut self.carry);
        std::array::from_fn(|i| carry[i] + now[i].saturating_sub(last[i]))
    }

    fn drained(&mut self, total: [u64; 2]) {
        self.carry = self.sample(total);
        self.last = [0; 2];
    }
}

/// The frame rate, shown in the window's caption every second and logged
/// every few seconds.
struct Meter {
    since: std::time::Instant,
    presented: Option<std::time::Instant>,
    frames: u32,
    #[cfg(feature = "diagnostics")]
    copy_stats_frames: u64,
    drawn: u64,
    logged: std::time::Instant,
    prep_copies: HitchCopies,
    back_copies: HitchCopies,
    /// The caption the window had, once read.
    caption: Option<Vec<u16>>,
}

impl Meter {
    fn new() -> Self {
        let now = std::time::Instant::now();
        Meter {
            since: now,
            presented: None,
            frames: 0,
            #[cfg(feature = "diagnostics")]
            copy_stats_frames: 0,
            drawn: crate::draw::drawn(),
            logged: now,
            prep_copies: HitchCopies::default(),
            back_copies: HitchCopies::default(),
            caption: None,
        }
    }

    /// Whether the next frame counted makes the frame-rate line.
    #[cfg(feature = "diagnostics")]
    fn line_due(&self) -> bool {
        self.since.elapsed() >= std::time::Duration::from_secs(1)
    }

    /// Counts a presented frame.
    fn frame(&mut self, hwnd: HWND) {
        crate::overlay::perf::frame();
        let now = std::time::Instant::now();
        let h_us = HITCH_US.each_ref().map(|c| c.swap(0, Ordering::Relaxed));
        let drawn_now = crate::draw::drawn();
        let frame_draws = drawn_now.saturating_sub(HITCH_DRAWN_PREV.swap(drawn_now, Ordering::Relaxed));
        let thresh = hitch_threshold_us();
        let [copies, back] = if thresh != 0 {
            [
                self.prep_copies.sample([
                    PREPARING[0].load(Ordering::Relaxed),
                    PREPARING[1].load(Ordering::Relaxed),
                ]),
                self.back_copies.sample([
                    COPY_BACK[0].load(Ordering::Relaxed),
                    COPY_BACK[1].load(Ordering::Relaxed),
                ]),
            ]
        } else {
            [[0; 2]; 2]
        };
        if let Some(before) = self.presented.replace(now) {
            let dt_us = (now - before).as_micros().min(u128::from(u32::MAX)) as u32;
            if thresh > 0 && u64::from(dt_us) >= thresh && !crate::pipeline::hold_present() {
                // Samples overlap across workers and nested waits; they cannot be summed.
                tracing::warn!(
                    dt_ms = format_args!("{:.1}", f64::from(dt_us) / 1e3),
                    present_ms = format_args!("{:.1}", h_us[HITCH_PRESENT] as f64 / 1e3),
                    dlssfg_ms = format_args!("{:.1}", h_us[HITCH_DLSSFG] as f64 / 1e3),
                    prep_ms = format_args!("{:.1}", h_us[HITCH_PREP] as f64 / 1e3),
                    pre_prep_ms = format_args!("{:.1}", h_us[HITCH_PRE_PREP] as f64 / 1e3),
                    gpu_wait_ms = format_args!("{:.1}", h_us[HITCH_GPU_WAIT] as f64 / 1e3),
                    thin_wait_ms = format_args!("{:.1}", h_us[HITCH_THIN_WAIT] as f64 / 1e3),
                    reflex_ms = format_args!("{:.1}", h_us[HITCH_REFLEX] as f64 / 1e3),
                    frame_wait_ms = format_args!("{:.1}", h_us[HITCH_FRAME_WAIT] as f64 / 1e3),
                    heapfeed_ms = format_args!("{:.1}", h_us[HITCH_HEAPFEED] as f64 / 1e3),
                    pso_wait_ms = format_args!("{:.1}", h_us[HITCH_PSO_WAIT] as f64 / 1e3),
                    copies_ms = format_args!("{:.1}", copies[0] as f64 / 1e3),
                    copies_mb = format_args!("{:.2}", copies[1] as f64 / 1e6),
                    copyback_ms = format_args!("{:.1}", back[0] as f64 / 1e3),
                    copyback_mb = format_args!("{:.2}", back[1] as f64 / 1e6),
                    draws = frame_draws,
                    making = crate::pipeline::making(),
                    "hitch: frame interval exceeded threshold"
                );
            }
        }
        #[cfg(feature = "diagnostics")]
        tracing::debug!(target: "victory_gpu::frame", token = crate::frame::current(), "present");
        #[cfg(feature = "diagnostics")]
        crate::copystat::presented();
        self.frames += 1;
        #[cfg(feature = "diagnostics")]
        {
            self.copy_stats_frames += 1;
        }
        let elapsed = self.since.elapsed();
        if elapsed < std::time::Duration::from_secs(1) {
            return;
        }
        let drawn = crate::draw::drawn();
        let frames = f64::from(self.frames);
        let fps = frames / elapsed.as_secs_f64();
        let ms = elapsed.as_secs_f64() * 1000.0 / frames;
        let draws = (drawn - self.drawn) as f64 / frames;
        (self.since, self.frames, self.drawn) = (std::time::Instant::now(), 0, drawn);
        // Of a frame, ms preparing submissions and ms waiting for the GPU.
        let [cpu, gpu] = [0, 1].map(|i| {
            SUBMISSION_US[i].swap(0, Ordering::Relaxed) as f64 / 1000.0 / frames
        });
        let prep_raw = [0, 1, 2, 3].map(|i| PREPARING[i].swap(0, Ordering::Relaxed));
        let back_raw = [0, 1].map(|i| COPY_BACK[i].swap(0, Ordering::Relaxed));
        if thresh != 0 {
            self.prep_copies.drained([prep_raw[0], prep_raw[1]]);
            self.back_copies.drained(back_raw);
        }
        let [copy_ms, copy_mb, texture_ms, texture_mb] = [0, 1, 2, 3].map(|i| {
            let scale = if i % 2 == 0 { 1e3 } else { 1e6 };
            prep_raw[i] as f64 / scale / frames
        });
        let [back_ms, back_mb] = [0, 1].map(|i| {
            back_raw[i] as f64 / [1e3, 1e6][i] / frames
        });
        let dropped = crate::draw::take_dropped() as f64 / frames;
        let indirect = crate::list::take_indirect() as f64 / frames;
        let left_out = crate::pipeline::take_left_out() as f64 / frames;
        let mesh_largest = MESH_GROUPS[0].swap(0, Ordering::Relaxed);
        let mesh_groups = MESH_GROUPS[1].swap(0, Ordering::Relaxed) as f64 / frames;
        let refused = BUDGET_NOTES[0].swap(0, Ordering::Relaxed) as f64 / frames;
        let biggest = BUDGET_NOTES[1].swap(0, Ordering::Relaxed);
        tracing::info!(
            "indirect mesh dispatches: the largest group count asked for {mesh_largest} (run: at most 65535), {mesh_groups:.0} groups asked per frame; {refused:.2} indirect records a frame ran empty for want of their list's budget (2^27), the largest cost of one {biggest} (0: under 2^22)"
        );
        crate::indirect::merge::line(frames);
        upq::line(frames);
        crate::shadow::exact_line(frames);
        crate::descriptor::sync_line(frames);
        late_line(frames);
        if skip_untouched_lists() {
            let skipped = SKIPPED_UNTOUCHED.swap(0, Ordering::Relaxed) as f64 / frames;
            tracing::info!(
                "empty title lists left out of submissions per frame (VICTORY_SKIP_UNTOUCHED_LISTS=1): {skipped:.1}"
            );
        }
        crate::queue::behind_line(frames);
        crate::fence::line(frames);
        crate::streamline::line(frames);
        if crate::query::occlusion::enabled() {
            crate::query::occlusion::line();
        }
        let gpu_busy = card_clock_line(frames, ms);
        crate::overlay::perf::second(gpu_busy, copy_mb);
        crate::sessionwatch::second(elapsed.as_secs_f64(), fps, gpu, draws);
        crate::placedrt::second();
        crate::cardmeter::line(frames);
        {
            let [sent, worked, ring_wait, line_wait] = [0, 1, 2, 3].map(|i| {
                SEND_STATS[i].swap(0, Ordering::Relaxed) as f64 / [1.0, 1e3, 1e3, 1e3][i] / frames
            });
            if sent > 0.0 || split_send() {
                tracing::info!(
                    "the thread that sends prepared submissions, per frame (VICTORY_SPLIT_SEND): {sent:.1} sent, \
                     it worked {worked:.1} ms ({ring_wait:.1} ms waiting for compare ring room), \
                     the preparing lane waited {line_wait:.1} ms for it"
                );
            }
        }
        #[cfg(feature = "diagnostics")]
        spans::line(frames);
        crate::shadow::back_line(frames);
        split_line(frames);
        {
            let [passes, pieces, compares, original_compares, original_pieces, compare_pieces] =
                [0, 1, 2, 3, 4, 5].map(|i| CARD_PASSES[i].swap(0, Ordering::Relaxed) as f64 / frames);
            let gpu_ro_left = crate::shadow::GPU_RO_LEFT.swap(0, Ordering::Relaxed) as f64 / 1e6 / frames;
            let wc_left = crate::shadow::WC_LEFT.swap(0, Ordering::Relaxed) as f64 / 1e6 / frames;
            if passes + compares + gpu_ro_left + wc_left > 0.0 {
                tracing::info!(
                    "our passes over copies in the card's memory per frame: {passes:.0} hash passes over {pieces:.0} pieces after \
                     ranges were sent up (VICTORY_CARD_REHASH_RUNS=1 joins them: now {}), {compares:.0} compare passes \
                     over {compare_pieces:.0} pieces (before coalescing: {original_compares:.0} passes over {original_pieces:.0} pieces); \
                     {gpu_ro_left:.1} MB GPU-RO clipped (VICTORY_GPU_RO_SKIP), {wc_left:.1} MB WC left on card (VICTORY_WC_NO_BACK)",
                    if rehash_runs() { "on" } else { "off" }
                );
            }
        }
        {
            let [own, asking, still, all] =
                [0, 1, 2, 3].map(|i| crate::texture::REFRESH_WAITS[i].swap(0, Ordering::Relaxed) as f64 / 1000.0 / frames);
            if all >= 1.0 {
                tracing::info!(
                    "texture refreshes per frame, all threads: {all:.1} ms, of them {own:.1} ms waiting for a texture another thread \
                     is refreshing, {asking:.1} ms asking the write watch and the guards, {still:.1} ms waiting for title memory to \
                     hold still (the runtime remapping it); the rest is reading, hashing and detiling"
                );
            }
            let [through, left, filled, short] =
                [0, 1, 2, 3].map(|i| crate::texture::UNLOCKED[i].swap(0, Ordering::Relaxed) as f64 / frames);
            if through + left + filled > 0.0 {
                tracing::info!(
                    "texture refreshes that did not wait for title memory to hold still, per frame (VICTORY_TEXTURE_NO_WAIT=1): \
                     {through:.1} read through the kernel, {left:.1} left for the next refresh (a page was not there), \
                     {filled:.1} first fillings from the pages there (VICTORY_TEXTURE_FILL=0: left empty), {short:.1} of them \
                     with less than was mapped (looked at again)"
                );
            }
        }
        {
            let [copies, joined] = [0, 1].map(|i| COPIES_JOINED[i].swap(0, Ordering::Relaxed) as f64 / frames);
            if copies > 0.0 {
                tracing::info!(
                    "title buffer copies recorded per frame: {copies:.0}, of them {joined:.0} continue the one before \
                     (VICTORY_JOIN_COPIES=1 makes those one copy with it: now {})",
                    if join_copies() { "on" } else { "off" }
                );
            }
        }
        // Passes over the heap's buffer views for shaders that pick them by index.
        let picked = crate::draw::HEAP_BUFFER_PASSES.swap(0, Ordering::Relaxed) as f64 / frames;
        let picked_ms =
            crate::draw::HEAP_BUFFER_MICROS.swap(0, Ordering::Relaxed) as f64 / 1e3 / frames;
        // Copies between depth textures and their colour twins, each way.
        let [twin_to_depth, twin_to_colour] =
            [2, 3].map(|i| crate::resource::TWINS[i].swap(0, Ordering::Relaxed) as f64 / frames);
        // Depth planes drawn from their twins.
        let planes = crate::resource::PLANES[0].swap(0, Ordering::Relaxed) as f64 / frames;
        // Copies in the card's memory (`crate::shadow::cards`).
        let card = crate::shadow::card_stats();
        #[cfg(feature = "diagnostics")]
        let slow = crate::watch::slow_asks();
        // Over the same frames as the counts above.
        #[cfg(feature = "diagnostics")]
        let drops = crate::pipeline::take_drops();
        if self.logged.elapsed() >= std::time::Duration::from_secs(5) {
            self.logged = std::time::Instant::now();
            tracing::info!(
                "placed texture views: {} writes of another view of the texture a slot showed (it kept the old view until the new was made)",
                crate::descriptor::host::KEPT_VIEWS.load(Ordering::Relaxed)
            );
            crate::tiles::status();
            {
                let [queued, due, away, partly, oldest] =
                    [0, 1, 2, 3, 4].map(|i| crate::draw::HEAP_TEXTURES_QUEUE[i].load(Ordering::Relaxed));
                let [same, parts, tails] =
                    [0, 1, 2].map(|i| crate::draw::HEAP_TEXTURES_PARTLY[i].load(Ordering::Relaxed));
                tracing::info!(
                    "textures picked by index, the queue: {queued} slots, {due} of them due (the oldest written {oldest} frames ago), \
                     {away} waiting for their memory, {partly} uploaded in part; since the start: {} slots found uploaded already by \
                     the draws that read them through tables, {} writes of tables' slots (due some frames later), {} slots taken out \
                     as read through a table, {parts} uploads of textures not all mapped ({tails} of them without their first page), \
                     {same} looks that found no more mapped; {} slots made stale by a newer view of other memory there, \
                     {} ranges of memory mapped, unmapped or written under texture views ({} dropped), {} slots made due by them, \
                     {} made slots found unmapped and made null",
                    crate::draw::HEAP_TEXTURES_TABLED.load(Ordering::Relaxed),
                    crate::descriptor::host::TABLED_WRITES[0].load(Ordering::Relaxed),
                    crate::descriptor::host::TABLED_WRITES[1].load(Ordering::Relaxed),
                    crate::descriptor::host::STALE[0].load(Ordering::Relaxed),
                    crate::descriptor::host::STALE[1].load(Ordering::Relaxed),
                    crate::descriptor::host::STALE[2].load(Ordering::Relaxed),
                    crate::descriptor::host::STALE[3].load(Ordering::Relaxed),
                    crate::descriptor::host::STALE[4].load(Ordering::Relaxed)
                );
            }
            if crate::resource::held_only() {
                let [copies, bytes, grown, whole] = [0, 1, 2, 3].map(|i| crate::resource::HELD[i].load(Ordering::Relaxed));
                let [flipped, missed] = [0, 1].map(|i| crate::descriptor::host::FLIPPED[i].load(Ordering::Relaxed));
                tracing::info!(
                    "textures from the first level viewed (VICTORY_HELD_LEVELS=0: whole), since the start: {copies} host copies of the \
                     levels viewed alone ({} MB on the card, {} MB of title memory whole), {grown} replaced by one with more levels, \
                     {flipped} slots made from their new view after its upload had run ({missed} written again first); {} uploads left \
                     out as the host copy held those bytes (VICTORY_TEXTURE_SAME=0: made); {} MB of texture blocks free; \
                     {} looks for textures to let go, {:.2} ms each, the longest {:.1}",
                    bytes >> 20,
                    whole >> 20,
                    crate::draw::HEAP_TEXTURES_SAME.load(Ordering::Relaxed),
                    crate::pool::texture_room() >> 20,
                    crate::resource::SWEPT_US[0].load(Ordering::Relaxed),
                    crate::resource::SWEPT_US[1].load(Ordering::Relaxed) as f64
                        / 1e3
                        / crate::resource::SWEPT_US[0].load(Ordering::Relaxed).max(1) as f64,
                    crate::resource::SWEPT_US[2].load(Ordering::Relaxed) as f64 / 1e3
                );
            }
            {
                let mode = crate::watch::page_writes();
                let [writes, bytes, guarded, plain] = [0, 1, 2, 3].map(|i| crate::watch::WRITTEN[i].load(Ordering::Relaxed));
                let [kept, dropped, slots, uploaded] =
                    [0, 1, 2, 3].map(|i| crate::descriptor::host::PAGE_WRITES[i].load(Ordering::Relaxed));
                tracing::info!(
                    "writes behind the guards, since the start: {writes} DirectStorage writes into physical pages at addresses the                      title had mapped ({} MB); {guarded} guarded 64 KiB blocks of host copies lay under them ({}); {plain} reads to                      plain addresses finished ({}); {kept} ranges under texture views kept for the texture pass ({dropped} dropped);                      {slots} slots of placed textures held their bytes, {uploaded} of them uploaded before the write ({})                      (VICTORY_PAGE_WRITES: unset or guards opens the guarded blocks, 0 counts only, 1, slots, all)",
                    bytes >> 20,
                    if mode & 1 != 0 { "opened, taken again" } else { "left as they were" },
                    if mode & 4 != 0 { "told as well" } else { "counted only" },
                    if mode & 2 != 0 { "made due again" } else { "left as they were" }
                );
            }
            #[cfg(feature = "diagnostics")]
            tracing::info!(
                "write-watch askings of a millisecond or more: {:.1} a frame, {:.1} ms a frame; the longest asking {:.1} ms",
                slow[0] as f64 / frames,
                slow[1] as f64 / 1e3 / frames,
                slow[2] as f64 / 1e3
            );
            if crate::shadow::cards() {
                let per_frame = |i: usize| card[i] as f64 / frames;
                tracing::info!(
                    "host copies in the card's memory: {} copies {} MB, their bytes from before {} MB; per frame: \
                     {:.1} MB sent up in {:.0} ranges, {:.0} pieces compared on the card, {:.0} of them fetched \
                     ({:.1} MB) with {:.1} more waits for the card ({:.1} ms)",
                    card[7],
                    card[8] >> 20,
                    card[9] >> 20,
                    per_frame(0) / 1e6,
                    per_frame(1),
                    per_frame(2),
                    per_frame(3),
                    per_frame(4) / 1e6,
                    per_frame(5),
                    per_frame(6) / 1e3
                );
            }
            tracing::info!(
                "{fps:.1} fps, {ms:.1} ms/frame ({cpu:.1} preparing: copies {copy_ms:.1} ms \
                 {copy_mb:.1} MB, textures {texture_ms:.1} ms {texture_mb:.1} MB; {gpu:.1} on the \
                 GPU; {back_ms:.1} copying back {back_mb:.1} MB), {draws:.0} draws/frame, \
                 dropped {dropped:.0} without a host pipeline ({making} being made, {left_out:.1} \
                 left out while held) and {indirect:.0} indirect; heap buffers {picked:.1} passes \
                 {picked_ms:.1} ms; texture slots written so far: {placed} placed, {objects} of \
                 objects; textures picked by index: {picked_textures} uploaded so far ({picked_mb} MB), \
                 {picked_waiting} waiting, {picked_away} passed over unmapped; depth textures with \
                 unordered access: {du0} made, bound as depth {du1}x, cleared as depth {du2}x, \
                 unordered views refused {du3}x; buffer views left null as the host would refuse them: {refused}",
                picked_textures = crate::draw::HEAP_TEXTURES.load(Ordering::Relaxed),
                picked_mb = crate::draw::HEAP_TEXTURE_BYTES.load(Ordering::Relaxed) >> 20,
                picked_waiting = crate::draw::HEAP_TEXTURES_WAITING.load(Ordering::Relaxed),
                picked_away = crate::draw::HEAP_TEXTURES_AWAY.load(Ordering::Relaxed),
                du0 = crate::resource::DEPTH_UNORDERED[0].load(Ordering::Relaxed),
                du1 = crate::resource::DEPTH_UNORDERED[1].load(Ordering::Relaxed),
                du2 = crate::resource::DEPTH_UNORDERED[2].load(Ordering::Relaxed),
                du3 = crate::resource::DEPTH_UNORDERED[3].load(Ordering::Relaxed),
                refused = format!(
                    "{} ({} copies made of views off their buffer's elements); depth twins: {} alive, {} depth textures left without one; twin copies per frame: {twin_to_depth:.1} into depth textures, {twin_to_colour:.1} into twins; depth planes: {planes:.1} drawn from their twins per frame, {} times not given back to a twin, {} times used before the pass",
                    crate::descriptor::host::REFUSED_VIEWS.load(Ordering::Relaxed),
                    crate::shadow::OWN_MADE.load(Ordering::Relaxed),
                    crate::resource::TWINS[0].load(Ordering::Relaxed),
                    crate::resource::TWINS[1].load(Ordering::Relaxed),
                    crate::resource::PLANES[1].load(Ordering::Relaxed),
                    crate::resource::PLANES[2].load(Ordering::Relaxed)
                ),
                making = crate::pipeline::making(),
                placed = crate::descriptor::host::PLACED_TEXTURE_SLOTS.load(Ordering::Relaxed),
                objects = crate::descriptor::host::OBJECT_TEXTURE_SLOTS.load(Ordering::Relaxed)
            );
            crate::list::record_priority_line();
            let list_uploads_made = LIST_UPLOADS_MADE.swap(0, Ordering::Relaxed);
            if list_uploads_made > 0 {
                tracing::info!(
                    "list upload buffers made since the last such line because the pool had none of the size \
                     (VICTORY_LIST_UPLOAD_FLOOR): {list_uploads_made}; the PC's memory is short now: {}",
                    crate::residency::pressured()
                );
            }
            let spare_trimmed = SPARE_PRESSURE_TRIMMED[0].load(Ordering::Relaxed);
            if spare_trimmed > 0 {
                tracing::info!(
                    "spare scratch chunks let go under host memory pressure since the start: {spare_trimmed} ({} MB); \
                     up to {} MB of spares are kept through it (VICTORY_SPARE_WARM_MB)",
                    SPARE_PRESSURE_TRIMMED[1].load(Ordering::Relaxed) >> 20,
                    spare_warm() >> 20,
                );
            }
            if allocator_trim().is_some() {
                let trims = ALLOCATOR_TRIMS[0].load(Ordering::Relaxed);
                if trims > 0 {
                    tracing::info!("host list allocators taken anew since the start (VICTORY_ALLOCATOR_TRIM): {trims}");
                }
            }
            crate::residency::memory_map_line();
            let (defrag_dispatches, defrag_groups, defrag_indirect) = crate::draw::defrag_counts();
            if defrag_dispatches > 0 || defrag_indirect > 0 {
                tracing::info!(
                    dispatches = defrag_dispatches,
                    groups = defrag_groups,
                    indirect = defrag_indirect,
                    sites = victory_shader::emit::defrag_meet_sites(),
                    lds_reads = victory_shader::emit::defrag_lds_sites().0,
                    lds_writes = victory_shader::emit::defrag_lds_sites().1,
                    "CS_DefragHeap_ComputeRelocations since start"
                );
            }
            #[cfg(feature = "diagnostics")]
            {
                let put = [0, 1, 2, 3].map(|i| crate::shadow::PUT[i].swap(0, Ordering::Relaxed) as f64 / frames);
                tracing::info!(
                    "what shaders wrote put into title memory per frame (VICTORY_EXACT_BACK): {:.0} pieces in {:.0} writes, {:.1} MB; {:.0} pieces joined over gaps",
                    put[0],
                    put[1],
                    put[2] / 1e6,
                    put[3]
                );
                traffic::line(self.copy_stats_frames as f64);
                crate::copystat::log(std::mem::take(&mut self.copy_stats_frames) as f64);
                for (why, n) in drops.iter().take(40) {
                    tracing::info!(
                        "dropped {:.1}/frame without a host pipeline: {why}",
                        *n as f64 / frames
                    );
                }
            }
        }
        if self.caption.is_none() {
            // The window's own text, read without a message.
            let mut buffer = vec![0u16; 512];
            // SAFETY: a window handle and a buffer of that length.
            let n = unsafe { InternalGetWindowText(hwnd, &mut buffer) };
            buffer.truncate(n.max(0) as usize);
            self.caption = Some(buffer);
        }
        let Some(caption) = &self.caption else { return };
        let text = format!(" | VIctory {fps:.0} fps {ms:.1} ms/frame {draws:.0} draws/frame");
        let mut text: Vec<u16> = caption.iter().copied().chain(text.encode_utf16()).collect();
        text.push(0);
        // Setting the text waits for the window's thread (a title thread,
        // which may not pump for a while), so a thread of ours does it and
        // presenting never waits; it takes the newest text when free.
        static PENDING: Mutex<Option<(usize, Vec<u16>)>> = Mutex::new(None);
        static SETTER: std::sync::Once = std::sync::Once::new();
        *PENDING.lock().unwrap_or_else(|e| e.into_inner()) = Some((hwnd.0 as usize, text));
        SETTER.call_once(|| {
            let _ = std::thread::Builder::new()
                .name("victory-caption".into())
                .spawn(|| {
                    loop {
                        let next = PENDING.lock().unwrap_or_else(|e| e.into_inner()).take();
                        match next {
                            // SAFETY: a window handle and a NUL-terminated text.
                            Some((hwnd, text)) => unsafe {
                                let _ = SetWindowTextW(HWND(hwnd as *mut _), PCWSTR(text.as_ptr()));
                            },
                            None => std::thread::sleep(std::time::Duration::from_millis(100)),
                        }
                    }
                });
        });
    }
}

impl Host {
    /// Shows `texture`, which is in `state` (a host state) and stays in it,
    /// as frame `frame` (saved if captures are on). `None` if nothing was
    /// shown; else, in diagnostics builds, whether the frame was black.
    #[allow(dead_code)]
    pub(crate) fn present(&self, texture: &ID3D12Resource, state: u32, frame: u64) -> Option<bool> {
        self.present_planes(texture, state, None, frame)
    }

    /// Shows `texture`, optionally alpha-compositing a second `overlay` plane
    /// over it (Series S two-plane presentation), and returns them to their states.
    pub(crate) fn present_planes(
        &self,
        texture: &ID3D12Resource,
        state: u32,
        overlay: Option<(&ID3D12Resource, u32)>,
        frame: u64,
    ) -> Option<bool> {
        // The one before, if out on its own thread, has returned: the swap
        // chain's back buffer index is the one after it.
        present_aside::wait();
        // SAFETY: a live resource.
        let desc = unsafe { texture.GetDesc() };
        let planes = overlay.and_then(|(over, over_state)| {
            // SAFETY: a live overlay resource.
            let over_desc = unsafe { over.GetDesc() };
            Some((
                over,
                D3D12_RESOURCE_STATES(over_state as i32),
                crate::compose::view(&desc)?,
                crate::compose::view(&over_desc)?,
            ))
        });
        // The title's 16:9 output is scaled to the monitor by DXGI. On a
        // differently shaped fullscreen display that would stretch it, so
        // compose into a monitor-sized buffer with black bars instead.
        let source_size = (desc.Width as u32, desc.Height);
        let target_size = fullscreen_output_size(source_size);
        let fit = target_size.map_or([1.0, 1.0], |output| {
            crate::compose::fit_span(source_size, output)
        });
        let letterbox = target_size.is_some();
        let has_overlay = planes.is_some();
        // Exposure alone (no interface plane, no bars) still needs the composer
        // draw-pass to brighten the scene; the back buffer keeps the title's
        // own swap format (not forced to RGBA8, which would drop 10-bit/HDR).
        let exposure_only = crate::compose::exposure_active() && !has_overlay && !letterbox;
        let composite = if let Some(planes) = planes {
            Some(planes)
        } else if letterbox {
            let Some(view) = crate::compose::view(&desc) else {
                tracing::warn!(
                    format = desc.Format.0,
                    "cannot letterbox this display format"
                );
                return bars_failed();
            };
            Some((texture, D3D12_RESOURCE_STATES(state as i32), view, view))
        } else if exposure_only {
            let Some(view) = crate::compose::view(&desc) else {
                tracing::warn!(
                    format = desc.Format.0,
                    "cannot apply exposure to this display format"
                );
                return None;
            };
            Some((texture, D3D12_RESOURCE_STATES(state as i32), view, view))
        } else {
            None
        };
        let Some(format) = present_swap_format(
            desc.Format,
            composite.is_some(),
            exposure_only,
            crate::hdr::display_info().is_some(),
        ) else {
            tracing::warn!(format = desc.Format.0, "cannot present this format");
            return None;
        };
        let (width, height) = target_size.unwrap_or(source_size);
        let mut presenter = self.presenter.lock().unwrap_or_else(|e| e.into_inner());
        if WINDOW_LOST.load(Ordering::Acquire) {
            return None;
        }
        if presenter.is_none() {
            *presenter = match self.presenter(width, height, format) {
                Ok(p) => Some(p),
                Err(e) => {
                    tracing::warn!(error = %e, "no swap chain");
                    return None;
                }
            };
        }
        let state_u32 = state;
        let p = presenter.as_mut()?;
        // If the game window was destroyed externally (forced close / session change),
        // release the presenter lock BEFORE calling lifecycle's `window_gone` handler
        // so orderly shutdown (including save flushing) runs without deadlocking GPU locks.
        if !p.hwnd.0.is_null() {
            // SAFETY: Win32 `IsWindow` safely validates any HWND value.
            let alive = unsafe {
                windows::Win32::UI::WindowsAndMessaging::IsWindow(Some(p.hwnd)).as_bool()
            };
            if !alive {
                let hwnd = p.hwnd.0 as usize;
                finish_window_loss(presenter, &WINDOW_LOST, || {
                    if let Some(handler) = ON_WINDOW_GONE.get() {
                        tracing::info!(
                            hwnd = format_args!("{hwnd:#x}"),
                            "present: game window handle is no longer valid; invoking window_gone handler"
                        );
                        handler(hwnd);
                    } else {
                        tracing::error!(
                            hwnd = format_args!("{hwnd:#x}"),
                            "present: game window handle is no longer valid (no window_gone handler); saving pipeline cache and exiting"
                        );
                        crate::pipeline::save_pipeline_cache();
                        std::process::exit(0);
                    }
                });
                return None;
            }
        }
        if letterbox {
            static NOTED: std::sync::Once = std::sync::Once::new();
            NOTED.call_once(|| {
                tracing::info!(
                    source = ?source_size,
                    output = ?(width, height),
                    "fullscreen output fitted to the monitor with black bars"
                );
            });
        }
        if composite.is_some() && p.composer.is_none() {
            match composer_for(self, format) {
                Some(Ok(c)) => p.composer = Some(c),
                None if exposure_only => {}
                None => {
                    if letterbox {
                        drop(presenter);
                        return None;
                    }
                    // Being made aside: the first plane alone meanwhile.
                    drop(presenter);
                    return self.present_planes(texture, state_u32, None, frame);
                }
                Some(Err(e)) => {
                    tracing::warn!(error = %e, "display composer not made");
                    if letterbox {
                        return bars_failed();
                    }
                    if !exposure_only {
                        drop(presenter);
                        return self.present_planes(texture, state_u32, None, frame);
                    }
                }
            }
        }
        if (p.width, p.height, p.format) != (width, height, format) {
            // Presents sent ahead hold back buffers until they have run.
            settle_now(WHY_SYNC);
            crate::streamline::resizing();
            crate::streamline::fsr::resizing();
            // Release all cached back-buffer references before `ResizeBuffers`.
            p.buffers.clear();
            let swap_flags = if p.allow_tearing {
                DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING
            } else {
                DXGI_SWAP_CHAIN_FLAG(0)
            };
            // SAFETY: no back buffer is held; every submission was waited for.
            let resized = unsafe {
                p.swap_chain
                    .ResizeBuffers(p.buffer_count, width, height, format, swap_flags)
            };
            match resized {
                Ok(()) => {
                    if p.format != format {
                        p.composer = None;
                    }
                    (p.width, p.height, p.format) = (width, height, format);
                    crate::hdr::apply_swap_chain(&p.swap_chain, format);
                    // SAFETY: the swap chain was just resized to `p.buffer_count` buffers.
                    p.buffers = (0..p.buffer_count)
                        .filter_map(|i| unsafe { p.swap_chain.GetBuffer::<ID3D12Resource>(i).ok() })
                        .collect();
                    tracing::info!(
                        width,
                        height,
                        format = format.0,
                        frame,
                        "the swap chain's buffers were made again for another size or format"
                    );
                    self.log_video_memory("right after the swap chain's buffers were made again");
                }
                Err(e) => {
                    tracing::warn!(error = %e, width, height, "swap chain not resized");
                    return None;
                }
            }
        }
        if composite.is_some() && p.composer.is_none() {
            match composer_for(self, format) {
                Some(Ok(c)) => p.composer = Some(c),
                None if exposure_only => {}
                None => {
                    if letterbox {
                        drop(presenter);
                        return None;
                    }
                    drop(presenter);
                    return self.present_planes(texture, state_u32, None, frame);
                }
                Some(Err(e)) => {
                    tracing::warn!(error = %e, "display composer not made after resize");
                    if letterbox {
                        return bars_failed();
                    }
                    if !exposure_only {
                        drop(presenter);
                        return self.present_planes(texture, state_u32, None, frame);
                    }
                }
            }
        }
        let state = D3D12_RESOURCE_STATES(state_u32 as i32);
        // SAFETY: our swap chain, list and live source texture(s).
        unsafe {
            let index = p.swap_chain.GetCurrentBackBufferIndex();
            let back = p
                .buffers
                .get(index as usize)
                .cloned()
                .or_else(|| p.swap_chain.GetBuffer::<ID3D12Resource>(index).ok())?;
            // Sent ahead ([`late_free_present`]) unless the frame is to be
            // read back at once (a saved or listed frame): then a list of
            // its own, one whose last flight has finished or a new one.
            #[cfg(feature = "diagnostics")]
            let read_now = crate::capture::wanted(frame) || crate::capture::listed(frame);
            #[cfg(not(feature = "diagnostics"))]
            let read_now = false;
            let slot = if late_free_present() && !read_now {
                let finished = FINISHED.load(Ordering::Acquire);
                p.ahead.iter().position(|(_, flown)| *flown <= finished).or_else(|| {
                    let list = self.new_list().ok()?;
                    list.close();
                    p.ahead.push((list, 0));
                    Some(p.ahead.len() - 1)
                })
            } else {
                None
            };
            let copy = match slot {
                Some(i) => &p.ahead[i].0,
                None => &p.copy,
            };
            copy.reset();
            copy.keep(texture);
            let list = &copy.list;
            let composed = if let Some((over, over_state, base_fmt, over_fmt)) = composite {
                copy.keep(over);
                if let Some(composer) = p.composer.as_mut() {
                    let mut pre = Vec::with_capacity(3);
                    if state != D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE {
                        pre.push(transition(texture, state, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE));
                    }
                    if !std::ptr::eq(over, texture)
                        && over_state != D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE
                    {
                        pre.push(transition(over, over_state, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE));
                    }
                    pre.push(transition(&back, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_RENDER_TARGET));
                    list.ResourceBarrier(&pre);
                    let compose_slot = slot.map_or(0, |i| i + 1);
                    if let Err(err) = composer.record(
                        self,
                        compose_slot,
                        list,
                        [(texture, base_fmt), (over, over_fmt)],
                        &back,
                        (width, height),
                        fit,
                    ) {
                        copy.close();
                        drop(back);
                        drop(presenter);
                        if letterbox {
                            tracing::warn!(%err, "could not record fullscreen aspect-ratio fit");
                            return bars_failed();
                        }
                        tracing::warn!(%err, "could not record display composite; presenting the base plane");
                        return self.present_planes(texture, state_u32, None, frame);
                    }
                    static ONCE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
                    if !ONCE.swap(true, Ordering::Relaxed) {
                        tracing::info!(
                            frame,
                            width,
                            height,
                            base_format = base_fmt.0,
                            overlay_format = over_fmt.0,
                            "display output: compositing two planes (overlay active)"
                        );
                    }
                    let mut post = Vec::with_capacity(3);
                    if state != D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE {
                        post.push(transition(texture, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, state));
                    }
                    if !std::ptr::eq(over, texture)
                        && over_state != D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE
                    {
                        post.push(transition(over, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, over_state));
                    }
                    post.push(transition(
                        &back,
                        D3D12_RESOURCE_STATE_RENDER_TARGET,
                        D3D12_RESOURCE_STATE_COPY_DEST,
                    ));
                    list.ResourceBarrier(&post);
                    true
                } else {
                    false
                }
            } else {
                false
            };
            if !composed {
                let mut pre = Vec::with_capacity(2);
                if state != D3D12_RESOURCE_STATE_COPY_SOURCE {
                    pre.push(transition(texture, state, D3D12_RESOURCE_STATE_COPY_SOURCE));
                }
                pre.push(transition(
                    &back,
                    D3D12_RESOURCE_STATE_PRESENT,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                ));
                list.ResourceBarrier(&pre);
                list.CopyResource(&back, texture);
            }
            #[cfg(feature = "diagnostics")]
            let capture = crate::capture::wanted(frame)
                .then(|| {
                    if composed {
                        list.ResourceBarrier(&[transition(
                            &back,
                            D3D12_RESOURCE_STATE_COPY_DEST,
                            D3D12_RESOURCE_STATE_COPY_SOURCE,
                        )]);
                        let res = crate::capture::read_back(&self.device, list, &back);
                        list.ResourceBarrier(&[transition(
                            &back,
                            D3D12_RESOURCE_STATE_COPY_SOURCE,
                            D3D12_RESOURCE_STATE_COPY_DEST,
                        )]);
                        res
                    } else {
                        crate::capture::read_back(&self.device, list, texture)
                    }
                })
                .flatten();
            #[cfg(feature = "diagnostics")]
            let probe = if slot.is_some() || composed {
                None
            } else {
                crate::capture::probe(&self.device, list, texture)
            };
            #[cfg(feature = "diagnostics")]
            let watched = if composed {
                None
            } else {
                crate::popwatch::take(&self.device, list, texture)
            };
            #[cfg(feature = "diagnostics")]
            p.panel.draw(self, copy, &back, (width, height), format);
            if crate::overlay::shown()
                && let Some(buffers) = crate::overlay::record(self, list, &back, format, width, height)
            {
                for buf in buffers {
                    copy.keep(&buf);
                }
            }
            if composed {
                list.ResourceBarrier(&[transition(
                    &back,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_PRESENT,
                )]);
            } else {
                let mut post = Vec::with_capacity(2);
                if state != D3D12_RESOURCE_STATE_COPY_SOURCE {
                    post.push(transition(texture, D3D12_RESOURCE_STATE_COPY_SOURCE, state));
                }
                post.push(transition(
                    &back,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_PRESENT,
                ));
                list.ResourceBarrier(&post);
            }
            // FSR 3 frame generation: this frame's prepare dispatch, last in
            // the list before the Present (its own descriptor heaps).
            crate::streamline::fsr::before_present(
                &self.device,
                &p.swap_chain,
                list,
                [width, height],
                format,
                (texture, state_u32),
                composed && overlay.is_some(),
            );
            copy.close();
            let flown = match slot {
                Some(i) => {
                    let flown = self.execute_present(copy);
                    p.ahead[i].1 = flown;
                    flown
                }
                None => {
                    self.execute(&[copy]);
                    0
                }
            };
            #[cfg(feature = "diagnostics")]
            if let Some(taken) = watched {
                crate::popwatch::sent(taken, flown, frame);
            }
            #[cfg(not(feature = "diagnostics"))]
            let _ = flown;
            #[cfg(feature = "diagnostics")]
            if let Some((buffer, footprint)) = capture {
                crate::capture::save_read_back(frame, &buffer, &footprint);
            }
            #[cfg(feature = "diagnostics")]
            crate::replay::record::present(texture, state);
            let mut showing = crate::timeline::span("the host's Present");
            // A first start's frames that lack the pipelines being made: the
            // last whole picture stays (`crate::pipeline::hold_present`).
            if !crate::pipeline::hold_present() {
                // Frame generation: the frame's markers, constants and tags.
                let dlssfg_t0 = std::time::Instant::now();
                let presenting = crate::streamline::present_begins_with(
                    frame,
                    crate::streamline::Planes {
                        base: (texture, state_u32),
                        overlay: overlay.filter(|_| composed),
                        size: [width, height],
                    },
                    [source_size.0, source_size.1],
                    letterbox.then(|| crate::compose::fit_rect(fit, (width, height))),
                );
                if presenting.is_some() {
                    note_hitch_us(HITCH_DLSSFG, dlssfg_t0.elapsed().as_micros() as u64);
                }
                if present_aside::refused_tearing() {
                    p.presents_tearing = false;
                }
                wait_sent();
                if present_aside::on() {
                    // The copy is on the queue; the call that waits (frame
                    // generation's pacing) goes to a thread of its own.
                    present_aside::hand(present_aside::Job {
                        swap_chain: p.swap_chain.clone(),
                        tearing: p.presents_tearing,
                        presenting,
                        keep: (texture.clone(), overlay.map(|(o, _)| o.clone())),
                    });
                } else {
                    present_aside::present(&p.swap_chain, &mut p.presents_tearing, presenting);
                }
                crate::overlay::perf::presented();
                crate::pipeline::presented();
                crate::texture::ahead::presented();
            }
            showing.next("the frame meter");
            #[cfg(feature = "diagnostics")]
            p.panel.frame(p.meter.line_due());
            p.meter.frame(p.hwnd);
            crate::cardmeter::collect();
            showing.end();
            #[cfg(feature = "diagnostics")]
            return Some(probe.is_some_and(|b| crate::capture::black(&b)));
            #[cfg(not(feature = "diagnostics"))]
            Some(false)
        }
    }

    /// Lets the swap chain and what presents with it go, once everything
    /// sent has run (`victory upscaler-check`: before Streamline is shut
    /// down; nothing presents afterwards).
    pub(crate) fn drop_presenter(&self) {
        present_aside::wait();
        settle_now(WHY_SYNC);
        SHOWN_IN.store(0, Ordering::Release);
        *self.presenter.lock().unwrap_or_else(|e| e.into_inner()) = None;
        crate::hdr::reset_active();
    }

    fn presenter(
        &self,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
    ) -> windows::core::Result<Presenter> {
        let hwnd = match title_window() {
            Some(hwnd) => hwnd,
            None => window(width, height)?,
        };
        SHOWN_IN.store(hwnd.0 as usize, Ordering::Release);
        self.log_video_memory("right before the swap chain is made");
        // SAFETY: plain object creation for our window.
        unsafe {
            let factory: IDXGIFactory2 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
            let fg_proxy = crate::streamline::swap_chain_factory(&factory);
            let fsr_asked = fg_proxy.is_none() && crate::streamline::fsr::asked_from_env();
            let allow_tearing = !no_tearing()
                && !fsr_asked
                && fg_proxy.is_none()
                && factory.cast::<IDXGIFactory5>().ok().is_some_and(|f5| {
                    let mut allow = 0u32;
                    f5.CheckFeatureSupport(
                        DXGI_FEATURE_PRESENT_ALLOW_TEARING,
                        (&raw mut allow).cast(),
                        size_of_val(&allow) as u32,
                    )
                    .is_ok()
                        && allow != 0
                });
            let buffer_count = swap_buffers(fg_proxy.is_some());
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: width,
                Height: height,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: buffer_count,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                Flags: if allow_tearing {
                    DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32
                } else {
                    0
                },
                ..Default::default()
            };
            // FSR 3 frame generation (where DLSS Frame Generation does not
            // run, or in its place): FidelityFX's frame interpolation swap chain.
            let fsr = crate::streamline::fsr::swap_chain(&factory, &self.queue, hwnd, &desc);
            if fsr.is_some() {
                // Alt+Enter would take FidelityFX's swap chain to exclusive full screen.
                let _ = factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
            }
            // With frame generation, through Streamline's factory proxy and
            // on its queue proxy: the swap chain is its proxy.
            let proxied = if fsr.is_some() { None } else { fg_proxy }.map(|(proxy, queue)| {
                proxy
                    .CreateSwapChainForHwnd(&queue, hwnd, &desc, None, None)
                    .and_then(|s| s.cast::<IDXGISwapChain3>())
            });
            let swap_chain = if let Some(swap_chain) = fsr {
                swap_chain
            } else {
                match proxied {
                    Some(Ok(swap_chain)) => {
                        crate::streamline::swap_chain_made(true, None);
                        // Frame generation must be off across a change between
                        // windowed and full screen (Streamline's guide, 12.0):
                        // the system's own Alt+Enter is not taken for this window.
                        if let Ok(parent) = swap_chain.GetParent::<IDXGIFactory1>() {
                            let _ = parent.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
                        }
                        swap_chain
                    }
                    Some(Err(e)) => {
                        crate::streamline::swap_chain_made(false, Some(&e));
                        let sc = factory
                            .CreateSwapChainForHwnd(&self.queue, hwnd, &desc, None, None)?
                            .cast::<IDXGISwapChain3>()?;
                        let _ = factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
                        sc
                    }
                    // (`VICTORY_STREAMLINE_PRESENT=1`, DLSS without frame
                    // generation: Streamline's proxy of it, for its present hook.)
                    None => {
                        let sc = factory
                            .CreateSwapChainForHwnd(&self.queue, hwnd, &desc, None, None)?
                            .cast::<IDXGISwapChain3>()?;
                        // Keep windowed flip-model active so `DXGI_PRESENT_ALLOW_TEARING` stays legal.
                        let _ = factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
                        crate::streamline::present_hooked(sc)
                    }
                }
            };
            crate::hdr::apply_swap_chain(&swap_chain, format);
            let buffers: Vec<ID3D12Resource> = (0..buffer_count)
                .filter_map(|i| swap_chain.GetBuffer::<ID3D12Resource>(i).ok())
                .collect();
            let copy = self.new_list()?;
            copy.close();
            tracing::info!(
                width,
                height,
                format = format.0,
                buffers = buffer_count,
                allow_tearing,
                "presenting to a window"
            );
            self.log_video_memory("right after the swap chain is made");
            Ok(Presenter {
                swap_chain,
                buffer_count,
                buffers,
                allow_tearing,
                presents_tearing: allow_tearing,
                width,
                height,
                format,
                copy,
                ahead: Vec::new(),
                hwnd,
                meter: Meter::new(),
                composer: None,
                #[cfg(feature = "diagnostics")]
                panel: panel::Panel::new(),
            })
        }
    }
}

/// A visible top-level window of this process: the one the title made, if
/// it made one.
fn title_window() -> Option<HWND> {
    extern "system" fn visit(hwnd: HWND, found: LPARAM) -> windows::core::BOOL {
        let mut process = 0;
        // SAFETY: a window handle from the enumeration; `found` is ours.
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut process));
            if process == windows::Win32::System::Threading::GetCurrentProcessId()
                && IsWindowVisible(hwnd).as_bool()
            {
                *(found.0 as *mut Option<HWND>) = Some(hwnd);
                return false.into();
            }
        }
        true.into()
    }
    let mut found: Option<HWND> = None;
    // SAFETY: the callback only writes `found`, which outlives the call.
    let _ = unsafe { EnumWindows(Some(visit), LPARAM(&raw mut found as isize)) };
    found
}

/// Drawing the bars failed: none from now on (the next present goes out
/// without them, its back buffer made again at the picture's size), and
/// this present is skipped.
static BARS_FAILED: AtomicBool = AtomicBool::new(false);

fn bars_failed<T>() -> Option<T> {
    if !BARS_FAILED.swap(true, Ordering::Relaxed) {
        tracing::warn!("black bars could not be drawn: the picture is shown without them from now on");
    }
    None
}

/// A monitor-sized target only when the fullscreen picture needs bars.
///
/// `VICTORY_FIT_BARS=0`: no bars (stretched, as before). `VICTORY_FIT_AS=<W>x<H>`
/// (a test): the monitor is taken to be that size, so the bars and frame
/// generation with them can be seen on a 16:9 monitor. After a failure to draw
/// the bars ([`bars_failed`]), none for the rest of the session.
fn fullscreen_output_size(source: (u32, u32)) -> Option<(u32, u32)> {
    static MONITOR: OnceLock<((u32, u32), (u32, u32))> = OnceLock::new();
    static ENABLED: OnceLock<bool> = OnceLock::new();
    static AS: OnceLock<Option<(u32, u32)>> = OnceLock::new();
    if !*ENABLED.get_or_init(|| {
        std::env::var("VICTORY_DISPLAY").as_deref() == Ok("fullscreen")
            && std::env::var("VICTORY_NATIVE_ULTRAWIDE").as_deref() != Ok("1")
            && std::env::var_os("VICTORY_FIT_BARS").is_none_or(|v| v != "0")
            && {
                let fsr = crate::streamline::fsr::asked_from_env();
                if fsr {
                    tracing::info!(
                        "no black bars: FSR 3 frame generation is on (VICTORY_FSR_FRAMEGEN=1); \
                         the picture is stretched to the monitor as before"
                    );
                }
                !fsr
            }
    }) || BARS_FAILED.load(Ordering::Relaxed)
    {
        return None;
    }
    let pretend = *AS.get_or_init(|| {
        let text = std::env::var("VICTORY_FIT_AS").ok()?;
        let (w, h) = text.trim().split_once(['x', 'X'])?;
        let size = (w.trim().parse::<u32>().ok()?, h.trim().parse::<u32>().ok()?);
        (size.0 > 0 && size.1 > 0).then_some(size)
    });
    let (monitor, mode) = if let Some(size) = pretend {
        (size, size)
    } else if let Some(&sizes) = MONITOR.get() {
        sizes
    } else {
        let hwnd = title_window()?;
        let sizes = monitor_sizes(hwnd)?;
        if sizes.0 != sizes.1 {
            tracing::info!(
                seen = ?sizes.0,
                mode = ?sizes.1,
                "the monitor: this process sees it scaled (not DPI aware); its shape is taken from its mode"
            );
        }
        let _ = MONITOR.set(sizes);
        sizes
    };
    if same_shape(source, mode) { None } else { Some(monitor) }
}

/// Temporarily overrides the calling thread's DPI awareness to Per-Monitor v2
/// while querying monitor bounds or placing a borderless window so Windows
/// display scaling (125%/150%/200%) uses exact physical monitor pixels.
///
/// Dynamically probes `user32.dll!SetThreadDpiAwarenessContext` so older
/// Windows 10 builds without Per-Monitor v2 gracefully degrade to a no-op.
/// Ported from VODKA (`crates/larp-gpu/src/host.rs`, GPL-3.0-or-later).
pub struct PerMonitorDpiAwareness {
    previous: isize,
    setter: Option<unsafe extern "system" fn(isize) -> isize>,
}

impl PerMonitorDpiAwareness {
    /// Enters a Per-Monitor Aware v2 scope on the calling thread.
    pub fn enter() -> Self {
        type SetFn = unsafe extern "system" fn(isize) -> isize;
        static SETTER: OnceLock<Option<SetFn>> = OnceLock::new();
        let setter = *SETTER.get_or_init(|| {
            // SAFETY: queries an already-loaded system DLL export by NUL-terminated name.
            unsafe {
                let user32 = GetModuleHandleW(w!("user32.dll")).ok()?;
                let proc = windows::Win32::System::LibraryLoader::GetProcAddress(
                    user32,
                    windows::core::s!("SetThreadDpiAwarenessContext"),
                )?;
                Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, SetFn>(proc))
            }
        });
        /// `DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2`.
        const PER_MONITOR_AWARE_V2: isize = -4;
        // SAFETY: changes only the current thread's DPI awareness; `Drop` restores it.
        let previous = setter.map_or(0, |f| unsafe { f(PER_MONITOR_AWARE_V2) });
        Self { previous, setter }
    }
}

impl Drop for PerMonitorDpiAwareness {
    fn drop(&mut self) {
        if self.previous != 0
            && let Some(f) = self.setter
        {
            // SAFETY: `self.previous` was returned by `enter()` on this thread.
            unsafe { f(self.previous) };
        }
    }
}

/// The HWND currently presenting our swap chain, for [`shown_dpi`] and
/// [`closes_game_window`]; `0` before a swap chain is bound.
static SHOWN_IN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Registered callback invoked once (outside the presenter lock) when the
/// presentation HWND disappears (`!IsWindow`), e.g. `lifecycle::window_gone`.
static ON_WINDOW_GONE: OnceLock<fn(usize)> = OnceLock::new();

/// One-shot guard ensuring window-loss shutdown triggers at most once.
static WINDOW_LOST: AtomicBool = AtomicBool::new(false);

/// Registers the handler called when the presentation window is destroyed
/// externally (`!IsWindow`).
pub fn on_window_gone(f: fn(usize)) {
    let _ = ON_WINDOW_GONE.set(f);
}

/// Whether a Win32 message (`WM_CLOSE` or `WM_SYSCOMMAND / SC_CLOSE`) closes
/// the game's presentation window. Before the first swap chain binds
/// (`SHOWN_IN == 0`), any visible root-owner window matches.
///
/// Ported from VODKA (`larp-gpu/src/host.rs`, GPL-3.0-or-later).
pub fn closes_game_window(hwnd: usize, message: u32, wparam: usize) -> bool {
    is_close_message(message, wparam)
        && close_target(hwnd, SHOWN_IN.load(Ordering::Acquire), || {
            use windows::Win32::UI::WindowsAndMessaging::{
                GA_ROOTOWNER, GetAncestor, IsWindowVisible,
            };
            let window = HWND(hwnd as *mut _);
            // SAFETY: Win32 inspects the HWND handle without dereferencing it.
            unsafe {
                IsWindowVisible(window).as_bool() && GetAncestor(window, GA_ROOTOWNER) == window
            }
        })
}

fn is_close_message(message: u32, wparam: usize) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{SC_CLOSE, WM_CLOSE, WM_SYSCOMMAND};
    message == WM_CLOSE || (message == WM_SYSCOMMAND && (wparam & 0xfff0) == SC_CLOSE as usize)
}

fn close_target(hwnd: usize, shown: usize, visible_root: impl FnOnce() -> bool) -> bool {
    hwnd != 0 && (hwnd == shown || (shown == 0 && visible_root()))
}

/// Publishes the window-lost flag while `presenter` is serialized, then drops
/// the `presenter` mutex guard BEFORE invoking `end` so lifecycle teardown can
/// safely take GPU locks.
fn finish_window_loss<T>(
    presenter: std::sync::MutexGuard<'_, T>,
    lost: &AtomicBool,
    end: impl FnOnce(),
) {
    let first = !lost.swap(true, Ordering::AcqRel);
    drop(presenter);
    if first {
        end();
    }
}

/// The monitor's DPI and the presenting window's physical client height, for
/// DPI-aware overlay scaling (`overlay::corner_scale`). Dynamically probes
/// `shcore.dll!GetDpiForMonitor` (with `user32.dll!GetDpiForWindow` fallback)
/// inside [`PerMonitorDpiAwareness`] so all Windows 10 builds work cleanly.
pub(crate) fn shown_dpi() -> Option<(u32, u32)> {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
    use windows::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    use windows::Win32::UI::WindowsAndMessaging::GetClientRect;

    type MonitorDpiFn =
        unsafe extern "system" fn(*mut std::ffi::c_void, u32, *mut u32, *mut u32) -> i32;
    type WindowDpiFn = unsafe extern "system" fn(HWND) -> u32;

    static MONITOR_DPI: OnceLock<Option<MonitorDpiFn>> = OnceLock::new();
    static WINDOW_DPI: OnceLock<Option<WindowDpiFn>> = OnceLock::new();

    let hwnd = HWND(SHOWN_IN.load(Ordering::Acquire) as *mut _);
    if hwnd.0.is_null() {
        return None;
    }
    let _dpi = PerMonitorDpiAwareness::enter();
    let monitor_dpi = *MONITOR_DPI.get_or_init(|| {
        // SAFETY: loading system `shcore.dll` from System32 and looking up `GetDpiForMonitor`.
        unsafe {
            let shcore =
                LoadLibraryExW(w!("shcore.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
            let proc = GetProcAddress(shcore, windows::core::s!("GetDpiForMonitor"))?;
            Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, MonitorDpiFn>(proc))
        }
    });
    let mut rect = RECT::default();
    // SAFETY: live presenting window handle of this process.
    let ok = unsafe { GetClientRect(hwnd, &mut rect) }.is_ok();
    if !ok {
        return None;
    }
    let client_h = (rect.bottom - rect.top).max(0) as u32;
    let dpi = monitor_dpi
        .and_then(|f| {
            const MDT_EFFECTIVE_DPI: u32 = 0;
            let (mut x, mut y) = (0u32, 0u32);
            // SAFETY: valid HMONITOR and out pointers.
            let hr = unsafe {
                f(
                    MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST).0,
                    MDT_EFFECTIVE_DPI,
                    &mut x,
                    &mut y,
                )
            };
            (hr == 0 && y > 0).then_some(y)
        })
        .or_else(|| {
            let win_dpi = (*WINDOW_DPI.get_or_init(|| {
                // SAFETY: querying already-loaded `user32.dll` for `GetDpiForWindow`.
                unsafe {
                    let user32 = GetModuleHandleW(w!("user32.dll")).ok()?;
                    let proc = GetProcAddress(user32, windows::core::s!("GetDpiForWindow"))?;
                    Some(std::mem::transmute::<
                        unsafe extern "system" fn() -> isize,
                        WindowDpiFn,
                    >(proc))
                }
            }))?;
            // SAFETY: live window handle.
            let v = unsafe { win_dpi(hwnd) };
            (v > 0).then_some(v)
        })
        .unwrap_or(96);
    Some((dpi, client_h))
}

/// The monitor of `hwnd`: its physical bounds via [`PerMonitorDpiAwareness`]
/// (or logical bounds if unsupported), and its active mode in pixels
/// (`EnumDisplaySettingsW`).
fn monitor_sizes(hwnd: HWND) -> Option<((u32, u32), (u32, u32))> {
    let _dpi = PerMonitorDpiAwareness::enter();
    use windows::Win32::Graphics::Gdi::{
        DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST,
        MONITORINFO, MONITORINFOEXW, MonitorFromWindow,
    };
    // SAFETY: the queries fill correctly sized structures of ours, for a live
    // window handle's monitor; the device name is the one they gave.
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if !GetMonitorInfoW(monitor, (&raw mut info).cast::<MONITORINFO>()).as_bool() {
            return None;
        }
        let r = info.monitorInfo.rcMonitor;
        let (width, height) = (r.right - r.left, r.bottom - r.top);
        let seen = (width > 0 && height > 0).then_some((width as u32, height as u32))?;
        let mut mode = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
        let named = windows::core::PCWSTR(info.szDevice.as_ptr());
        let pixels = (EnumDisplaySettingsW(named, ENUM_CURRENT_SETTINGS, &mut mode).as_bool()
            && mode.dmPelsWidth > 0
            && mode.dmPelsHeight > 0)
            .then_some((mode.dmPelsWidth, mode.dmPelsHeight));
        Some((seen, pixels.unwrap_or(seen)))
    }
}

/// Whether a picture of `source` fills `output` without bars: their shapes
/// within 0.5 % (a desktop scaled by 175 % is 2194x1234 to this process, and
/// 1366x768 is sold as 16:9).
fn same_shape(source: (u32, u32), output: (u32, u32)) -> bool {
    if source.1 == 0 || output.1 == 0 {
        return true;
    }
    let ratio = (f64::from(source.0) / f64::from(source.1)) / (f64::from(output.0) / f64::from(output.1));
    (ratio - 1.0).abs() <= 0.005
}

/// `state` without the bits the host texture's flags forbid: the console
/// lets the title name states its own resources allow (unordered access on
/// a depth target, whose host copy cannot have both).
pub(crate) fn legal_state(texture: &ID3D12Resource, state: u32) -> u32 {
    // SAFETY: a plain query.
    legal_for(unsafe { texture.GetDesc() }.Flags.0 as u32, state)
}

/// [`legal_state`] for a texture with resource flags `flags`.
pub(crate) fn legal_for(flags: u32, state: u32) -> u32 {
    // (flag, set or clear forbids, state bits): render target, unordered
    // access, depth, denied shader resource.
    const FORBIDDEN: [(u32, bool, u32); 4] = [
        (0x1, false, 0x4),
        (0x4, false, 0x8),
        (0x2, false, 0x10 | 0x20),
        (0x8, true, 0x40 | 0x80),
    ];
    FORBIDDEN
        .iter()
        .filter(|&&(flag, deny, _)| (flags & flag != 0) == deny)
        .fold(state, |s, &(_, _, bits)| s & !bits)
}

/// Which backend offers card memory the CPU maps ([`Host::mapped_card_memory`]).
#[derive(Clone, Copy, PartialEq, Eq)]
enum MappedCard {
    /// `D3D12_HEAP_TYPE_GPU_UPLOAD` (WDDM 3.2 / Windows 11 24H2, Ampere+).
    GpuUpload,
    /// NVAPI CPU-visible VRAM (`VICTORY_CVV=1`, an NVIDIA card with an
    /// expanded BAR; the only path on Windows 10).
    Cvv,
}

/// The private-data key a CVV buffer keeps its heap by, so the heap lives as
/// long as the buffer placed over it (as `crate::pooled` does for its heaps).
const CVV_HEAP_KEY: windows::core::GUID = windows::core::GUID::from_u128(0x51d3b7e2_9c4a_4f08_b6e1_2a7d90c4f355);

/// The backend of card memory the CPU maps, probed once: the D3D12 GPU upload
/// heap where the system offers it, else NVAPI CPU-visible VRAM where
/// `VICTORY_CVV=1` and the card reports an expanded BAR (over 256 MiB).
/// `None`: neither, and buffers stay in the PC's memory as before.
fn mapped_card_backend(device: &ID3D12Device) -> Option<MappedCard> {
    static BACKEND: OnceLock<Option<MappedCard>> = OnceLock::new();
    *BACKEND.get_or_init(|| {
        let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS16::default();
        // SAFETY: writes `options` of the given size.
        let ok = unsafe {
            device.CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS16,
                (&raw mut options).cast(),
                size_of_val(&options) as u32,
            )
            .is_ok()
        };
        let supported = ok && options.GPUUploadHeapSupported.as_bool();
        if supported {
            tracing::info!(supported, "card memory the CPU maps");
            return Some(MappedCard::GpuUpload);
        }
        if let Some(total) = crate::nvapi::cpu_visible_vidmem(device)
            && crate::nvapi::has_expanded_bar(total)
        {
            tracing::info!(
                supported = true,
                total_mib = total >> 20,
                "card memory the CPU maps: NVAPI CPU-visible VRAM (VICTORY_CVV=1)"
            );
            return Some(MappedCard::Cvv);
        }
        tracing::info!(supported, "card memory the CPU maps");
        None
    })
}

/// Whether card memory the CPU maps is NVAPI CVV ([`MappedCard::Cvv`]): a
/// heap of it is made with `NvAPI_D3D12_CreateHeap2`, not `CreateHeap`
/// (`crate::tilepool`).
pub(crate) fn mapped_card_is_cvv(device: &ID3D12Device) -> bool {
    mapped_card_backend(device) == Some(MappedCard::Cvv)
}

impl Host {
    /// The card's memory as the system accounts it to this process, in
    /// bytes: the budget and the use of the card's own memory, then of the
    /// PC's memory shared with the card (where the system moves what does
    /// not fit on the card). Cached for 32 ms so hot allocation/upload loops
    /// avoid redundant DXGI kernel queries.
    pub(crate) fn video_memory(&self) -> Option<[u64; 4]> {
        const TTL_MS: u64 = 32;
        let now = now_ms();
        {
            let cache = self.video_memory_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((at, info)) = *cache
                && now.saturating_sub(at) < TTL_MS
            {
                return Some(info);
            }
        }
        self.video_memory_fresh()
    }

    /// Uncached `QueryVideoMemoryInfo` query (also refreshes the short-lived cache).
    pub(crate) fn video_memory_fresh(&self) -> Option<[u64; 4]> {
        let adapter = self.adapter.as_ref()?;
        let mut own = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        let mut shared = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        // SAFETY: plain queries that fill our structures.
        unsafe {
            adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut own)
                .ok()?;
            adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &mut shared)
                .ok()?;
        }
        // The card's budget moved by 256 MB or more since the last look:
        // said at once, with what was in use at the last look, so the log
        // has the moment. (It fell from 11,242 MB to some 10,300 MB with
        // the first world frame in runs 179 to 185, and the memory line,
        // seconds later, was the first to show it. We reserve nothing
        // and make the swap chain once, at the start.)
        static LAST: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];
        let now = [own.Budget, own.CurrentUsage, shared.CurrentUsage];
        let last = [0, 1, 2].map(|i| LAST[i].swap(now[i], Ordering::Relaxed));
        if last[0] != 0 && last[0].abs_diff(own.Budget) >= (256u64 << 20) {
            tracing::info!(
                "the system changed the budget of the card's memory from {} MB to {} MB (frame {}); at the last look {} MB of the card's and {} MB of the PC's shared memory were in use",
                last[0] >> 20,
                own.Budget >> 20,
                crate::frame::current(),
                last[1] >> 20,
                last[2] >> 20
            );
            self.log_video_memory("right after that change");
        }
        let budget = own.Budget.saturating_sub(crate::streamline::framegen_reserve(own.Budget));
        let budget = budget.saturating_sub(crate::streamline::dlss_shed_bytes()).max(budget / 2);
        let result = [budget, own.CurrentUsage, shared.Budget, shared.CurrentUsage];
        *self.video_memory_cache.lock().unwrap_or_else(|e| e.into_inner()) = Some((now_ms(), result));
        Some(result)
    }

    /// Both of the system's memory groups for this process, in bytes: for
    /// the card's own memory and then for the PC's memory shared with the
    /// card, the budget, the use, what could still be reserved and what
    /// is reserved (the layer reserves none).
    pub(crate) fn video_memory_groups(&self) -> Option<[[u64; 4]; 2]> {
        let adapter = self.adapter.as_ref()?;
        let mut own = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        let mut shared = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        // SAFETY: plain queries that fill our structures.
        unsafe {
            adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut own)
                .ok()?;
            adapter
                .QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, &mut shared)
                .ok()?;
        }
        let all = |m: &DXGI_QUERY_VIDEO_MEMORY_INFO| {
            [m.Budget, m.CurrentUsage, m.AvailableForReservation, m.CurrentReservation]
        };
        Some([all(&own), all(&shared)])
    }

    /// Logs [`Self::video_memory_groups`], with `when` it is said.
    pub(crate) fn log_video_memory(&self, when: &str) {
        let Some([own, shared]) = self.video_memory_groups() else {
            return;
        };
        tracing::info!(
            "video memory as the system counts it, {}: the card's own: budget {} MB, in use {} MB, {} MB could still be reserved, {} MB reserved; the PC's shared with the card: budget {} MB, in use {} MB, {} MB could still be reserved, {} MB reserved (the layer reserves none)",
            when,
            own[0] >> 20,
            own[1] >> 20,
            own[2] >> 20,
            own[3] >> 20,
            shared[0] >> 20,
            shared[1] >> 20,
            shared[2] >> 20,
            shared[3] >> 20
        );
    }

    /// A buffer in system memory that the CPU maps (write-back, so reading
    /// it is fast too) and shaders read and write: for host copies of title
    /// memory that shaders write, which upload memory cannot be. Starts in
    /// the common state (buffers move out of it implicitly).
    pub(crate) fn shared_buffer(&self, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
        if size == crate::ahead::SIZE
            && let Some(made) = crate::ahead::shared()
        {
            return Some(made);
        }
        self.shared_buffer_now(size)
    }

    /// [`Host::shared_buffer`], made now.
    pub(crate) fn shared_buffer_now(&self, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
        if let Some(made) = crate::pooled::alloc_pooled_shared(self, size) {
            return Some(made);
        }
        MADE[2].fetch_add(1, Ordering::Relaxed);
        MADE[3].fetch_add(size, Ordering::Relaxed);
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_CUSTOM,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
            MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(1),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        let mut data = std::ptr::null_mut();
        // SAFETY: plain creation and mapping of a CPU-visible buffer.
        let made = unsafe {
            self.device
                .CreateCommittedResource(
                    &heap,
                    not_resident(),
                    &desc,
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut buffer,
                )
                .and_then(|()| {
                    let b = buffer.as_ref().ok_or_else(windows::core::Error::empty)?;
                    resident(&self.device, b)?;
                    mapped(&self.device)?;
                    b.Map(0, None, Some(&mut data))
                })
        };
        #[cfg(feature = "diagnostics")]
        if made.is_ok()
            && let Some(b) = &buffer
        {
            crate::book::made(b, || "a shared buffer".into());
        }
        match made {
            Ok(()) => {
                // Shared staging is the PC's memory: the first thing WDDM may
                // move out of the card's share (`VICTORY_RESIDENCY_TIERS`).
                if let Some(b) = &buffer {
                    crate::residency_priority::set_resource(&self.device, b, crate::residency_priority::Priority::Low);
                }
                Some((buffer?, data.cast()))
            }
            Err(e) => {
                tracing::warn!(error = %e, size, "no shared buffer");
                None
            }
        }
    }

    /// Whether buffers can lie in the card's memory and be mapped by the CPU
    /// (`D3D12_HEAP_TYPE_GPU_UPLOAD`: a resizable BAR, and a system and driver
    /// that offer it; or NVAPI CPU-visible VRAM, `VICTORY_CVV=1`); logged once.
    pub(crate) fn mapped_card_memory(&self) -> bool {
        mapped_card_backend(&self.device).is_some()
    }

    /// A buffer in the card's own memory that the CPU maps, shaders read and
    /// (with `written`) may write. The CPU should only write it: a read of the
    /// mapping crosses the bus a few bytes at a time.
    pub(crate) fn mapped_card_buffer(&self, size: u64, written: bool) -> Option<(ID3D12Resource, *mut u8)> {
        let backend = mapped_card_backend(&self.device)?;
        MADE[4].fetch_add(1, Ordering::Relaxed);
        MADE[5].fetch_add(size, Ordering::Relaxed);
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(1),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: if written {
                D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS
            } else {
                D3D12_RESOURCE_FLAG_NONE
            },
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        let mut data = std::ptr::null_mut();
        let made = match backend {
            MappedCard::GpuUpload => {
                let heap = D3D12_HEAP_PROPERTIES {
                    Type: D3D12_HEAP_TYPE_GPU_UPLOAD,
                    ..Default::default()
                };
                // SAFETY: plain creation and mapping of a CPU-visible buffer.
                unsafe {
                    self.device
                        .CreateCommittedResource(
                            &heap,
                            not_resident(),
                            &desc,
                            D3D12_RESOURCE_STATE_COMMON,
                            None,
                            &mut buffer,
                        )
                        .and_then(|()| {
                            let b = buffer.as_ref().ok_or_else(windows::core::Error::empty)?;
                            resident(&self.device, b)?;
                            mapped(&self.device)?;
                            b.Map(0, None, Some(&mut data))
                        })
                }
            }
            MappedCard::Cvv => {
                // An NVAPI CVV heap (`CUSTOM` + `WRITE_COMBINE` + `L0`,
                // `ALLOW_ONLY_BUFFERS`): the buffer is placed over it, and the
                // heap is attached to the buffer so it lives as long as it.
                let heap = match crate::nvapi::create_cpu_visible_heap(&self.device, size) {
                    Ok(heap) => heap,
                    Err(e) => {
                        tracing::warn!(error = %e, size, "no buffer in card memory the CPU maps");
                        return None;
                    }
                };
                // CPU-visible VRAM: above the streamed textures, below the
                // render targets (`VICTORY_RESIDENCY_TIERS`).
                crate::residency_priority::set_heap(
                    &self.device,
                    &heap,
                    crate::residency_priority::Priority::Elevated,
                );
                // SAFETY: a buffer over a live heap of ours from offset 0 (64
                // KiB aligned); the heap's reference is attached to the buffer
                // below, and the mapping lives as long as the buffer.
                unsafe {
                    self.device
                        .CreatePlacedResource(&heap, 0, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut buffer)
                        .and_then(|()| {
                            let b = buffer.as_ref().ok_or_else(windows::core::Error::empty)?;
                            let heap_unk = heap.cast::<windows::core::IUnknown>()?;
                            b.SetPrivateDataInterface(&CVV_HEAP_KEY, &heap_unk)?;
                            resident(&self.device, b)?;
                            mapped(&self.device)?;
                            b.Map(0, None, Some(&mut data))
                        })
                }
            }
        };
        match made {
            Ok(()) => Some((buffer?, data.cast())),
            Err(e) => {
                tracing::warn!(error = %e, size, "no buffer in card memory the CPU maps");
                None
            }
        }
    }

    /// Records a prelude list copying dirty 4 KiB pages of `DEFAULT` VRAM
    /// metadata tables (`SLOT_STRIDES`, `SLOT_VIEW_ADDRESSES`) when needed.
    fn record_card_tables_prelude(
        &self,
    ) -> Option<(ID3D12CommandList, Prelude, Vec<std::sync::Arc<crate::descriptor::host::CardTable>>)> {
        if !crate::descriptor::host::card_tables_dirty() {
            return None;
        }
        // SAFETY: plain fence query.
        let completed = unsafe { self.fence.GetCompletedValue() };
        let prelude = {
            let mut pool = self.card_table_preludes.lock().unwrap_or_else(|e| e.into_inner());
            pool.iter()
                .position(|(fence, _, _)| *fence <= completed)
                .map(|i| {
                    let (_, prelude, _) = pool.swap_remove(i);
                    prelude
                })
        }
        .or_else(|| self.make_prelude())?;
        let (allocator, list) = &prelude;
        // SAFETY: `prelude` is not executing on the GPU (`fence <= completed`
        // or freshly created).
        let recorded = unsafe {
            allocator
                .Reset()
                .and_then(|()| list.Reset(allocator, None))
                .and_then(|()| {
                    let tables = crate::descriptor::host::sync_card_tables(list);
                    list.Close()?;
                    if tables.is_empty() {
                        Ok(None)
                    } else {
                        let cmd: ID3D12CommandList = list.cast()?;
                        Ok(Some((cmd, tables)))
                    }
                })
        };
        match recorded {
            Ok(Some((cmd, tables))) => Some((cmd, prelude, tables)),
            Ok(None) => {
                self.return_card_tables_prelude(0, prelude, Vec::new());
                None
            }
            Err(e) => {
                tracing::warn!(error = %e, "card metadata table sync prelude failed");
                None
            }
        }
    }

    fn return_card_tables_prelude(
        &self,
        fence: u64,
        prelude: Prelude,
        tables: Vec<std::sync::Arc<crate::descriptor::host::CardTable>>,
    ) {
        let mut pool = self.card_table_preludes.lock().unwrap_or_else(|e| e.into_inner());
        if fence == 0 {
            pool.push((0, prelude, Vec::new()));
        } else {
            pool.push((fence, prelude, tables));
        }
    }

    /// Records all deferred state/upload preludes and `card_steps` copy lists of
    /// a published submission (`VICTORY_SPLIT_SEND=1`) on [`sender`] sequentially
    /// into ONE fence-tracked `ID3D12CommandAllocator`, inserting each closed
    /// command list into `lists[slot_idx]`.
    fn record_send_preludes(
        &self,
        lists: &mut [Option<ID3D12CommandList>],
        preludes: &mut Vec<(usize, SendWork)>,
    ) -> Option<SendPreludeBundle> {
        if preludes.is_empty() {
            return None;
        }
        let preludes = std::mem::take(preludes);
        // SAFETY: plain fence query.
        let completed = unsafe { self.fence.GetCompletedValue() };
        let mut bundle = {
            let mut pool = self.send_preludes.lock().unwrap_or_else(|e| e.into_inner());
            pool.iter()
                .position(|b| b.fence <= completed)
                .map(|i| pool.swap_remove(i))
        }
        .unwrap_or_else(|| {
            // SAFETY: plain D3D12 allocator creation.
            let allocator: ID3D12CommandAllocator = unsafe {
                self.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
            }
            .unwrap_or_else(|e| fail(format_args!("no host allocator for send preludes ({e})")));
            SendPreludeBundle {
                fence: 0,
                allocator,
                lists: Vec::new(),
                plans: Vec::new(),
            }
        });
        bundle.plans.clear();
        // SAFETY: `bundle.fence <= completed` (or freshly created), so no command
        // list recorded on `bundle.allocator` is still executing on the GPU.
        if let Err(e) = unsafe { bundle.allocator.Reset() } {
            fail(format_args!("a send prelude allocator did not reset ({e})"));
        }
        bundle.plans.reserve(preludes.len());
        let record_work = |list: &ID3D12GraphicsCommandList, work: &SendWork| match work {
            SendWork::Prelude(plan) => {
                // SAFETY: `list` is open; `plan` owns all referenced COM resources.
                unsafe { record_prelude_into(list, plan) };
            }
            SendWork::CardSteps(plan) => card_steps::record_plan(list, plan),
        };
        for (idx, (slot_idx, work)) in preludes.into_iter().enumerate() {
            let cmd = if idx < bundle.lists.len() {
                let list = &bundle.lists[idx];
                // SAFETY: `bundle.allocator` was just reset; lists are recorded
                // strictly sequentially on `sender`, one open at a time.
                let recorded = unsafe {
                    list.Reset(&bundle.allocator, None).and_then(|()| {
                        record_work(list, &work);
                        list.Close()
                    })
                };
                if let Err(e) = recorded {
                    fail(format_args!("a send prelude list did not record ({e})"));
                }
                list.cast().ok()
            } else {
                // SAFETY: `CreateCommandList` returns an open command list on
                // `bundle.allocator`; no other list on this allocator is open.
                let list: ID3D12GraphicsCommandList = unsafe {
                    self.device
                        .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &bundle.allocator, None)
                }
                .unwrap_or_else(|e| fail(format_args!("no host list for a send prelude ({e})")));
                LISTS[1].fetch_add(1, Ordering::Relaxed);
                // SAFETY: `list` is open; `work` owns all referenced COM resources.
                let recorded = unsafe {
                    record_work(&list, &work);
                    list.Close()
                };
                if let Err(e) = recorded {
                    fail(format_args!("a newly created send prelude list did not close ({e})"));
                }
                let cmd = list.cast().ok();
                bundle.lists.push(list);
                cmd
            };
            lists[slot_idx] = cmd;
            bundle.plans.push(work);
        }
        Some(bundle)
    }

    fn return_send_preludes(&self, fence: u64, mut bundle: SendPreludeBundle) {
        bundle.fence = fence;
        self.send_preludes.lock().unwrap_or_else(|e| e.into_inner()).push(bundle);
    }

    /// A device-local read-only SRV buffer starting in shader-resource state
    /// (D3D12 zero-initializes committed `DEFAULT` heap buffers).
    pub(crate) fn default_srv_buffer(&self, size: u64) -> Option<ID3D12Resource> {
        MADE[4].fetch_add(1, Ordering::Relaxed);
        MADE[5].fetch_add(size, Ordering::Relaxed);
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(1),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_NONE,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        let state = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE
            | D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE;
        // SAFETY: plain creation of a device-local SRV buffer.
        let made = unsafe {
            self.device.CreateCommittedResource(
                &heap,
                not_resident(),
                &desc,
                state,
                None,
                &mut buffer,
            )
        };
        let made = made
            .and_then(|()| buffer.as_ref().map_or(Ok(()), |b| resident(&self.device, b)))
            .and_then(|()| mapped(&self.device));
        match made {
            Ok(()) => buffer,
            Err(e) => {
                tracing::warn!(error = %e, size, "no device-local SRV buffer");
                None
            }
        }
    }

    /// A device-local buffer shaders may write (unordered access) and indirect
    /// execution may read, starting in the common state.
    pub(crate) fn uav_buffer(&self, size: u64) -> Option<ID3D12Resource> {
        if size == crate::ahead::SIZE
            && let Some(made) = crate::ahead::card_if_ready()
        {
            return Some(made);
        }
        self.uav_buffer_now(size)
    }

    /// [`Host::uav_buffer`], made now.
    pub(crate) fn uav_buffer_now(&self, size: u64) -> Option<ID3D12Resource> {
        if let Some(made) = crate::pooled::alloc_pooled_card(self, size) {
            return Some(made);
        }
        MADE[4].fetch_add(1, Ordering::Relaxed);
        MADE[5].fetch_add(size, Ordering::Relaxed);
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(1),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        // SAFETY: plain creation of a device-local buffer.
        let made = unsafe {
            self.device.CreateCommittedResource(
                &heap,
                not_resident(),
                &desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut buffer,
            )
        };
        #[cfg(feature = "diagnostics")]
        if let Some(b) = &buffer {
            crate::book::made(b, || "an unordered access buffer".into());
        }
        let made = made.and_then(|()| buffer.as_ref().map_or(Ok(()), |b| resident(&self.device, b))).and_then(|()| mapped(&self.device));
        match made {
            Ok(()) => buffer,
            Err(e) => {
                tracing::warn!(error = %e, size, "no unordered-access buffer");
                None
            }
        }
    }

    /// A device-local UAV buffer for DXR acceleration structures or build
    /// scratch/staging, created directly in `state` and aligned to 256 bytes.
    pub(crate) fn rt_buffer(&self, size: u64, state: D3D12_RESOURCE_STATES) -> Option<ID3D12Resource> {
        let width = size.max(256).next_multiple_of(256);
        MADE[4].fetch_add(1, Ordering::Relaxed);
        MADE[5].fetch_add(width, Ordering::Relaxed);
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: width,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        // SAFETY: plain creation of a device-local buffer for ray tracing.
        let made = unsafe {
            self.device.CreateCommittedResource(
                &heap,
                not_resident(),
                &desc,
                state,
                None,
                &mut buffer,
            )
        };
        #[cfg(feature = "diagnostics")]
        if let Some(b) = &buffer {
            crate::book::made(b, || "a ray-tracing buffer".into());
        }
        let made = made
            .and_then(|()| buffer.as_ref().map_or(Ok(()), |b| resident(&self.device, b)))
            .and_then(|()| mapped(&self.device));
        match made {
            Ok(()) => buffer,
            Err(e) => {
                tracing::warn!(error = %e, size = width, "no ray-tracing buffer");
                None
            }
        }
    }

    /// Creates up to `shared_count` CPU-mapped shared buffers and `card_count`
    /// device-local UAV buffers of `size` bytes, making the entire batch
    /// resident in a single `MakeResident` call and mapped in a single
    /// [`mapped`] copy-queue fence wait.
    pub(crate) fn ahead_buffers_batch(
        &self,
        size: u64,
        shared_count: usize,
        card_count: usize,
    ) -> (Vec<(ID3D12Resource, *mut u8)>, Vec<ID3D12Resource>) {
        if shared_count == 0 && card_count == 0 {
            return (Vec::new(), Vec::new());
        }
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(1),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        let shared_heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_CUSTOM,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
            MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
            ..Default::default()
        };
        let card_heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let mut raw_shared = Vec::with_capacity(shared_count);
        let mut raw_card = Vec::with_capacity(card_count);
        let mut pageables: Vec<ID3D12Pageable> = Vec::with_capacity(shared_count + card_count);
        for _ in 0..shared_count {
            let mut buffer: Option<ID3D12Resource> = None;
            // SAFETY: plain committed buffer creation.
            let res = unsafe {
                self.device.CreateCommittedResource(
                    &shared_heap,
                    not_resident(),
                    &desc,
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut buffer,
                )
            };
            match (res, buffer) {
                (Ok(()), Some(b)) => {
                    if let Ok(p) = b.cast::<ID3D12Pageable>() {
                        pageables.push(p);
                        raw_shared.push(b);
                    }
                }
                (Err(e), _) => {
                    tracing::warn!(error = %e, size, "no shared buffer in batch");
                    break;
                }
                _ => break,
            }
        }
        for _ in 0..card_count {
            let mut buffer: Option<ID3D12Resource> = None;
            // SAFETY: plain committed buffer creation.
            let res = unsafe {
                self.device.CreateCommittedResource(
                    &card_heap,
                    not_resident(),
                    &desc,
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut buffer,
                )
            };
            match (res, buffer) {
                (Ok(()), Some(b)) => {
                    if let Ok(p) = b.cast::<ID3D12Pageable>() {
                        pageables.push(p);
                        raw_card.push(b);
                    }
                }
                (Err(e), _) => {
                    tracing::warn!(error = %e, size, "no unordered-access buffer in batch");
                    break;
                }
                _ => break,
            }
        }
        if pageables.is_empty() {
            return (Vec::new(), Vec::new());
        }
        if let Err(e) = resident_batch(&self.device, &pageables).and_then(|()| mapped(&self.device)) {
            tracing::warn!(error = %e, count = pageables.len(), size, "ahead buffer batch residency failed");
            return (Vec::new(), Vec::new());
        }
        let mut mapped_shared = Vec::with_capacity(raw_shared.len());
        for b in raw_shared {
            let mut data = std::ptr::null_mut();
            // SAFETY: CPU-visible L0 shared buffer just made resident and mapped.
            if unsafe { b.Map(0, None, Some(&mut data)) }.is_ok() {
                MADE[2].fetch_add(1, Ordering::Relaxed);
                MADE[3].fetch_add(size, Ordering::Relaxed);
                #[cfg(feature = "diagnostics")]
                crate::book::made(&b, || "a shared buffer".into());
                mapped_shared.push((b, data.cast()));
            }
        }
        if !raw_card.is_empty() {
            MADE[4].fetch_add(raw_card.len() as u64, Ordering::Relaxed);
            MADE[5].fetch_add(size * raw_card.len() as u64, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            for b in &raw_card {
                crate::book::made(b, || "an unordered access buffer".into());
            }
        }
        (mapped_shared, raw_card)
    }
}

/// For adapters without device-removed data (the software one): the last
/// commands each list of the failed submission noted (diagnostics, with
/// `VICTORY_D3D12_DRED`).
fn last_notes(runs: &[&HostList]) -> String {
    #[cfg(feature = "diagnostics")]
    {
        let mut text = String::new();
        for (i, r) in runs.iter().enumerate() {
            let notes = r.notes.lock().unwrap_or_else(|e| e.into_inner());
            for (n, _) in notes.iter().rev().take(6).rev() {
                text.push_str(&format!("; list {i} of {}, of its {}: {n}", runs.len(), notes.len()));
            }
        }
        text
    }
    #[cfg(not(feature = "diagnostics"))]
    {
        let _ = runs;
        String::new()
    }
}

/// Where the faulting address `va` lies against a range `(start, bytes)` a
/// command reads (diagnostics).
#[cfg(feature = "diagnostics")]
fn fault_in(va: u64, (start, bytes): (u64, u64)) -> String {
    let end = start + bytes;
    if va < start {
        format!(" (fault {:#x} below its source)", start - va)
    } else if va < end {
        format!(" (fault at source +{:#x})", va - start)
    } else {
        format!(" (fault {:#x} past its source's end)", va - end)
    }
}

/// The commands that may have been running where a list stopped at
/// command `done`: those between the barriers around it (work between
/// barriers overlaps on the GPU), by kind, and what the markers just
/// before them say (`HostList::note_op`: diagnostics builds with
/// device-removed data on).
/// For a list that stopped at command `done`: what the indirect executions
/// there ran, from the one before it to the next barrier (four at most), and
/// what the heap slots their user data names hold now.
#[cfg(feature = "diagnostics")]
fn indirects_around(history: &[D3D12_AUTO_BREADCRUMB_OP], done: usize, all: &indirects::Shared) -> String {
    let indirect = |op: &D3D12_AUTO_BREADCRUMB_OP| *op == D3D12_AUTO_BREADCRUMB_OP_EXECUTEINDIRECT;
    let all = all.lock().unwrap_or_else(|e| e.into_inner());
    let mut text = String::new();
    let mut shown = 0;
    let mesh = |op: &D3D12_AUTO_BREADCRUMB_OP| *op == D3D12_AUTO_BREADCRUMB_OP_DISPATCHMESH;
    for (at, op) in history.iter().enumerate().skip(done.saturating_sub(1)) {
        if shown == 4 || (at > done && *op == D3D12_AUTO_BREADCRUMB_OP_RESOURCEBARRIER) {
            break;
        }
        if !indirect(op) && !mesh(op) {
            continue;
        }
        shown += 1;
        let direct = mesh(op);
        let nth = if direct { indirects::before(history, at, mesh) } else { indirects::before(history, at, indirect) };
        let Some((what, words)) = all.nth(nth, direct) else {
            continue;
        };
        text.push_str(&format!("; command {at} ran {what}"));
        for (word, slot, what) in crate::descriptor::host::describe_slots(words) {
            text.push_str(&format!(", word {word} slot {slot}: {what}"));
        }
    }
    text
}

pub(crate) fn in_card_heap(texture: &ID3D12Resource) -> bool {
    let mut props = D3D12_HEAP_PROPERTIES::default();
    // SAFETY: a plain query into a struct of ours.
    unsafe { texture.GetHeapProperties(Some(&raw mut props), None) }
        .is_ok_and(|()| props.Type == D3D12_HEAP_TYPE_DEFAULT)
        && crate::pool::pooled(texture)
}

fn in_flight(history: &[D3D12_AUTO_BREADCRUMB_OP], markers: &[(u32, String)], done: usize) -> String {
    let barrier = |op: &D3D12_AUTO_BREADCRUMB_OP| *op == D3D12_AUTO_BREADCRUMB_OP_RESOURCEBARRIER;
    let from = history[..done].iter().rposition(barrier).map_or(0, |b| b + 1);
    let to = history[done..]
        .iter()
        .position(barrier)
        .map_or(history.len(), |b| (done + b).max(done + 1));
    let mut text = format!(", commands {from}..{to} between its barriers:");
    let mut shown = 0;
    // From just before the command the GPU had not finished: the first
    // twelve after the barrier named draws long done when a list of 79
    // mesh draws stopped at its 45th (run 41).
    for i in from.max(done.saturating_sub(4))..to {
        let op = history[i];
        if op == D3D12_AUTO_BREADCRUMB_OP_SETMARKER || shown == 12 {
            continue;
        }
        shown += 1;
        let marker = i
            .checked_sub(1)
            .filter(|&m| history[m] == D3D12_AUTO_BREADCRUMB_OP_SETMARKER)
            .and_then(|m| markers.iter().find(|(at, _)| *at as usize == m))
            .map_or("no marker", |(_, s)| s.as_str());
        text.push_str(&format!("; command {i} (op {}): {marker}", op.0));
    }
    text
}

struct DefragCounter {
    gpu: ID3D12Resource,
    upload: ID3D12Resource,
    readback: ID3D12Resource,
    va: u64,
    /// The zeroing copy has been recorded on some list.
    armed: bool,
}

static DEFRAG_COUNTER: Mutex<Option<DefragCounter>> = Mutex::new(None);

fn defrag_buffer(
    device: &ID3D12Device,
    kind: D3D12_HEAP_TYPE,
    flags: D3D12_RESOURCE_FLAGS,
    state: D3D12_RESOURCE_STATES,
) -> windows::core::Result<ID3D12Resource> {
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: a 16-byte buffer. The caller keeps it.
    unsafe {
        device.CreateCommittedResource(
            &D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() },
            D3D12_HEAP_FLAG_NONE,
            &D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: 16,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                Flags: flags,
                ..Default::default()
            },
            state,
            None,
            &mut made,
        )?;
    }
    made.ok_or_else(windows::core::Error::empty)
}

/// The face-relocation counter buffer. The first list to bind it copies zeros
/// in before the dispatch, on that same list.
pub(crate) fn bind_defrag_counter(list: &ID3D12GraphicsCommandList) -> Option<u64> {
    let host = host()?;
    let mut slot = DEFRAG_COUNTER.lock().unwrap_or_else(|e| e.into_inner());
    if slot.is_none() {
        let gpu = defrag_buffer(
            &host.device,
            D3D12_HEAP_TYPE_DEFAULT,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )
        .ok()?;
        let upload = defrag_buffer(
            &host.device,
            D3D12_HEAP_TYPE_UPLOAD,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_GENERIC_READ,
        )
        .ok()?;
        let readback = defrag_buffer(
            &host.device,
            D3D12_HEAP_TYPE_READBACK,
            D3D12_RESOURCE_FLAG_NONE,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )
        .ok()?;
        // SAFETY: the upload mapping covers the 16 bytes just created.
        unsafe {
            let mut data = std::ptr::null_mut();
            upload.Map(0, None, Some(&mut data)).ok()?;
            std::ptr::write_bytes(data, 0, 16);
            upload.Unmap(0, None);
        }
        let va = unsafe { gpu.GetGPUVirtualAddress() };
        *slot = Some(DefragCounter { gpu, upload, readback, va, armed: false });
    }
    let counter = slot.as_mut()?;
    if !counter.armed {
        // SAFETY: the list is open and records this before the dispatch that adds.
        unsafe {
            list.CopyBufferRegion(&counter.gpu, 0, &counter.upload, 0, 16);
            list.ResourceBarrier(&[transition(
                &counter.gpu,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            )]);
        }
        counter.armed = true;
    }
    Some(counter.va)
}

/// Reads the face-relocation counters after the queue has finished what it
/// already submitted, and logs them with the host's dispatch counts.
pub fn log_defrag_counters() {
    let (dispatches, groups, indirect) = crate::draw::defrag_counts();
    let sites = victory_shader::emit::defrag_meet_sites();
    let (lds_reads, lds_writes) = victory_shader::emit::defrag_lds_sites();
    let Some(host) = host() else {
        tracing::info!(
            dispatches,
            groups,
            indirect,
            sites,
            lds_reads,
            lds_writes,
            "CS_DefragHeap_ComputeRelocations counters, no device to read the waits"
        );
        return;
    };
    let read = host.read_defrag_counters();
    let (meetings, polls, atomics) = read.unwrap_or((0, 0, 0));
    let per_group = if groups == 0 { 0.0 } else { meetings as f64 / groups as f64 };
    let per_meet = if meetings == 0 { 0.0 } else { polls as f64 / meetings as f64 };
    tracing::info!(
        dispatches,
        groups,
        indirect,
        sites,
        lds_reads,
        lds_writes,
        meetings,
        wait_iterations = polls,
        wait_atomics = atomics,
        meetings_per_group = format!("{per_group:.2}"),
        iterations_per_meeting = format!("{per_meet:.2}"),
        "CS_DefragHeap_ComputeRelocations counters"
    );
}

impl Host {
    fn read_defrag_counters(&self) -> Option<(u64, u64, u64)> {
        let slot = DEFRAG_COUNTER.lock().unwrap_or_else(|e| e.into_inner());
        let counter = slot.as_ref()?;
        if !counter.armed {
            return Some((0, 0, 0));
        }
        // SAFETY: objects this process owns. The fence waits for the copy.
        unsafe {
            let allocator: ID3D12CommandAllocator = self
                .device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                .ok()?;
            let list: ID3D12GraphicsCommandList = self
                .device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)
                .ok()?;
            list.ResourceBarrier(&[transition(
                &counter.gpu,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            list.CopyBufferRegion(&counter.readback, 0, &counter.gpu, 0, 16);
            list.Close().ok()?;
            self.queue.ExecuteCommandLists(&[Some(list.cast().ok()?)]);
            let fence: ID3D12Fence = self.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()?;
            self.queue.Signal(&fence, 1).ok()?;
            if fence.GetCompletedValue() < 1 {
                let event = CreateEventW(None, false, false, None).ok()?;
                fence.SetEventOnCompletion(1, event).ok()?;
                cardwait::wait(event, "gpu counter readback", || {});
                let _ = windows::Win32::Foundation::CloseHandle(event);
            }
            let mut data = std::ptr::null_mut();
            counter.readback.Map(0, None, Some(&mut data)).ok()?;
            let words = std::slice::from_raw_parts(data as *const u32, 4);
            let out = (u64::from(words[0]), u64::from(words[1]), u64::from(words[2]));
            counter.readback.Unmap(0, None);
            Some(out)
        }
    }
}

pub(crate) fn transition(
    resource: &ID3D12Resource,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                // SAFETY: a borrowed pointer; the barrier never releases it.
                pResource: unsafe { std::mem::transmute_copy(resource) },
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    }
}

/// The device's ray-tracing tier (`D3D12_OPTIONS5.RaytracingTier`), or `None`
/// if the query fails.
pub(crate) fn raytracing_tier(device: &ID3D12Device) -> Option<i32> {
    let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS5::default();
    // SAFETY: valid D3D12 feature query for `D3D12_FEATURE_D3D12_OPTIONS5`.
    let asked = unsafe {
        device.CheckFeatureSupport(
            D3D12_FEATURE_D3D12_OPTIONS5,
            (&raw mut options).cast(),
            size_of_val(&options) as u32,
        )
    };
    asked.is_ok().then_some(options.RaytracingTier.0)
}

/// Whether `tier` satisfies DXR Tier 1.1+ (inline `RayQuery` + Tier 1.1 vertex
/// formats required by C2 HWRT).
pub(crate) fn raytracing_supported(tier: Option<i32>) -> bool {
    tier.is_some_and(|t| t >= D3D12_RAYTRACING_TIER_1_1.0)
}

/// Human-readable name for a `D3D12_RAYTRACING_TIER` value.
pub(crate) fn tier_text(tier: i32) -> &'static str {
    if tier >= D3D12_RAYTRACING_TIER_1_1.0 {
        if tier == D3D12_RAYTRACING_TIER_1_1.0 { "1.1" } else { "1.1+" }
    } else if tier >= D3D12_RAYTRACING_TIER_1_0.0 {
        "1.0"
    } else {
        "none"
    }
}

/// Builds a global UAV barrier (`pResource = None`).
pub(crate) fn uav_barrier_all() -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                pResource: std::mem::ManuallyDrop::new(None),
            }),
        },
    }
}

/// Builds a resource-scoped UAV barrier borrowing `resource`. The caller must
/// keep `resource` alive until `ResourceBarrier` returns (matches [`transition`]).
pub(crate) fn uav_barrier(resource: &ID3D12Resource) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                // SAFETY: a borrowed pointer; the barrier never releases it.
                pResource: unsafe { std::mem::transmute_copy(resource) },
            }),
        },
    }
}

/// Builds deduplicated resource-scoped UAV barriers (by COM pointer identity),
/// preserving first-seen order.
pub(crate) fn scoped_uav_barriers<'a>(
    resources: impl IntoIterator<Item = &'a ID3D12Resource>,
) -> Vec<D3D12_RESOURCE_BARRIER> {
    let mut seen: Vec<*mut std::ffi::c_void> = Vec::new();
    let mut barriers: Vec<D3D12_RESOURCE_BARRIER> = Vec::new();
    for res in resources {
        let raw = res.as_raw();
        if !seen.contains(&raw) {
            seen.push(raw);
            barriers.push(uav_barrier(res));
        }
    }
    barriers
}

/// A window of the given client size, owned by its own message thread.
fn window(width: u32, height: u32) -> windows::core::Result<HWND> {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("victory-window".into())
        .spawn(move || {
            let made = make_window(width, height);
            let ok = made.is_ok();
            let _ = sender.send(made.map(|h| h.0 as usize));
            if ok {
                pump();
            }
        })
        .map_err(|_| windows::core::Error::empty())?;
    let hwnd = receiver
        .recv()
        .map_err(|_| windows::core::Error::empty())??;
    Ok(HWND(hwnd as *mut _))
}

extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: the default handling for our window.
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

fn make_window(width: u32, height: u32) -> windows::core::Result<HWND> {
    const CLASS: PCWSTR = w!("VIctory");
    // SAFETY: registers our class once and creates a window of it.
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            lpszClassName: CLASS,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        };
        RegisterClassExW(&class);
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: width as i32,
            bottom: height as i32,
        };
        AdjustWindowRect(&mut rect, WS_OVERLAPPEDWINDOW, false)?;
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS,
            w!("VIctory"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            rect.right - rect.left,
            rect.bottom - rect.top,
            None,
            None,
            Some(instance.into()),
            None,
        )
    }
}

fn pump() {
    let mut message = MSG::default();
    // SAFETY: the standard message loop of this thread's window.
    unsafe {
        while GetMessageW(&mut message, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

#[cfg(test)]
mod trail {
    /// The trail keeps the newest things, and the report made when the
    /// host device is removed says them and the pipeline library's state
    /// (no card is asked for any of it).
    #[test]
    fn the_removal_report_says_the_newest_things_done() {
        for n in 0..super::TRAIL_MOST + 5 {
            super::trail(|| format!("thing {n} done"));
        }
        let text = super::removal_context();
        assert!(text.contains("the submitting thread was"));
        assert!(text.contains("pipeline library: no call running"));
        assert!(text.contains(&format!("thing {} done", super::TRAIL_MOST + 4)));
        assert!(!text.contains("thing 4 done"), "the oldest entries are dropped");
    }
}

#[cfg(test)]
mod spare {
    use super::{SPARE_KEPT, SPARE_MOST, Spare, spare_limit};

    /// Unset, the limit is as it was: 1 GiB with `keep_freed` on a PC of
    /// more than 32 GB, 128 MiB otherwise. An asked limit wins.
    #[test]
    fn spare_limit_is_as_before_unless_asked() {
        assert_eq!(SPARE_KEPT, 1 << 30);
        assert_eq!(SPARE_MOST, 128 << 20);
        assert_eq!(spare_limit(None, true, false), 1 << 30);
        assert_eq!(spare_limit(None, true, true), 128 << 20);
        assert_eq!(spare_limit(None, false, false), 128 << 20);
        assert_eq!(spare_limit(None, false, true), 128 << 20);
        for (keep, limited) in [(true, false), (true, true), (false, false), (false, true)] {
            assert_eq!(spare_limit(Some(64), keep, limited), 64 << 20);
            assert_eq!(spare_limit(Some(0), keep, limited), 0);
        }
        assert_eq!(spare_limit(Some(u64::MAX), true, false), u64::MAX);
    }

    /// Kept things come back by size, the last given first, and nothing is
    /// kept past the limit.
    #[test]
    fn kept_things_come_back_by_size_within_the_limit() {
        let mut spare: Spare<u32> = Spare::new();
        assert_eq!(spare.take(4), None);
        assert_eq!(spare.give(1, 4, 10), None);
        assert_eq!(spare.give(2, 1, 10), None);
        assert_eq!(spare.give(3, 4, 10), None);
        assert_eq!(spare.bytes, 9);
        // Past the limit: handed back, nothing changes.
        assert_eq!(spare.give(4, 4, 10), Some(4));
        assert_eq!(spare.bytes, 9);
        assert_eq!(spare.take(2), None, "no thing of that size");
        assert_eq!(spare.take(4), Some(3));
        assert_eq!(spare.take(4), Some(1));
        assert_eq!(spare.take(4), None);
        assert_eq!(spare.take(1), Some(2));
        assert_eq!(spare.bytes, 0);
        assert!(spare.kept.is_empty());
    }
}

#[cfg(test)]
mod refresh_tests {
    use super::Batch;
    use crate::shadow::Shadow;
    use std::sync::Arc;
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_WRITE, MEM_COMMIT, MEM_RESERVE, MapViewOfFile, PAGE_READWRITE,
        VirtualAlloc,
    };

    const PAGE: usize = 64 << 10;
    const MEM_WRITE_WATCH: u32 = 0x20_0000;

    /// Title memory for the tests (never given back: copies of it stay in
    /// the guards): write-watched, or a view of a section.
    fn title(len: usize, view: bool) -> usize {
        // SAFETY: plain allocations.
        let at = unsafe {
            if view {
                let section =
                    CreateFileMappingW(-1isize as _, std::ptr::null(), PAGE_READWRITE, 0, len as u32, std::ptr::null());
                let at = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, len).Value as usize;
                // As the runtime tells of it.
                crate::title_memory_section(section as usize, len as u64, true);
                crate::title_memory_remapped(at, len);
                crate::title_memory_view(at, len, section as usize, 0);
                at
            } else {
                VirtualAlloc(std::ptr::null(), len, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE) as usize
            }
        };
        assert_ne!(at, 0);
        at
    }

    /// Title memory of `blocks` pages in a placeholder, one view to a page,
    /// and every fourth page not there: as a title that streams has it.
    fn with_holes(blocks: usize) -> usize {
        use windows_sys::Win32::System::Memory::{
            MEM_PRESERVE_PLACEHOLDER, MEM_RELEASE, MEM_REPLACE_PLACEHOLDER, MEM_RESERVE_PLACEHOLDER, MapViewOfFile3, PAGE_NOACCESS,
            VirtualAlloc2, VirtualFree,
        };
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        // SAFETY: a placeholder and a section of our own.
        unsafe {
            let at = VirtualAlloc2(
                GetCurrentProcess(),
                std::ptr::null(),
                blocks * PAGE,
                MEM_RESERVE | MEM_RESERVE_PLACEHOLDER,
                PAGE_NOACCESS,
                std::ptr::null_mut(),
                0,
            ) as usize;
            assert_ne!(at, 0);
            let len = blocks * PAGE;
            let section =
                CreateFileMappingW(-1isize as _, std::ptr::null(), PAGE_READWRITE, (len >> 32) as u32, len as u32, std::ptr::null());
            for block in (0..blocks).filter(|b| b % 4 != 3) {
                let to = at + block * PAGE;
                VirtualFree(to as *mut _, PAGE, MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER);
                let view = MapViewOfFile3(
                    section,
                    GetCurrentProcess(),
                    to as *const _,
                    (block * PAGE) as u64,
                    PAGE,
                    MEM_REPLACE_PLACEHOLDER,
                    PAGE_READWRITE,
                    std::ptr::null_mut(),
                    0,
                );
                assert_eq!(view.Value as usize, to);
                crate::title_memory_remapped(to, PAGE);
            }
            at
        }
    }

    fn memory(len: usize) -> *mut u8 {
        // SAFETY: a plain allocation.
        unsafe { VirtualAlloc(std::ptr::null(), len, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE).cast() }
    }

    struct Random(u64);

    impl Random {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 11) as usize % n
        }
    }

    /// Prepares as a submission does: one asking for all the ranges, the
    /// refreshes in several flushes, the asking's end.
    fn submission(ranges: &[(Arc<Shadow>, usize, usize)], flushes: usize) {
        // One at a time, as submissions are.
        static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        let asked: Vec<(usize, usize)> = ranges.iter().filter(|r| !r.0.unwatched()).map(|r| (r.1, r.1 + r.2)).collect();
        crate::watch::ask_once(&asked);
        let mut batch = Batch::default();
        for part in ranges.chunks(ranges.len().div_ceil(flushes).max(1)) {
            for (shadow, at, len) in part {
                batch.add(shadow, *at, *len);
            }
            batch.flush();
        }
        crate::watch::ask_once_end();
    }

    /// Whatever is written where, by the title or by us, and whichever
    /// copies (of both kinds of memory, over one another, none on a page
    /// line) are refreshed in which ranges: a refreshed range holds what
    /// title memory holds.
    #[test]
    fn refreshed_ranges_hold_title_memory() {
        // SAFETY (all blocks): title memory and copies of the test's own,
        // written by this thread and, in `Batch::flush`, by the threads that
        // refresh, which are done when it returns.
        let mut random = Random(0x1234_5678_9ABC_DEF1);
        const LEN: usize = 24 * PAGE;
        let regions = [title(LEN, false), title(LEN, true)];
        let mut copies = Vec::new();
        for &region in &regions {
            for (from, to) in [(0, LEN), (100, LEN - 5000), (3 * PAGE + 777, 9 * PAGE + 10), (8 * PAGE, 8 * PAGE + 300), (PAGE, 20 * PAGE)] {
                let data = memory(to - from);
                copies.push((Shadow::unbacked((region + from) as u64, data, (to - from) as u64, false), data));
            }
        }
        let byte = |at: usize| unsafe { (at as *const u8).read_volatile() };
        for round in 0..600 {
            for _ in 0..random.below(4) {
                let at = regions[random.below(2)] + random.below(LEN - 64);
                let n = 1 + random.below(60);
                if random.below(3) == 0 {
                    // What shaders wrote.
                    let was: Vec<u8> = (0..n).map(|i| byte(at + i)).collect();
                    let now: Vec<u8> = was.iter().map(|b| if random.below(2) == 0 { *b } else { random.below(256) as u8 }).collect();
                    Shadow::put(at, &was, &now);
                    assert!(now.iter().enumerate().all(|(i, &b)| byte(at + i) == b), "not put");
                    continue;
                }
                for i in 0..n {
                    unsafe { ((at + i) as *mut u8).write_volatile(random.below(256) as u8) };
                }
            }
            let mut ranges = Vec::new();
            for (shadow, _) in &copies {
                if random.below(3) == 0 {
                    continue;
                }
                let (start, len) = shadow.span();
                let (start, len) = (start as usize, len as usize);
                // Often the range of the time before, as a list's is.
                let from = if random.below(2) == 0 { 0 } else { random.below(len) };
                let n = if random.below(2) == 0 { len - from } else { 1 + random.below(len - from) };
                ranges.push((shadow.clone(), start + from, n));
            }
            if ranges.is_empty() {
                continue;
            }
            let flushes = 1 + random.below(3);
            submission(&ranges, flushes);
            for (shadow, at, n) in &ranges {
                let data = copies.iter().find(|c| Arc::ptr_eq(&c.0, shadow)).unwrap().1;
                let start = shadow.span().0 as usize;
                let same = unsafe {
                    std::slice::from_raw_parts(*at as *const u8, *n) == std::slice::from_raw_parts(data.add(at - start), *n)
                };
                assert!(same, "round {round}: {at:#x}+{n:#x} of a copy at {start:#x}; first byte {}", byte(*at));
            }
        }
    }

    /// A copy in the card's memory, with the card's side and the sends to it
    /// played by the test.
    struct Carded {
        shadow: Arc<Shadow>,
        data: usize,
        start: usize,
        len: usize,
        /// The last send, the last send every fetch to come is behind, and
        /// the card's bytes: the queue's order is the order it is locked in.
        card: std::sync::Mutex<(u64, u64, Vec<u8>)>,
        /// Whether a flight that writes it has not landed.
        flying: std::sync::atomic::AtomicBool,
        /// The dword of each eight its shaders write.
        class: usize,
    }

    impl Carded {
        fn new(start: usize, len: usize, class: usize) -> Carded {
            let data = memory(len);
            Carded {
                shadow: Shadow::unbacked(start as u64, data, len as u64, true),
                data: data as usize,
                start,
                len,
                card: std::sync::Mutex::new((0, 0, vec![0; len])),
                flying: std::sync::atomic::AtomicBool::new(false),
                class,
            }
        }

        /// What changed on the CPU's side goes up.
        fn send(&self) {
            let mut card = self.card.lock().unwrap();
            card.0 += 1;
            let (number, merged) = (card.0, card.1);
            for (a, b) in self.shadow.send_up(number, merged) {
                // SAFETY: the copy's bytes; nothing writes those that are to
                // go up.
                unsafe { std::ptr::copy_nonoverlapping((self.data + a) as *const u8, card.2[a..b].as_mut_ptr(), b - a) };
            }
        }
    }

    /// Everything at once: the title writes its memory on two threads, the
    /// submitting thread puts its bytes in under shader writes
    /// (`Shadow::merge_under_writes`), refreshes copies that overlap (two in
    /// the card's memory, one not), sends up what changed and declares what
    /// the next flight's shaders write, and what flights wrote is landed
    /// meanwhile (`crate::land`, beside the guards). When all of it stands
    /// still and the copies are refreshed once more, each of them, and the
    /// card's side of those that have one, hold what title memory holds, and
    /// title memory what was written last.
    ///
    /// Into the first copy shaders write besides through a view nobody
    /// declared, words the title does not write: nothing that goes up ever
    /// puts an older value over those.
    ///
    /// (It fails in the first rounds if `landed_beside` notes nothing, or
    /// only takes the block out of the guards' clean ones and leaves its bit,
    /// or if a fault leaves the bit; in some thousand rounds,
    /// `VICTORY_TEST_ROUNDS`, if what is landed is noted before it is in.)
    #[test]
    fn landings_title_writes_and_light_refreshes_at_once() {
        use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
        assert!(crate::safecopy::on());
        const LEN: usize = 24 * PAGE;
        let rounds: usize = std::env::var("VICTORY_TEST_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(120);
        let region = title(LEN, true);
        let dword = |at: usize| unsafe { &*((region + at) as *const AtomicU32) };
        let carded = [Carded::new(region, LEN, 3), Carded::new(region + 4 * PAGE + 1000, LEN - 6 * PAGE - 4, 5)];
        let plain = {
            let (start, len) = (region + 700, LEN - 9000);
            let data = memory(len);
            (Shadow::unbacked(start as u64, data, len as u64, false), start, len, data as usize)
        };
        // What was last written so, by offset.
        let mut undeclared = std::collections::HashMap::new();
        let exact = std::env::var_os("VICTORY_SEND_CHANGED").is_some_and(|v| v != "0");
        let stop = AtomicBool::new(false);
        // Also when an assertion fails on one of the threads.
        struct Stop<'a>(&'a AtomicBool);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        // Held shared by who writes title memory, alone while it is looked at.
        let still = std::sync::RwLock::new(());
        let (fly, flights) = std::sync::mpsc::channel::<(usize, Vec<(usize, usize)>, u32)>();
        std::thread::scope(|s| {
            for t in 0..2usize {
                let (stop, still) = (&stop, &still);
                s.spawn(move || {
                    let mut random = Random(0x7777_1234_0000_0001 + t as u64 * 0x1111);
                    let mut value = 0u32;
                    while !stop.load(Ordering::Relaxed) {
                        {
                            let _moving = still.read().unwrap();
                            for _ in 0..3 {
                                value += 1;
                                // Of each eight dwords, one a thread.
                                let at = random.below(LEN / 32) * 32 + 4 * (1 + t);
                                dword(at).store(value, Ordering::Relaxed);
                            }
                        }
                        std::thread::sleep(std::time::Duration::from_micros(20));
                    }
                });
            }
            // Lands flights.
            {
                let (carded, stop) = (&carded, &stop);
                s.spawn(move || {
                    let _stop = Stop(stop);
                    while let Ok((which, ranges, value)) = flights.recv() {
                        let c = &carded[which];
                        // Fetched: the card's bytes, behind every send so far.
                        let (after, now) = {
                            let card = c.card.lock().unwrap();
                            (card.0, card.2.clone())
                        };
                        // By piece: 64 KiB of title memory.
                        let mut pieces = Vec::new();
                        for &(from, to) in &ranges {
                            let mut at = from;
                            while at < to {
                                let next = ((c.start + at) / PAGE * PAGE + PAGE - c.start).min(to);
                                pieces.push((at, next, now.as_ptr() as usize + at));
                                at = next;
                            }
                        }
                        let parts: Vec<_> = pieces.chunks(3).collect();
                        crate::land::each(parts.len(), &|i| {
                            let mut notes = crate::land::Notes::default();
                            // SAFETY: the bytes of `now`; each piece once.
                            unsafe { c.shadow.land_card(parts[i], after, &mut notes) };
                            notes.flush();
                        });
                        for &(from, to) in &ranges {
                            for at in (from..to).filter(|at| (c.start - region + at) % 32 == 4 * c.class) {
                                // (The next fetch may have brought more.)
                                assert!(dword(c.start - region + at).load(Ordering::Relaxed) >= value, "not landed");
                            }
                        }
                        let done: Vec<_> = ranges.iter().map(|&(a, b)| (c.start + a, c.start + b)).collect();
                        c.shadow.copy_back_done(&done);
                        c.card.lock().unwrap().1 = after;
                        c.flying.store(false, Ordering::Release);
                    }
                });
            }
            let _stop = Stop(&stop);
            let mut random = Random(0xABCD_EF01_2345_6789);
            let check = |round: usize, random: &mut Random, quiet: bool| {
                for c in &carded {
                    if c.shadow.writes_pending() {
                        let mut runs = usize::MAX;
                        assert!(!c.shadow.merge_under_writes(c.start, c.len, &mut runs), "round {round}");
                    }
                }
                let mut ranges = Vec::new();
                for (shadow, start, len) in
                    carded.iter().map(|c| (&c.shadow, c.start, c.len)).chain([(&plain.0, plain.1, plain.2)])
                {
                    // All of it, or a part; often the same part.
                    let (from, n) = match random.below(3) {
                        _ if quiet => (0, len),
                        0 => (0, len),
                        1 => (len / 3 / 4 * 4, len / 2 / 4 * 4),
                        _ => {
                            let from = random.below(len / 4) * 4;
                            (from, (4 + random.below((len - from) / 4) * 4).min(len - from))
                        }
                    };
                    ranges.push((shadow.clone(), start + from, n));
                }
                submission(&ranges, 1 + random.below(3));
                carded.iter().for_each(Carded::send);
            };
            let mut value = 1u32;
            for round in 0..rounds {
                check(round, &mut random, false);
                if exact {
                    let c = &carded[0];
                    let mut card = c.card.lock().unwrap();
                    for _ in 0..40 {
                        value += 1;
                        let at = random.below(LEN / 32) * 32 + 4 * 6;
                        card.2[at..at + 4].copy_from_slice(&value.to_le_bytes());
                        undeclared.insert(at, value);
                    }
                }
                // The flight of this submission: its shaders' writes.
                for (which, c) in carded.iter().enumerate() {
                    if c.flying.swap(true, Ordering::Acquire) {
                        continue;
                    }
                    value += 1;
                    let mut ranges: Vec<(usize, usize)> = Vec::new();
                    let first = random.below(6) * PAGE / 2;
                    for k in 0..2 {
                        let from = first + k * 9 * PAGE + 4 * random.below(9000);
                        let to = (from + 4 * (1 + random.below(7 * PAGE / 4))).min(c.len);
                        if from < to {
                            ranges.push((from, to));
                        }
                    }
                    for &(from, to) in &ranges {
                        c.shadow.writing(c.start + from, to - from);
                    }
                    {
                        let mut card = c.card.lock().unwrap();
                        for &(from, to) in &ranges {
                            for at in (from..to).filter(|at| (c.start - region + at) % 32 == 4 * c.class) {
                                card.2[at..at + 4].copy_from_slice(&value.to_le_bytes());
                            }
                        }
                    }
                    fly.send((which, ranges, value)).unwrap();
                }
                if round % 20 != 19 {
                    continue;
                }
                // Still: no flight in the air, no title write.
                let _still = still.write().unwrap();
                while carded.iter().any(|c| c.flying.load(Ordering::Acquire)) {
                    assert!(!stop.load(Ordering::Relaxed), "the landing thread failed");
                    std::thread::yield_now();
                }
                check(round, &mut random, true);
                // SAFETY: the test's own memory, written by nobody now.
                let bytes = |at: usize, len: usize| unsafe { std::slice::from_raw_parts(at as *const u8, len) };
                let first = |a: &[u8], b: &[u8]| a.iter().zip(b).position(|(x, y)| x != y);
                for c in &carded {
                    let (held, there) = (bytes(c.data, c.len), bytes(c.start, c.len));
                    assert_eq!(first(held, there), None, "round {round}: a card copy's CPU side (class {})", c.class);
                    let card = c.card.lock().unwrap();
                    let mut side = card.2.clone();
                    if c.class == carded[0].class {
                        // (They may have been landed meanwhile, by a flight
                        // that declared their range, and may not.)
                        for (&at, &value) in &undeclared {
                            let on_card = u32::from_le_bytes(side[at..at + 4].try_into().unwrap());
                            assert_eq!(on_card, value, "round {round}: an older value at {at:#x}");
                            side[at..at + 4].copy_from_slice(&there[at..at + 4]);
                        }
                    }
                    assert_eq!(first(&side, there), None, "round {round}: a card copy's card side (class {})", c.class);
                }
                assert_eq!(first(bytes(plain.3, plain.2), bytes(plain.1, plain.2)), None, "round {round}: the other copy");
            }
            drop(fly);
        });
    }

    /// The title's bytes put in under shader writes, for a copy of 174 MB
    /// whose shader writes were declared as 40 ranges that overlap, with 12
    /// pages written since. Run with `--ignored --nocapture`, and with
    /// `VICTORY_LIGHT_REFRESH=0` for the way it was.
    #[test]
    #[ignore]
    fn bytes_under_overlapping_ranges() {
        const BIG: usize = 174 << 20;
        let big = title(BIG, true);
        // SAFETY (both): the test's own memory.
        unsafe { std::ptr::write_bytes(big as *mut u8, 1, BIG) };
        let copy = Shadow::unbacked(big as u64, memory(BIG), BIG as u64, true);
        copy.update(big, BIG);
        copy.take_dirty();
        for i in 0..40 {
            copy.writing(big + i * 5920, BIG - i * 5920);
        }
        let mut best = f64::MAX;
        for round in 0..30 {
            for i in 0..12 {
                unsafe { ((big + (i * 211 + round) % 2700 * PAGE + 64) as *mut u8).write_volatile(round as u8) };
            }
            let started = std::time::Instant::now();
            let mut runs = usize::MAX;
            assert!(!copy.merge_under_writes(big, BIG, &mut runs));
            best = best.min(started.elapsed().as_secs_f64() * 1e3);
            copy.take_dirty();
        }
        println!("VICTORY_LIGHT_REFRESH {}: best {best:.3} ms", crate::watch::light());
    }

    /// A range nothing wrote is known to be as it was, at its ends too, and
    /// is so no more once something wrote it.
    #[test]
    fn unchanged_ranges_are_known() {
        for view in [false, true] {
            let region = title(8 * PAGE, view);
            // (A page read for the first time counts as written.)
            // SAFETY: the test's own memory.
            unsafe { std::ptr::write_bytes(region as *mut u8, 1, 8 * PAGE) };
            let data = memory(8 * PAGE);
            let copy = Shadow::unbacked(region as u64, data, (8 * PAGE) as u64, false);
            // Ends in the middle of pages.
            let (at, len) = (region + 500, 5 * PAGE);
            let look = |expected: bool, what: &str| {
                // The submission's one asking, which takes two ranges. (Again
                // if a submission of another test ended it.)
                let mut known = false;
                for _ in 0..100 {
                    crate::watch::ask_once(&[(at, at + len), (region + 7 * PAGE, region + 8 * PAGE)]);
                    known = copy.nothing_new(at, len);
                    if known || !expected {
                        break;
                    }
                }
                assert_eq!(known, expected, "view {view}: {what}");
                let copied = copy.update(at, len);
                crate::watch::ask_once_end();
                copied
            };
            assert_eq!(look(false, "never taken"), len);
            assert_eq!(look(true, "taken"), 0);
            assert_eq!(look(true, "taken"), 0);
            // SAFETY: the test's own memory.
            unsafe { ((region + 600) as *mut u8).write_volatile(1) };
            // (The kernel names the 4 KiB, the guards only the block.)
            assert_eq!(look(false, "written at its end"), if view { PAGE } else { 4096 } - 500);
            assert_eq!(look(true, "taken again"), 0);
            // Outside the range, on its last page.
            // SAFETY: as above.
            unsafe { ((region + 5 * PAGE + 600) as *mut u8).write_volatile(1) };
            assert_eq!(look(false, "written on its last page"), 500);
            // A longer range was never taken whole.
            assert!(!copy.nothing_new(region, 6 * PAGE));
        }
    }

    /// Of a copy in the card's memory only the dwords title memory changed go
    /// up, and none beside them, not even between two in 64 bytes; a page
    /// never taken goes up whole.
    #[test]
    fn only_what_differs_goes_up() {
        let region = title(4 * PAGE, true);
        let data = memory(4 * PAGE);
        let copy = Shadow::unbacked(region as u64, data, (4 * PAGE) as u64, true);
        copy.update(region, 4 * PAGE);
        assert_eq!(copy.take_dirty(), [(0, 4 * PAGE)], "all of it, though zeros are no change");
        // What the relay does: shader writes into title memory, and into the
        // CPU's side.
        crate::watch::landing(region + PAGE + 640, 64);
        // SAFETY: the test's own memory.
        unsafe {
            std::ptr::write_bytes((region + PAGE + 640) as *mut u8, 7, 64);
            std::ptr::write_bytes(data.add(PAGE + 640), 7, 64);
        }
        copy.update(region, 4 * PAGE);
        let again = copy.take_dirty();
        // SAFETY: as above.
        unsafe {
            ((region + 2 * PAGE + 129) as *mut u8).write_volatile(9);
            ((region + 2 * PAGE + 136) as *mut u32).write_volatile(9);
            ((region + 2 * PAGE + 140) as *mut u32).write_volatile(9);
            // The value that was there.
            ((region + 2 * PAGE + 132) as *mut u32).write_volatile(0);
        }
        copy.update(region, 4 * PAGE);
        let written = copy.take_dirty();
        if std::env::var_os("VICTORY_SEND_CHANGED").is_some_and(|v| v != "0") {
            assert_eq!(again, []);
            assert_eq!(written, [(2 * PAGE + 128, 2 * PAGE + 132), (2 * PAGE + 136, 2 * PAGE + 144)]);
        } else {
            assert_eq!(again, [(PAGE, 2 * PAGE)]);
            assert_eq!(written, [(2 * PAGE, 3 * PAGE)]);
        }
        // SAFETY: as above.
        assert_eq!(unsafe { data.add(2 * PAGE + 129).read() }, 9);
    }

    /// The refreshes of a frame as run record-1 had them: 30 submissions, the
    /// first with a copy for each of 4,400 ranges, the others with 60 and a
    /// big copy that 55 landed pieces and 9 title writes opened, while a
    /// thread lands what shaders wrote. Run with `--ignored --nocapture`,
    /// and with `VICTORY_LIGHT_REFRESH=0` for the way it was.
    #[test]
    #[ignore]
    fn frame_of_refreshes() {
        let mut random = Random(0x9876_5432_1234_5671);
        const EACH: usize = 224 << 10;
        const BIG: usize = 174 << 20;
        let watched = title(3000 * EACH, false);
        // `VICTORY_BENCH_HOLES=0`: views without holes.
        let holes = std::env::var_os("VICTORY_BENCH_HOLES").is_none_or(|v| v != "0");
        let views = if holes { with_holes(1400 * EACH / PAGE) } else { title(1400 * EACH, true) };
        let there = |at: usize| !holes || (at - views) / PAGE % 4 != 3;
        let big = title(BIG, true);
        // SAFETY: the test's own memory.
        unsafe {
            std::ptr::write_bytes(watched as *mut u8, 1, 3000 * EACH);
            for at in (views..views + 1400 * EACH).step_by(PAGE).filter(|&at| there(at)) {
                std::ptr::write_bytes(at as *mut u8, 1, PAGE);
            }
            std::ptr::write_bytes(big as *mut u8, 1, BIG);
        }
        let mut small = Vec::new();
        for i in 0..4400 {
            let (start, at) = if i < 3000 { (watched, i * EACH) } else { (views, (i - 3000) * EACH) };
            let data = memory(EACH);
            // The range views read, not all of the copy.
            small.push((Shadow::unbacked((start + at) as u64, data, EACH as u64, false), start + at + 4000, EACH - 9000));
        }
        let heap = (Shadow::unbacked(big as u64, memory(BIG), BIG as u64, true), big, BIG);
        // The same memory, as another copy: what is landed is landed through
        // it, and the refreshes are of the first.
        let lands = Shadow::unbacked(big as u64, memory(BIG), BIG as u64, true);
        let (mut best, mut asking) = ([f64::MAX; 2], [0f64; 2]);
        let (mut sum, mut landing) = (0.0, 0.0);
        const FRAMES: usize = 12;
        for frame in 0..FRAMES {
            let mut took = [0f64; 2];
            for i in 0..30 {
                // The title's writes, and the relay's beside the submission.
                for _ in 0..9 {
                    let at = views + random.below(1400 * EACH / 8) * 8;
                    if there(at) {
                        // SAFETY: the test's own memory.
                        unsafe { (at as *mut u64).write_volatile(frame as u64) };
                    }
                }
                for _ in 0..60 {
                    let at = watched + random.below(3000 * EACH / 8) * 8;
                    // SAFETY: the test's own memory.
                    unsafe { (at as *mut u64).write_volatile(frame as u64) };
                }
                let first = random.below(BIG / PAGE - 60);
                let lands = lands.clone();
                let land = std::thread::spawn(move || {
                    let now = vec![frame as u8 ^ i as u8 ^ 0x55; PAGE];
                    let started = std::time::Instant::now();
                    for pieces in (first..first + 55).collect::<Vec<_>>().chunks(4) {
                        let pieces: Vec<_> =
                            pieces.iter().map(|p| (p * PAGE + 8, (p + 1) * PAGE - 8, now.as_ptr() as usize)).collect();
                        let mut notes = crate::land::Notes::default();
                        // SAFETY: the bytes of `now`; nothing else lands here.
                        unsafe { lands.land_card(&pieces, 0, &mut notes) };
                        notes.flush();
                    }
                    started.elapsed().as_secs_f64() * 1e3
                });
                let ranges: Vec<(Arc<Shadow>, usize, usize)> = if i == 0 {
                    small.iter().cloned().chain([heap.clone()]).collect()
                } else {
                    (0..60).map(|_| small[random.below(4400)].clone()).chain([heap.clone()]).collect()
                };
                let started = std::time::Instant::now();
                submission(&ranges, 3);
                took[usize::from(i != 0)] += started.elapsed().as_secs_f64() * 1e3;
                let put = land.join().unwrap();
                if frame >= 2 {
                    landing += put;
                }
                heap.0.take_dirty();
            }
            if frame >= 2 {
                sum += took[0] + took[1];
                for k in 0..2 {
                    best[k] = best[k].min(took[k]);
                    asking[k] += took[k];
                }
            }
        }
        println!(
            "VICTORY_LIGHT_REFRESH {}: a frame's refreshes {:.2} ms in the mean; the submission of all copies {:.2} (best {:.2}), the 29 \
             others {:.2} (best {:.2}); the landing thread's puts {:.2}",
            crate::watch::light(),
            sum / (FRAMES - 2) as f64,
            asking[0] / (FRAMES - 2) as f64,
            best[0],
            asking[1] / (FRAMES - 2) as f64,
            best[1],
            landing / (FRAMES - 2) as f64,
        );
        #[cfg(feature = "diagnostics")]
        println!("per frame, as `crate::watch::asks`: {:?}", crate::watch::asks().map(|n| n / FRAMES as u64));
    }
}

#[cfg(test)]
mod batch {   // Batch::texture_due lives here; `mod tests` is already taken at the top of this file
    use super::Batch;
    use std::sync::Arc;

    #[test]
    fn a_texture_is_checked_once_per_submission() {
        let mut batch = Batch::default();
        let (a, b) = (Arc::new([0u8; 16]), Arc::new([0u8; 16]));
        // The first list sampling each texture checks it ...
        assert!(batch.texture_due(&a));
        assert!(batch.texture_due(&b));
        // ... later lists of the same submission do not.
        assert!(!batch.texture_due(&a));
        assert!(!batch.texture_due(&a.clone()));
        assert!(!batch.texture_due(&b));
    }

    #[test]
    fn title_writes_make_textures_due_again() {
        let mut batch = Batch::default();
        let a = Arc::new(1u32);
        assert!(batch.texture_due(&a));
        assert!(!batch.texture_due(&a));
        // A copy into title memory or work that may write it may have
        // changed the texture's memory.
        batch.title_written();
        assert!(batch.texture_due(&a));
        assert!(!batch.texture_due(&a));
        // A fresh submission starts over.
        let mut next = Batch::default();
        assert!(next.texture_due(&a));
    }

    /// The hashing a submission does for textures in physical-page memory,
    /// with every list checking the textures it samples (before) and with
    /// each checked once (after). Run with
    /// `cargo test --release -p victory-gpu -- --ignored --nocapture texture_checks`.
    #[test]
    #[ignore = "benchmark"]
    fn texture_checks_per_submission() {
        const TEXTURES: usize = 48;
        const SIZE: usize = 4 << 20;
        const LISTS: usize = 12;
        let textures: Vec<Arc<Vec<u8>>> = (0..TEXTURES)
            .map(|t| Arc::new((0..SIZE).map(|i| (i * 31 + t) as u8).collect()))
            .collect();
        let submit = |dedupe: bool| {
            let mut batch = Batch::default();
            let mut hashed = 0usize;
            let started = std::time::Instant::now();
            for _ in 0..LISTS {
                for t in &textures {
                    if !dedupe || batch.texture_due(t) {
                        std::hint::black_box(blake3::hash(t));
                        hashed += 1;
                    }
                }
            }
            (started.elapsed(), hashed)
        };
        submit(false); // warm up
        let (before, n_before) = submit(false);
        let (after, n_after) = submit(true);
        assert_eq!((n_before, n_after), (TEXTURES * LISTS, TEXTURES));
        println!(
            "{LISTS} lists sampling {TEXTURES} textures of {} MiB: \
             before {n_before} hashes in {before:?}, after {n_after} in {after:?} ({:.1}x)",
            SIZE >> 20,
            before.as_secs_f64() / after.as_secs_f64()
        );
    }

    #[test]
    fn vram_idle_ms_scales_with_pressure() {
        let vram_idle_ms = |memory| super::vram_idle_for(memory, false);
        let keeps = |memory| super::vram_idle_for(memory, true);
        let gib = 1024 * 1024 * 1024;
        assert_eq!(keeps(Some([100, 67, 0, 0])), 600_000);
        assert_eq!(keeps(Some([100, 68, 0, 0])), 30_000);
        assert_eq!(keeps(Some([100, 75, 0, 0])), 2_500);
        assert_eq!(keeps(Some([100, 85, 0, 0])), 1_000);
        assert_eq!(keeps(None), 5_000);
        // Normal (< 75%)
        assert_eq!(vram_idle_ms(Some([10 * gib, 0, 0, 0])), 5_000);
        assert_eq!(vram_idle_ms(Some([10 * gib, 7 * gib, 0, 0])), 5_000);
        assert_eq!(vram_idle_ms(Some([100, 74, 0, 0])), 5_000);
        // Moderate (75%..85%)
        assert_eq!(vram_idle_ms(Some([100, 75, 0, 0])), 2_500);
        assert_eq!(vram_idle_ms(Some([100, 84, 0, 0])), 2_500);
        // High (>= 85%, including over-budget)
        assert_eq!(vram_idle_ms(Some([100, 85, 0, 0])), 1_000);
        assert_eq!(vram_idle_ms(Some([10 * gib, 12 * gib, 0, 0])), 1_000);
        // Missing or zero budget falls back to normal
        assert_eq!(vram_idle_ms(None), 5_000);
        assert_eq!(vram_idle_ms(Some([0, 100, 0, 0])), 5_000);
    }

    #[test]
    fn textures_are_kept_while_the_card_has_room() {
        use super::vram_keep;
        let gib: u64 = 1 << 30;
        // A 10 GiB budget: the shares, 88 % kept, then down to 85 %.
        let budget = 10 * gib;
        let pct = |p: u64| budget / 100 * p;
        assert_eq!(vram_keep(budget, pct(87)).0, 600_000);
        // Past it: the longest idle ones, enough to come down to 85 %.
        assert_eq!(vram_keep(budget, pct(90)), (5_000, pct(90) - pct(85)));
        assert_eq!(vram_keep(budget, 12 * gib), (1_500, 12 * gib - pct(85)));
        assert_eq!(vram_keep(0, 7).0, 5_000);
    }

    /// On a large card the free space kept is capped in bytes (#177): an
    /// RTX 5090's 30 GB budget with 26.8 GB in use keeps its textures, where
    /// the shares alone let them go after 5 s.
    #[test]
    fn a_large_card_keeps_textures_with_a_few_gigabytes_free() {
        use super::vram_keep;
        let gib: u64 = 1 << 30;
        let mib: u64 = 1 << 20;
        let budget = 30_257 * mib;
        assert_eq!(vram_keep(budget, 26_824 * mib).0, 600_000);
        assert_eq!(vram_keep(budget, budget - 2 * gib - 1).0, 600_000);
        // Under 2 GiB free: down to 3 GiB free.
        assert_eq!(vram_keep(budget, budget - gib - gib / 2), (5_000, gib + gib / 2));
        assert_eq!(vram_keep(budget, budget - gib / 2), (1_500, 2 * gib + gib / 2));
        // Up to about 16.7 GiB the shares are smaller than the caps: as before.
        let budget = 16 * gib;
        let pct = |p: u64| budget / 100 * p;
        assert_eq!(vram_keep(budget, pct(87)).0, 600_000);
        assert_eq!(vram_keep(budget, pct(90)), (5_000, pct(90) - pct(85)));
        assert_eq!(vram_keep(budget, pct(96)), (1_500, pct(96) - pct(85)));
    }

    /// 16:9 on 16:9 screens, scaled or sold as such, takes no bars; 21:9 and
    /// 16:10 do.
    #[test]
    fn near_shapes_take_no_bars() {
        use super::same_shape;
        assert!(same_shape((2560, 1440), (3840, 2160)));
        assert!(same_shape((2560, 1440), (2194, 1234)));
        assert!(same_shape((2560, 1440), (1366, 768)));
        assert!(!same_shape((2560, 1440), (3440, 1440)));
        assert!(!same_shape((2560, 1440), (2560, 1600)));
        assert!(!same_shape((2560, 1440), (5120, 1440)));
    }

    #[test]
    fn normalized_ranges_matches_reference_across_shapes() {
        use super::normalized_ranges;
        let reference = |ranges: &[(usize, usize)]| -> Vec<(usize, usize)> {
            let mut sorted = ranges.to_vec();
            sorted.sort_unstable();
            let mut spans: Vec<(usize, usize)> = Vec::new();
            for (from, to) in sorted {
                match spans.last_mut() {
                    Some(last) if from <= last.1 => last.1 = last.1.max(to),
                    _ => spans.push((from, to)),
                }
            }
            spans
        };
        let mut scratch = Vec::new();
        let empty: [(usize, usize); 0] = [];
        let out = normalized_ranges(&empty, &mut scratch);
        assert!(out.is_empty());
        assert_eq!(scratch.capacity(), 0);

        let single = [(0x1000, 0x2000)];
        let out = normalized_ranges(&single, &mut scratch);
        assert_eq!(out, &single[..]);
        assert_eq!(out.as_ptr(), single.as_ptr());
        assert_eq!(scratch.capacity(), 0);

        let disjoint = [(0x100, 0x200), (0x201, 0x300), (0x1000, 0x1800)];
        let out = normalized_ranges(&disjoint, &mut scratch);
        assert_eq!(out, &disjoint[..]);
        assert_eq!(out.as_ptr(), disjoint.as_ptr());
        assert_eq!(scratch.capacity(), 0);

        let cases: &[&[(usize, usize)]] = &[
            &[(0x100, 0x200), (0x200, 0x300)],
            &[(0x100, 0x300), (0x200, 0x400)],
            &[(0x100, 0x500), (0x200, 0x300)],
            &[(0x500, 0x600), (0x100, 0x250), (0x200, 0x300), (0x300, 0x350), (0x550, 0x580)],
            &[(0x100, 0x100), (0x100, 0x100)],
            &[(10, 5), (8, 12)],
            &[(10, 5), (10, 4)],
            &[(10, 5), (10, 12)],
        ];
        for &case in cases {
            assert_eq!(normalized_ranges(case, &mut scratch), reference(case).as_slice());
        }
    }

    #[test]
    fn card_batcher_matches_reference_grouping_and_order() {
        use super::{CARD_BATCH_LINEAR_LIMIT, CARD_RECORD_SCRATCH_CAP, CardBatchKey, CardBatcher};
        let reference = |items: &[(CardBatchKey, usize, u64)]| -> Vec<(CardBatchKey, u64, Vec<usize>)> {
            let mut groups: Vec<(CardBatchKey, u64, Vec<usize>)> = Vec::new();
            for &(key, idx, pieces) in items {
                if let Some((_, p, indices)) = groups.iter_mut().find(|(k, _, _)| *k == key) {
                    *p += pieces;
                    indices.push(idx);
                } else {
                    groups.push((key, pieces, vec![idx]));
                }
            }
            groups
        };
        let make_key = |id: u64, mode: u32| CardBatchKey {
            buf_gpu: 0x1000_0000 + id * 0x10_0000,
            before_gpu: 0x8000_0000 + id * 0x4_0000,
            skew: (id % 4) as u32 * 4096,
            size: (64 << 10) + ((id % 3) as u32) * (64 << 10),
            mode,
        };
        let mut batcher = CardBatcher::default();
        let assert_eq_ref = |batcher: &mut CardBatcher, items: &[(CardBatchKey, usize, u64)]| {
            batcher.clear();
            for &(key, idx, pieces) in items {
                batcher.push(key, idx, pieces);
            }
            let actual: Vec<(CardBatchKey, u64, Vec<usize>)> = batcher
                .groups()
                .iter()
                .map(|g| {
                    let indices: Vec<usize> = batcher.iter_group(g).collect();
                    assert_eq!(indices.len(), g.count);
                    (g.key, g.pieces, indices)
                })
                .collect();
            assert_eq!(actual, reference(items));
        };
        // Small linear path (<= CARD_BATCH_LINEAR_LIMIT groups).
        let small = [
            (make_key(1, 2), 0, 3),
            (make_key(1, 2), 1, 2),
            (make_key(2, 1), 2, 4),
            (make_key(1, 2), 3, 5),
            (make_key(2, 2), 4, 1),
        ];
        assert_eq_ref(&mut batcher, &small);
        // Large hashed path (> CARD_BATCH_LINEAR_LIMIT groups).
        let mut large = Vec::new();
        for i in 0..(CARD_BATCH_LINEAR_LIMIT * 4) {
            large.push((make_key((i % (CARD_BATCH_LINEAR_LIMIT + 5)) as u64, (i % 2) as u32 + 1), i, (i % 7) as u64 + 1));
        }
        assert_eq_ref(&mut batcher, &large);
        batcher.shrink_if_oversized();
        assert!(batcher.groups.capacity() <= CARD_RECORD_SCRATCH_CAP);
    }

    #[test]
    fn ram_idle_ms_scales_with_pressure() {
        let ram_idle_ms = |avail| super::ram_idle_for(avail, false);
        assert_eq!(super::ram_idle_for(Some(12 << 30), true), 300_000);
        assert_eq!(super::ram_idle_for(Some((12 << 30) - 1), true), 10_000);
        assert_eq!(super::ram_idle_for(None, true), 10_000);
        let gib = 1024 * 1024 * 1024;
        // Normal (>= 4 GiB)
        assert_eq!(ram_idle_ms(Some(8 * gib)), 10_000);
        assert_eq!(ram_idle_ms(Some(4 * gib)), 10_000);
        // Moderate (2 GiB..4 GiB)
        assert_eq!(ram_idle_ms(Some(4 * gib - 1)), 5_000);
        assert_eq!(ram_idle_ms(Some(2 * gib)), 5_000);
        // High (< 2 GiB)
        assert_eq!(ram_idle_ms(Some(2 * gib - 1)), 2_000);
        assert_eq!(ram_idle_ms(Some(0)), 2_000);
        // Missing falls back to normal
        assert_eq!(ram_idle_ms(None), 10_000);
    }

    #[test]
    fn joinable_refuses_plane_uploads_and_allows_independent_parts() {
        let Some(host) = super::host() else {
            return;
        };
        let a = host.new_list().unwrap();
        let b = host.new_list().unwrap();
        assert!(super::joinable(std::iter::once(&a), &[&b]));
        // A video-plane upload on either side prevents joining.
        let _ = b.plane_upload(64, (0x1000, 64), |_| {});
        assert!(!super::joinable(std::iter::once(&a), &[&b]));
        assert!(!super::joinable(std::iter::once(&b), &[&a]));
        // After close+reset, both lists can be joined again.
        b.close();
        b.reset();
        assert!(super::joinable(std::iter::once(&a), &[&b]));
        // `Step::Copy` in `next` prevents joining.
        b.defer_copy(0x2000 as *mut u8, 0x3000 as *const u8, 16);
        assert!(!super::joinable(std::iter::once(&a), &[&b]));
    }

    // ---- A8: skip untouched title lists (`VICTORY_SKIP_UNTOUCHED_LISTS`) ----

    /// A fresh empty title list is skippable (unless occlusion queries are on,
    /// which conservatively disables skipping); a direct barrier recorded into
    /// the native list guards it without altering `untouched()`, and reset
    /// clears the guard again.
    #[test]
    fn skippable_for_submit_guards_direct_barrier() {
        let Some(host) = super::host() else { return };
        let list = host.new_list().unwrap();
        let baseline = !crate::query::occlusion::enabled();
        assert!(list.untouched());
        assert_eq!(list.skippable_for_submit(), baseline);
        list.note_direct_barrier_for_test();
        assert!(list.untouched(), "a direct barrier defers no step");
        assert!(!list.skippable_for_submit());
        list.close();
        list.reset();
        assert_eq!(list.skippable_for_submit(), baseline);
    }

    /// The real `indirect_common` recording site sets the direct-barrier guard
    /// (legacy path; the Enhanced path records its barrier elsewhere).
    #[test]
    fn indirect_common_sets_direct_barrier_guard() {
        use std::sync::atomic::Ordering;
        let Some(host) = super::host() else { return };
        if super::place::enhanced_batch_barriers() {
            return;
        }
        let list = host.new_list().unwrap();
        let Some(buf) = host.uav_buffer(4096) else { return };
        list.indirect_readable(&buf);
        list.indirect_common(&buf);
        assert!(list.has_direct_barrier.load(Ordering::Relaxed));
        assert!(!list.skippable_for_submit());
    }

    /// A held indirect execution guards the skip.
    #[test]
    fn skippable_for_submit_guards_held_indirect() {
        let Some(host) = super::host() else { return };
        let list = host.new_list().unwrap();
        list.hold_indirect();
        assert!(!list.skippable_for_submit());
    }

    /// A marker/note recorded into the list guards the skip (diagnostics).
    #[cfg(feature = "diagnostics")]
    #[test]
    fn skippable_for_submit_guards_notes() {
        let Some(host) = super::host() else { return };
        let list = host.new_list().unwrap();
        list.notes.lock().unwrap_or_else(|e| e.into_inner()).push(("a marker".to_string(), None));
        assert!(list.untouched(), "a note defers no step");
        assert!(!list.skippable_for_submit());
    }

    /// The flag is off by default and only the exact value `1` enables it.
    #[test]
    fn skip_untouched_lists_flag_parses_opt_in_off() {
        assert!(!super::parse_skip_untouched(None));
        assert!(!super::parse_skip_untouched(Some("0".into())));
        assert!(!super::parse_skip_untouched(Some("true".into())));
        assert!(!super::parse_skip_untouched(Some("".into())));
        assert!(super::parse_skip_untouched(Some("1".into())));
        // The test process does not set the variable: the feature is off.
        assert!(!super::skip_untouched_lists());
    }

    /// Keeping the last run of each part (and of the submission) means a
    /// skipped run contributes no slot yet every `ExecuteCommandLists` slice
    /// between the cuts stays non-empty, and `firsts` keeps one entry per run.
    #[test]
    fn skip_keep_last_preserves_part_cuts() {
        let keep = super::skip_keep_last(&[2, 4], 5);
        assert_eq!(keep, vec![false, true, false, true, true]);
        // Simulate `firsts`: a kept run pushes one slot, a skipped run none.
        let mut firsts = Vec::new();
        let mut len = 0usize;
        for i in 0..5 {
            firsts.push(len);
            if keep[i] {
                len += 1;
            }
        }
        assert_eq!(firsts.len(), 5, "one firsts entry per run");
        let cuts: Vec<usize> = [2, 4].iter().map(|&n| firsts[n]).chain([len]).collect();
        let mut from = 0;
        for to in cuts {
            assert!(to > from, "no empty ExecuteCommandLists slice");
            from = to;
        }
        // No parts: the whole submission is one part, its last run kept.
        let keep = super::skip_keep_last(&[], 3);
        assert_eq!(keep, vec![false, false, true]);
        assert!(super::skip_keep_last(&[], 0).is_empty());
    }

    #[test]
    fn list_upload_pool_recycles_sole_refs_and_respects_budget() {
        use windows::core::Interface;
        let Some(host) = super::host() else { return };
        {
            let mut pool = super::LIST_UPLOAD_POOL.lock().unwrap_or_else(|e| e.into_inner());
            pool.0.clear();
            pool.1 = 0;
        }
        let u = super::take_list_upload(host, 200 << 10, false).expect("list upload");
        assert_eq!(u.size, 256 << 10);
        let raw = u.buffer.as_raw();
        super::give_list_uploads(vec![u]);
        let recycled = super::take_list_upload(host, 200 << 10, false).expect("recycled upload");
        assert_eq!(recycled.buffer.as_raw(), raw);
        drop(recycled);

        let held = super::take_list_upload(host, 512 << 10, true).expect("shared list upload");
        let held_raw = held.buffer.as_raw();
        let extra = held.buffer.clone();
        super::give_list_uploads(vec![held]);
        {
            let pool = super::LIST_UPLOAD_POOL.lock().unwrap_or_else(|e| e.into_inner());
            assert!(pool.0.iter().all(|x| x.buffer.as_raw() != held_raw));
        }
        drop(extra);

        let mut many = Vec::new();
        for _ in 0..5 {
            many.push(super::take_list_upload(host, 16 << 20, false).expect("16 MiB upload"));
        }
        super::give_list_uploads(many);
        {
            let mut pool = super::LIST_UPLOAD_POOL.lock().unwrap_or_else(|e| e.into_inner());
            assert!(pool.1 <= super::LIST_UPLOAD_POOL_LIMIT);
            pool.0.clear();
            pool.1 = 0;
        }
    }

    #[test]
    fn defer_refresh_merges_per_shadow_and_splits_on_writes() {
        let Some(host) = super::host() else { return };
        let list = host.new_list().expect("list");
        let mut backing = vec![0u8; 4096];
        let a = crate::shadow::Shadow::unbacked(0x10_0000, backing.as_mut_ptr(), 4096, false);
        let b = crate::shadow::Shadow::unbacked(0x20_0000, backing.as_mut_ptr(), 4096, false);
        // Same shadow merges in-place into its bounding span without extra steps.
        list.defer_refresh(&a, 0x10_0100, 64);
        list.defer_refresh(&b, 0x20_0000, 32);
        list.defer_refresh(&a, 0x10_0080, 16);
        list.defer_refresh(&a, 0x10_0200, 128);
        assert_eq!(list.deferred().copies.len(), 2);
        match &list.deferred().copies[0] {
            super::Step::Refresh(s, addr, len) => {
                assert!(std::sync::Arc::ptr_eq(s, &a));
                assert_eq!((*addr, *len), (0x10_0080, 0x280 - 0x80));
            }
            _ => panic!("expected merged Refresh for shadow a"),
        }
        // `defer_gpu_write` on `a` splits subsequent refreshes of `a` after the write,
        // while `b` can still merge into its pre-write Refresh.
        list.defer_gpu_write(&a, 0x10_0000, 1024);
        list.defer_refresh(&b, 0x20_0040, 32);
        list.defer_refresh(&a, 0x10_0300, 64);
        assert_eq!(list.deferred().copies.len(), 4);
        // `defer_copy` (`title_written`) clears all merge indices so later refreshes come after it.
        list.defer_copy(0x30_0000 as *mut u8, 0x40_0000 as *const u8, 16);
        list.defer_refresh(&a, 0x10_0000, 64);
        list.defer_refresh(&b, 0x20_0000, 64);
        assert_eq!(list.deferred().copies.len(), 7);
        assert!(list.deferred().front.is_none(), "unclosed list must not cache front");
        list.close();
        assert!(list.deferred().front.is_some(), "close() must cache ListFront");
        let cached = list.front_summary(false);
        assert_eq!(cached.card_steps, vec![4]);
        assert!(cached.has_copy_or_run);
        list.reset();
        assert!(list.deferred().front.is_none(), "reset() must clear cached ListFront");
        list.close();
    }

    #[test]
    fn send_preludes_single_allocator_validates_on_gpu() {
        use windows::Win32::Graphics::Direct3D12::{
            D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE,
        };
        let Some(host) = super::host() else { return };
        let Some(buf_a) = host.uav_buffer(4096) else { return };
        let Some(buf_b) = host.uav_buffer(4096) else { return };
        // Two rounds exercising initial allocator/list creation and fence-gated reuse.
        for _round in 0..2 {
            let plan0 = super::PreludePlan {
                cross_queue: true,
                barriers: vec![(
                    buf_a.clone(),
                    D3D12_RESOURCE_STATE_COMMON,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                )],
                to_copy: Vec::new(),
                aliasing: Vec::new(),
                syncs: Vec::new(),
                uploads: Vec::new(),
            };
            let plan1 = super::PreludePlan {
                cross_queue: false,
                barriers: vec![
                    (
                        buf_a.clone(),
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        D3D12_RESOURCE_STATE_COMMON,
                    ),
                    (
                        buf_b.clone(),
                        D3D12_RESOURCE_STATE_COMMON,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                    ),
                ],
                to_copy: Vec::new(),
                aliasing: Vec::new(),
                syncs: Vec::new(),
                uploads: Vec::new(),
            };
            let plan2 = super::PreludePlan {
                cross_queue: false,
                barriers: vec![(
                    buf_b.clone(),
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                    D3D12_RESOURCE_STATE_COMMON,
                )],
                to_copy: Vec::new(),
                aliasing: Vec::new(),
                syncs: Vec::new(),
                uploads: Vec::new(),
            };
            let mut lists = vec![None, None, None];
            let mut preludes = vec![
                (0, super::SendWork::Prelude(plan0)),
                (1, super::SendWork::Prelude(plan1)),
                (2, super::SendWork::Prelude(plan2)),
            ];
            let bundle = host
                .record_send_preludes(&mut lists, &mut preludes)
                .expect("bundle recorded");
            assert!(lists.iter().all(Option::is_some));
            assert!(preludes.is_empty());
            let mut submitted = host.submitted.lock().unwrap_or_else(|e| e.into_inner());
            *submitted += 1;
            let fence = *submitted;
            // SAFETY: three closed prelude lists executed in sequence on our direct queue.
            unsafe {
                host.queue.ExecuteCommandLists(&lists);
                host.queue.Signal(&host.fence, fence).expect("signal");
                super::wait_host_fence(&host.fence, fence, host.event, "send_preludes test");
            }
            drop(submitted);
            host.return_send_preludes(fence, bundle);
        }
        // Verify no D3D12 Debug Layer errors/warnings when VICTORY_D3D12_DEBUG=1.
        let msg = host.log_messages();
        assert!(msg.is_none(), "D3D12 debug message: {msg:?}");
    }

    #[test]
    fn line_has_signal_matches_queued_and_in_hand_signals() {
        let mut raw_fence = std::ptr::null();
        assert_eq!(
            crate::fence::create(std::ptr::null(), 0, 0, &crate::fence::FENCE_IIDS[0], &mut raw_fence),
            crate::object::S_OK
        );
        let addr = raw_fence as usize;
        let other = addr.wrapping_add(0x1000);
        let mut line = super::Line {
            line: Vec::new(),
            written: Vec::new(),
            narrow: Vec::new(),
            lists: 0,
            target: 0,
            settling: false,
            poke: false,
            landed: Vec::new(),
            in_hand: Vec::new(),
            in_hand_signals: Vec::new(),
            landing: Vec::new(),
            pushed_seq: 0,
            landed_seq: 0,
        };
        assert!(!super::line_has_signal(&line, addr, 1));
        line.line.push(super::Late::Signal(crate::fence::FenceRef::new(raw_fence), 5));
        assert!(super::line_has_signal(&line, addr, 1));
        assert!(super::line_has_signal(&line, addr, 5));
        assert!(!super::line_has_signal(&line, addr, 6));
        assert!(!super::line_has_signal(&line, other, 1));
        // Simulates `relay_worker` draining `line.line` into `line.in_hand_signals`
        // before `relay_land` calls `crate::fence::set`.
        line.line.clear();
        line.in_hand_signals.push((crate::fence::FenceRef::new(raw_fence), 5));
        assert!(super::line_has_signal(&line, addr, 5));
        assert!(!super::line_has_signal(&line, addr, 6));
        line.in_hand_signals.clear();
        assert!(!super::line_has_signal(&line, addr, 1));
        assert_eq!(crate::object::slot::<extern "system" fn(crate::object::This) -> u32>(raw_fence, 0x10)(raw_fence), 0);
    }

    #[test]
    fn has_placed_fast_path_tracks_ranges_and_resets() {
        use std::sync::atomic::Ordering;
        let Some(host) = super::host() else { return };
        let list = host.new_list().expect("host list");
        crate::port_rt::PORT_RT_IN_TEST.set(true);
        struct ResetPortRt;
        impl Drop for ResetPortRt {
            fn drop(&mut self) {
                crate::port_rt::PORT_RT_IN_TEST.set(false);
            }
        }
        let _guard = ResetPortRt;

        assert!(!list.has_placed.load(Ordering::Acquire));
        assert_eq!(list.forward_fill(0x2000, 0x100), 0x2000);
        assert!(list.placed_card_cbv(0x2000, 0x100).is_none());

        // Record a placed copy covering [0x2000, 0x2100) from upload source 0x8000.
        let mut backing = vec![0u8; 4096];
        let shadow = crate::shadow::Shadow::unbacked(0x2000, backing.as_mut_ptr(), 4096, false);
        {
            let mut deferred = list.deferred();
            deferred.copies.push(super::Step::Placed(super::place::Placed::for_test(
                0x2000,
                0x8000,
                0x100,
                shadow,
                Some(0x9000),
            )));
            deferred.placed_ranges.push((0x2000, 0x2100));
            list.has_placed.store(true, Ordering::Release);
        }
        // Non-overlapping range is rejected by O(1) `placed_ranges` check.
        assert_eq!(list.forward_fill(0x3000, 0x100), 0x3000);
        assert!(list.placed_card_cbv(0x3000, 0x100).is_none());
        // Overlapping range inside [0x2000, 0x2100) forwards out of upload source 0x8000.
        assert_eq!(list.forward_fill(0x2040, 0x40), 0x8040);

        list.close();
        list.reset();
        assert!(!list.has_placed.load(Ordering::Acquire));
        assert!(list.deferred().placed_ranges.is_empty());
        assert_eq!(list.forward_fill(0x2040, 0x40), 0x2040);
        assert_eq!(host.log_messages(), None);
    }

    #[test]
    fn address_hash_and_thread_retired_flush() {
        use std::hash::Hasher;
        let hash_of = |f: fn(&mut super::AddressHash)| {
            let mut h = super::AddressHash::default();
            f(&mut h);
            h.finish()
        };
        let a = hash_of(|h| {
            h.write_u8(1);
            h.write_u16(2);
            h.write_u32(3);
            h.write_u64(4);
        });
        let b = hash_of(|h| {
            h.write_u8(1);
            h.write_u16(2);
            h.write_u32(3);
            h.write_u64(5);
        });
        let c = hash_of(|h| {
            h.write(&[1, 2, 3, 4, 5, 6, 7, 8, 9]);
        });
        assert_ne!(a, 0);
        assert_ne!(a, b);
        assert_ne!(a, c);

        let Some(host) = super::host() else { return };
        let (buf, _) = host.upload_buffer(256).expect("upload buffer");
        let mut batch = vec![buf];
        super::retire_resources_batched(&mut batch);
        assert!(batch.is_empty());
        super::flush_thread_retired();
        assert_eq!(host.log_messages(), None);
    }

    #[test]
    fn execute_sync_internal_runs_upload_list_and_bumps_reset_gen() {
        use windows::Win32::Graphics::Direct3D12::{
            D3D12_RANGE, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
        };
        use windows::core::Interface;

        let Some(host) = super::host() else { return };
        let list = host.new_list().expect("host list");
        let gen0 = list.reset_gen();
        assert!(gen0 >= 1);

        let (upload, src_ptr) = host.upload_buffer(256).expect("upload buffer");
        let gpu_buf = host.uav_buffer(256).expect("uav buffer");
        let readback = host.read_back_buffer(256).expect("readback buffer");
        // SAFETY: mapped upload buffer of 256 bytes.
        unsafe {
            src_ptr.cast::<u32>().write(0xCAFE_BABE);
            src_ptr.cast::<u32>().add(1).write(0x1337_C0DE);
        }
        // SAFETY: open command list and valid buffers.
        unsafe {
            list.list.ResourceBarrier(&[super::transition(
                &gpu_buf,
                D3D12_RESOURCE_STATE_COMMON,
                D3D12_RESOURCE_STATE_COPY_DEST,
            )]);
            list.list.CopyBufferRegion(&gpu_buf, 0, &upload, 0, 256);
            list.list.ResourceBarrier(&[super::transition(
                &gpu_buf,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            list.list.CopyBufferRegion(&readback, 0, &gpu_buf, 0, 256);
        }
        list.close();
        host.execute_sync_internal(&list);

        let mut mapped = std::ptr::null_mut();
        // SAFETY: GPU completed upload & copy before `execute_sync_internal` returned.
        unsafe {
            readback
                .Map(0, Some(&D3D12_RANGE { Begin: 0, End: 8 }), Some(&mut mapped))
                .expect("map readback");
            let words = std::slice::from_raw_parts(mapped.cast::<u32>(), 2);
            assert_eq!(words, &[0xCAFE_BABE, 0x1337_C0DE]);
            readback.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));
            assert!(host.device.GetDeviceRemovedReason().is_ok());
        }

        // Verify `reset_gen` bumps on full reset AND on `leave_open` fast reset.
        list.reset();
        let gen1 = list.reset_gen();
        assert_eq!(gen1, gen0 + 1);
        list.leave_open();
        list.reset();
        assert_eq!(list.reset_gen(), gen1 + 1);

        // Verify `with_constants_held` borrows `&ID3D12Resource` cleanly.
        let mut payload = [0x55AA_33CCu32; 16];
        let mut seen_gpu = 0u64;
        let ok = list.with_constants_held(
            payload.as_mut_ptr().cast::<u8>(),
            64,
            (0x1000, 7),
            |buf, gpu| {
                assert_ne!(buf.as_raw(), std::ptr::null_mut());
                seen_gpu = gpu;
                42u32
            },
        );
        assert_eq!(ok, Some(42));
        assert_ne!(seen_gpu, 0);
        assert!(list.has_recorded_work());
        list.close();
        list.reset();
        assert_eq!(host.log_messages(), None);
    }

    #[test]
    fn read_only_transition_and_buf_epoch_keep_caches_warm() {
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};
        let Some(host) = super::host() else {
            return;
        };
        let list = host.new_list().expect("new_list");
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 64,
            Height: 64,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
            ..Default::default()
        };
        let props = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let mut tex: Option<ID3D12Resource> = None;
        // SAFETY: plain default-heap 64x64 RGBA8 texture on our device.
        unsafe {
            host.device
                .CreateCommittedResource(
                    &props,
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_COMMON,
                    None,
                    &mut tex,
                )
                .expect("create texture");
        }
        let copy = std::sync::Arc::new(crate::resource::HostTexture::plain_for_test(
            tex.unwrap(),
            desc.Flags.0 as u32,
        ));

        const SHADER_RESOURCE: u32 = 0x40 | 0x80;
        const RENDER_TARGET: u32 = 0x4;

        let e0 = list.epoch();
        let b0 = list.buf_epoch();

        // First-use read-only transition hoists to prelude: must record work
        // without bumping `epoch` or `buf_epoch`.
        list.settle(&copy, SHADER_RESOURCE);
        assert!(list.has_recorded_work());
        assert_eq!(list.epoch(), e0, "vacant read-only settle must not nuke list epoch");
        assert_eq!(list.buf_epoch(), b0, "texture settle must not bump buf_epoch");

        // Repeated read-only transition is a no-op for both epochs.
        list.settle(&copy, SHADER_RESOURCE);
        assert_eq!(list.epoch(), e0);
        assert_eq!(list.buf_epoch(), b0);

        // State change to a write state bumps `epoch` but still leaves `buf_epoch` untouched.
        list.settle(&copy, RENDER_TARGET);
        let e1 = list.epoch();
        assert_ne!(e1, e0, "write state change must bump list epoch");
        assert_eq!(list.buf_epoch(), b0, "texture write transition must not bump buf_epoch");

        // Deferred CPU buffer copy bumps both `epoch` and `buf_epoch`.
        let src = [1u8; 16];
        let mut dst = [0u8; 16];
        list.defer_copy(dst.as_mut_ptr(), src.as_ptr(), src.len());
        let e2 = list.epoch();
        let b1 = list.buf_epoch();
        assert_ne!(e2, e1);
        assert_ne!(b1, b0);

        // Reset bumps both `epoch` and `buf_epoch`.
        list.close();
        list.reset();
        assert_ne!(list.epoch(), e2);
        assert_ne!(list.buf_epoch(), b1);
        assert_eq!(host.log_messages(), None);
    }

    #[test]
    fn present_swap_format_unblocks_hdr10_composite_and_preserves_sdr() {
        use super::present_swap_format;
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R10G10B10A2_TYPELESS,
            DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM,
        };
        // SDR default paths stay identical to before.
        assert_eq!(
            present_swap_format(DXGI_FORMAT_R8G8B8A8_UNORM, false, false, false),
            Some(DXGI_FORMAT_R8G8B8A8_UNORM)
        );
        assert_eq!(
            present_swap_format(DXGI_FORMAT_B8G8R8A8_UNORM, true, false, false),
            Some(DXGI_FORMAT_R8G8B8A8_UNORM)
        );
        assert_eq!(
            present_swap_format(DXGI_FORMAT_R10G10B10A2_UNORM, true, false, false),
            Some(DXGI_FORMAT_R8G8B8A8_UNORM)
        );
        assert_eq!(
            present_swap_format(DXGI_FORMAT_R10G10B10A2_UNORM, true, true, false),
            Some(DXGI_FORMAT_R10G10B10A2_UNORM)
        );

        // HDR10 display + 10-bit base preserves R10G10B10A2_UNORM for direct,
        // exposure-only, letterbox, and two-plane UI composite.
        assert_eq!(
            present_swap_format(DXGI_FORMAT_R10G10B10A2_TYPELESS, true, false, true),
            Some(DXGI_FORMAT_R10G10B10A2_UNORM)
        );
        assert_eq!(
            present_swap_format(DXGI_FORMAT_R10G10B10A2_UNORM, true, false, true),
            Some(DXGI_FORMAT_R10G10B10A2_UNORM)
        );
        assert_eq!(
            present_swap_format(DXGI_FORMAT_R10G10B10A2_UNORM, false, false, true),
            Some(DXGI_FORMAT_R10G10B10A2_UNORM)
        );

        // 8-bit SDR surface on an HDR display still uses RGBA8 SDR.
        assert_eq!(
            present_swap_format(DXGI_FORMAT_R8G8B8A8_UNORM, true, false, true),
            Some(DXGI_FORMAT_R8G8B8A8_UNORM)
        );
    }

    #[test]
    fn raytracing_tier_gate_requires_tier_1_1() {
        use super::{raytracing_supported, tier_text};
        use windows::Win32::Graphics::Direct3D12::{
            D3D12_RAYTRACING_TIER_1_0, D3D12_RAYTRACING_TIER_1_1, D3D12_RAYTRACING_TIER_NOT_SUPPORTED,
        };
        assert!(!raytracing_supported(None));
        assert!(!raytracing_supported(Some(D3D12_RAYTRACING_TIER_NOT_SUPPORTED.0)));
        assert!(!raytracing_supported(Some(D3D12_RAYTRACING_TIER_1_0.0)));
        assert!(raytracing_supported(Some(D3D12_RAYTRACING_TIER_1_1.0)));
        assert!(raytracing_supported(Some(D3D12_RAYTRACING_TIER_1_1.0 + 1)));
        assert_eq!(tier_text(D3D12_RAYTRACING_TIER_NOT_SUPPORTED.0), "none");
        assert_eq!(tier_text(D3D12_RAYTRACING_TIER_1_0.0), "1.0");
        assert_eq!(tier_text(D3D12_RAYTRACING_TIER_1_1.0), "1.1");
        assert_eq!(tier_text(D3D12_RAYTRACING_TIER_1_1.0 + 1), "1.1+");
    }

    #[test]
    fn present_params_honors_vsync_and_dlssg_vsync_capability() {
        use super::resolve_present_params;
        use windows::Win32::Graphics::Dxgi::{DXGI_PRESENT, DXGI_PRESENT_ALLOW_TEARING};
        // VSync off + tearing on -> interval 0 with ALLOW_TEARING.
        assert_eq!(
            resolve_present_params(false, true, false, None),
            (0, DXGI_PRESENT_ALLOW_TEARING, false)
        );
        // VSync off + tearing off -> interval 0 without tearing.
        assert_eq!(
            resolve_present_params(false, false, false, None),
            (0, DXGI_PRESENT(0), false)
        );
        // VSync on (no DLSS-G) -> interval 1, flags 0.
        assert_eq!(
            resolve_present_params(true, true, false, None),
            (1, DXGI_PRESENT(0), false)
        );
        // VSync on + DLSS-G reports supported -> interval 1, flags 0.
        assert_eq!(
            resolve_present_params(true, true, true, Some(true)),
            (1, DXGI_PRESENT(0), false)
        );
        // VSync on + DLSS-G explicitly reports unsupported -> interval 0, flags 0, blocked=true.
        assert_eq!(
            resolve_present_params(true, true, true, Some(false)),
            (0, DXGI_PRESENT(0), true)
        );
    }

    #[test]
    fn hitch_threshold_parses_defaults_and_disables_on_zero() {
        use super::parse_hitch_ms;
        assert_eq!(parse_hitch_ms(None), 65_000);
        assert_eq!(parse_hitch_ms(Some("bad")), 65_000);
        assert_eq!(parse_hitch_ms(Some("0")), 0);
        assert_eq!(parse_hitch_ms(Some(" 50 ")), 50_000);
    }

    #[test]
    fn per_monitor_dpi_scope_restores_the_thread_context() {
        use super::PerMonitorDpiAwareness;
        // Dynamically check GetThreadDpiAwarenessContext / AreDpiAwarenessContextsEqual if present.
        let (get_ctx, equal_ctx) = unsafe {
            let Ok(u32_mod) =
                windows::Win32::System::LibraryLoader::GetModuleHandleW(windows::core::w!("user32.dll"))
            else {
                return;
            };
            let Some(g) = windows::Win32::System::LibraryLoader::GetProcAddress(
                u32_mod,
                windows::core::s!("GetThreadDpiAwarenessContext"),
            ) else {
                return;
            };
            let Some(e) = windows::Win32::System::LibraryLoader::GetProcAddress(
                u32_mod,
                windows::core::s!("AreDpiAwarenessContextsEqual"),
            ) else {
                return;
            };
            (
                g,
                std::mem::transmute::<
                    unsafe extern "system" fn() -> isize,
                    unsafe extern "system" fn(isize, isize) -> i32,
                >(e),
            )
        };
        // SAFETY: only queries the current test thread's DPI awareness context.
        unsafe {
            let before = get_ctx();
            {
                let _scope = PerMonitorDpiAwareness::enter();
                let current = get_ctx();
                assert_ne!(equal_ctx(current, -4), 0);
            }
            let after = get_ctx();
            assert_ne!(equal_ctx(before, after), 0);
        }
    }

    #[test]
    fn chunk_spare_is_lifo_tracks_bytes_and_trims() {
        use super::{ChunkSpare, SCRATCH_CHUNK, SCRATCH_FIRST};
        let mut spare: ChunkSpare<u32> = ChunkSpare::new();
        let most = SCRATCH_FIRST * 2 + SCRATCH_CHUNK * 2 + 512;
        let mut returned = vec![
            (1, SCRATCH_FIRST),
            (2, SCRATCH_FIRST),
            (3, SCRATCH_CHUNK),
            (4, 256),
        ];
        spare.give(&mut returned, most);
        assert!(returned.is_empty(), "all chunks fit within budget");
        assert_eq!(spare.bytes, SCRATCH_FIRST * 2 + SCRATCH_CHUNK + 256);

        // LIFO order within each size bucket.
        assert_eq!(spare.take(SCRATCH_FIRST), Some(2));
        assert_eq!(spare.take(SCRATCH_CHUNK), Some(3));
        assert_eq!(spare.take(256), Some(4));
        assert_eq!(spare.take(SCRATCH_FIRST), Some(1));
        assert_eq!(spare.take(SCRATCH_FIRST), None);
        assert_eq!(spare.bytes, 0);

        // Over-budget chunks are returned in `chunks` so callers drop outside the lock.
        let mut overflow = vec![
            (10, SCRATCH_CHUNK),
            (11, SCRATCH_CHUNK),
            (12, SCRATCH_CHUNK),
        ];
        spare.give(&mut overflow, SCRATCH_CHUNK * 2);
        assert_eq!(overflow, vec![(12, SCRATCH_CHUNK)]);
        assert_eq!(spare.bytes, SCRATCH_CHUNK * 2);

        // `trim` drains oldest chunks first until <= keep.
        let trimmed = spare.trim(SCRATCH_CHUNK);
        assert_eq!(trimmed, vec![(10, SCRATCH_CHUNK)]);
        assert_eq!(spare.bytes, SCRATCH_CHUNK);
        assert_eq!(spare.take(SCRATCH_CHUNK), Some(11));
        assert_eq!(spare.bytes, 0);
    }

    #[test]
    fn hitch_copy_samples_separate_consecutive_frames() {
        use super::HitchCopies;
        let mut hc = HitchCopies::default();
        assert_eq!(hc.sample([1_000, 4096]), [1_000, 4096]);
        assert_eq!(hc.sample([2_500, 12_288]), [1_500, 8_192]);
        assert_eq!(hc.sample([2_500, 12_288]), [0, 0]);
    }

    #[test]
    fn hitch_copy_samples_straddle_the_second_counter_reset() {
        use super::HitchCopies;
        let mut hc = HitchCopies::default();
        assert_eq!(hc.sample([1_000, 2048]), [1_000, 2048]);
        // Work between last present sample (1000) and the 1-second drain (1700)
        // carries into the next frame after the atomic counters reset to 0.
        hc.drained([1_700, 6144]);
        assert_eq!(hc.sample([300, 1024]), [1_000, 5120]);
        assert_eq!(hc.sample([500, 2048]), [200, 1024]);
    }

    #[test]
    fn window_close_detection_and_lock_free_window_loss() {
        use std::sync::{
            Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        };
        use windows::Win32::UI::WindowsAndMessaging::{SC_CLOSE, SC_MINIMIZE, WM_CLOSE, WM_DESTROY, WM_SYSCOMMAND};

        assert!(super::is_close_message(WM_CLOSE, 0));
        assert!(super::is_close_message(WM_SYSCOMMAND, SC_CLOSE as usize));
        // Lower 4 bits of WM_SYSCOMMAND wParam are reserved by Windows.
        assert!(super::is_close_message(WM_SYSCOMMAND, (SC_CLOSE as usize) | 0x3));
        assert!(!super::is_close_message(WM_SYSCOMMAND, SC_MINIMIZE as usize));
        assert!(!super::is_close_message(WM_DESTROY, 0));

        // Only the presenting window matches once bound; before binding, any visible root matches.
        assert!(!super::close_target(0, 0, || true));
        assert!(super::close_target(0x100, 0x100, || false));
        assert!(!super::close_target(0x200, 0x100, || true));
        assert!(super::close_target(0x200, 0, || true));
        assert!(!super::close_target(0x200, 0, || false));

        // `finish_window_loss` must drop the presenter mutex BEFORE calling `end` and run only once.
        let presenter = Mutex::new(());
        let lost = AtomicBool::new(false);
        let calls = AtomicUsize::new(0);
        super::finish_window_loss(presenter.lock().unwrap(), &lost, || {
            assert!(presenter.try_lock().is_ok(), "presenter lock must be released before teardown");
            calls.fetch_add(1, Ordering::Relaxed);
        });
        super::finish_window_loss(presenter.lock().unwrap(), &lost, || {
            calls.fetch_add(1, Ordering::Relaxed);
        });
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn swap_buffers_env_clamps_two_to_four_and_defaults_three() {
        assert_eq!(super::parse_swap_buffers(None), 3);
        assert_eq!(super::parse_swap_buffers(Some("")), 3);
        assert_eq!(super::parse_swap_buffers(Some("invalid")), 3);
        assert_eq!(super::parse_swap_buffers(Some("1")), 2);
        assert_eq!(super::parse_swap_buffers(Some("2")), 2);
        assert_eq!(super::parse_swap_buffers(Some(" 3 ")), 3);
        assert_eq!(super::parse_swap_buffers(Some("4")), 4);
        assert_eq!(super::parse_swap_buffers(Some("8")), 4);
    }
}

