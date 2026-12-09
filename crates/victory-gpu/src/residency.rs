//! Host-memory admission for speculative texture work and reusable upload storage.
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;
static PRESSURED: AtomicBool = AtomicBool::new(false);
/// The card's share of the PC's memory (DXGI's non-local budget, which Windows
/// caps at half the RAM) is nearly used up: [`shared_levels`].
static SHARED_PRESSURED: AtomicBool = AtomicBool::new(false);
static SHARED_CRITICAL: AtomicBool = AtomicBool::new(false);
static HEADROOM: AtomicU64 = AtomicU64::new(u64::MAX);

fn memory_status() -> Option<MEMORYSTATUSEX> {
    // SAFETY: the API initializes the fields of a correctly sized structure.
    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    (unsafe { GlobalMemoryStatusEx(&mut status) } != 0).then_some(status)
}

/// What is left to commit, as the layer's decisions count it: what is left
/// under the system's commit limit now, plus what its pagefiles may still
/// grow by ([`commit_growth`]).
fn available_commit(status: &MEMORYSTATUSEX) -> u64 {
    commit_left(status.ullAvailPageFile, commit_growth(status))
}

/// The growth is not counted in the last 512 MiB under the limit of the
/// moment: those are for the title's own allocations until Windows has grown
/// a pagefile.
fn commit_left(now: u64, growth: u64) -> u64 {
    if now < 512 * MIB { now } else { now.saturating_add(growth) }
}

/// How much more the system's commit limit can grow: Windows grows a
/// system-managed pagefile (the default) when commit nears the limit, up to
/// three times the RAM (at least 4 GB) and an eighth of its volume, and a
/// custom one up to its maximum. Counting only the limit of the moment, the
/// layer declared "host memory pressure" with 0.9 GB left to commit while 23
/// GB of RAM was free (RTX 5070 Ti PC, 61.6 GB RAM, a 7.9 GB system-managed
/// pagefile that Windows grew to 13 GB in the same run), and then held
/// texture prefetch to 16 MB a frame (textures late). What a pagefile can
/// still grow by is also held to the free space of its volume, less 8 GB.
/// The pagefiles in use and their sizes are the system's word, their largest
/// sizes the registry's (`HKLM\SYSTEM\CurrentControlSet\Control\Session
/// Manager\Memory Management\PagingFiles`); all but the latter is looked at
/// again every 5 s.
/// `VICTORY_COMMIT_GROWTH=0`: the limit of the moment alone, as before.
fn commit_growth(status: &MEMORYSTATUSEX) -> u64 {
    static OFF: OnceLock<bool> = OnceLock::new();
    if *OFF.get_or_init(|| std::env::var_os("VICTORY_COMMIT_GROWTH").is_some_and(|v| v == "0")) {
        return 0;
    }
    static NEXT: AtomicU64 = AtomicU64::new(0);
    static GROWTH: AtomicU64 = AtomicU64::new(0);
    let now = crate::host::coarse_ms();
    let next = NEXT.load(Ordering::Relaxed);
    if now >= next && NEXT.compare_exchange(next, now.saturating_add(5000), Ordering::Relaxed, Ordering::Relaxed).is_ok() {
        static SET: OnceLock<Vec<String>> = OnceLock::new();
        let set = SET.get_or_init(|| memory_management("PagingFiles"));
        let files: Vec<(String, u64, u64)> = pagefiles_in_use()
            .into_iter()
            .filter_map(|(path, size)| {
                let root = format!(r"{}\", path.get(..2)?);
                let (total, free) = volume_space(&root)?;
                let managed = (3 * status.ullTotalPhys).max(4 * GIB).min(total / 8);
                let most = match set.iter().find_map(|entry| largest(entry, &path)) {
                    Some(Largest::Managed) => managed,
                    Some(Largest::Bytes(bytes)) => bytes,
                    // In use, but set up no more: it goes with the next start.
                    None => 0,
                };
                Some((root, most.saturating_sub(size), free))
            })
            .collect();
        static SAID: OnceLock<()> = OnceLock::new();
        SAID.get_or_init(|| {
            tracing::info!(
                volumes_growth_free = ?files,
                commit_limit_mib = status.ullTotalPageFile >> 20,
                "pagefiles: commit can grow beyond the limit of the moment (VICTORY_COMMIT_GROWTH=0: not counted)"
            );
        });
        GROWTH.store(room_to_grow(&files), Ordering::Relaxed);
    }
    GROWTH.load(Ordering::Relaxed)
}

/// What pagefiles can grow by together, from each one's volume, what it alone
/// could grow by and the volume's free space: on each volume no more than
/// that space less 8 GB.
fn room_to_grow(files: &[(String, u64, u64)]) -> u64 {
    let mut volumes: Vec<(&str, u64, u64)> = Vec::new();
    for (root, more, free) in files {
        match volumes.iter_mut().find(|v| v.0.eq_ignore_ascii_case(root)) {
            Some(v) => v.1 = v.1.saturating_add(*more),
            None => volumes.push((root, *more, *free)),
        }
    }
    volumes.iter().fold(0, |sum, v| sum.saturating_add(v.1.min(v.2.saturating_sub(8 * GIB))))
}

/// The pagefiles in use now: path (`D:\pagefile.sys`) and size in bytes (none
/// if the system does not say).
fn pagefiles_in_use() -> Vec<(String, u64)> {
    use windows_sys::Win32::System::ProcessStatus::{ENUM_PAGE_FILE_INFORMATION, K32EnumPageFilesW};
    const PAGE: u64 = 4096;
    unsafe extern "system" fn note(out: *mut std::ffi::c_void, file: *mut ENUM_PAGE_FILE_INFORMATION, path: *const u16) -> i32 {
        // SAFETY: the list given with the call, which waits for the last of
        // these, and what the system describes one file with.
        unsafe {
            let len = (0..).take_while(|&i| *path.add(i) != 0).count();
            let path = String::from_utf16_lossy(std::slice::from_raw_parts(path, len));
            (*out.cast::<Vec<(String, u64)>>()).push((path, (*file).TotalSize as u64 * PAGE));
        }
        1
    }
    let mut files: Vec<(String, u64)> = Vec::new();
    // SAFETY: a function of the kind asked for, and the list it fills.
    unsafe { K32EnumPageFilesW(Some(note), (&raw mut files).cast()) };
    files
}

/// The strings of a value of the memory manager's registry key (none if it
/// cannot be read).
fn memory_management(value: &str) -> Vec<String> {
    use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_MULTI_SZ, RegGetValueW};
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let key = wide(r"SYSTEM\CurrentControlSet\Control\Session Manager\Memory Management");
    let value = wide(value);
    let mut bytes = 0u32;
    // SAFETY: a size query, then the read into a buffer of that size.
    let sized = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_MULTI_SZ,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut bytes,
        )
    };
    if sized != 0 || bytes == 0 {
        return Vec::new();
    }
    let mut buffer = vec![0u16; (bytes as usize).div_ceil(2)];
    // SAFETY: as above; the buffer holds `bytes` bytes.
    let read = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_MULTI_SZ,
            std::ptr::null_mut(),
            buffer.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    if read != 0 {
        return Vec::new();
    }
    let len = (bytes as usize / 2).min(buffer.len());
    String::from_utf16_lossy(&buffer[..len]).split('\0').map(str::to_string).collect()
}

/// How large a pagefile may become.
#[derive(Debug, PartialEq)]
enum Largest {
    Managed,
    Bytes(u64),
}

/// What a `PagingFiles` entry, `<path> [<initial MB> <max MB>]`, says of the
/// pagefile at `path` (`None`: it is of another). No sizes, or zeros:
/// system-managed; `?:\pagefile.sys`: on the drive Windows chose.
fn largest(entry: &str, path: &str) -> Option<Largest> {
    let mut parts = entry.split_whitespace();
    let named = parts.next()?;
    let same = match named.strip_prefix('?') {
        Some(tail) => path.get(1..).is_some_and(|p| p.eq_ignore_ascii_case(tail)),
        None => path.eq_ignore_ascii_case(named),
    };
    let sizes: Vec<Option<u64>> = parts.map(|p| p.parse().ok()).collect();
    same.then(|| match sizes.as_slice() {
        [] | [Some(0), Some(0)] => Largest::Managed,
        [_, Some(max)] => Largest::Bytes(max.saturating_mul(MIB)),
        _ => Largest::Bytes(0),
    })
}

/// A volume's size and its free space, in bytes.
fn volume_space(root: &str) -> Option<(u64, u64)> {
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = root.encode_utf16().chain([0]).collect();
    let (mut free, mut total, mut total_free) = (0u64, 0u64, 0u64);
    // SAFETY: a path and three out-values of ours.
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, &mut total, &mut total_free) } != 0;
    ok.then_some((total, free))
}

/// The PC's memory in bytes: physical memory in all and free, what all programs may commit
/// (physical memory and page file) and what of that is left.
#[allow(dead_code)]
pub(crate) fn system_memory() -> Option<[u64; 4]> {
    let m = memory_status()?;
    Some([m.ullTotalPhys, m.ullAvailPhys, m.ullTotalPageFile, m.ullAvailPageFile])
}

/// With `VICTORY_MEMORY_MAP=1`: what the process has committed by kind, from a walk of its
/// address space on a thread of its own, logged with every line of the PC's memory (once a
/// minute). Off unless asked for: a query of a mapping of gigabytes holds up other threads'
/// memory calls for its length (89 ms was measured for the title's page pool).
#[allow(dead_code)]
pub(crate) fn memory_map_line() {
    static ASKED: OnceLock<bool> = OnceLock::new();
    if !*ASKED.get_or_init(|| crate::switch::on("VICTORY_MEMORY_MAP")) {
        return;
    }
    let spawned = std::thread::Builder::new().name("victory-memory-map".into()).spawn(|| {
        let started = std::time::Instant::now();
        let (regions, committed, sizes) = memory_map();
        let text: Vec<String> = MAP_KINDS.iter().zip(committed).map(|(kind, bytes)| format!("{kind} {} MB", bytes / MIB)).collect();
        tracing::info!(
            "memory map ({regions} regions, {} ms; VICTORY_MEMORY_MAP=1): committed: {}",
            started.elapsed().as_millis(),
            text.join("; ")
        );
        for (kind, tally) in sizes {
            let text: Vec<String> =
                tally.iter().map(|&(size, count, bytes)| format!("{count} of {} KB = {} MB", size >> 10, bytes / MIB)).collect();
            tracing::info!("memory map, {} by allocation size, the largest sums: {}", MAP_KINDS[kind], text.join("; "));
        }
    });
    if let Err(e) = spawned {
        tracing::warn!(error = %e, "no thread for the memory map");
    }
}

/// The kinds [`memory_map`] sums.
#[allow(dead_code)]
const MAP_KINDS: [&str; 7] = [
    "the title's heaps (private, console addresses)",
    "views of the title's pages (mapped, console addresses)",
    "write-combined (shared with the card: command lists, uploads)",
    "private allocations of 64 MB and more",
    "other private allocations",
    "files and other mappings at host addresses",
    "programs and libraries",
];

/// A kind's allocations by size: the size, how many, the bytes committed in them.
#[allow(dead_code)]
type Sizes = Vec<(usize, u64, u64)>;

#[allow(dead_code)]
fn memory_map() -> (usize, [u64; 7], Vec<(usize, Sizes)>) {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_FREE, MEM_IMAGE, MEM_MAPPED, MEMORY_BASIC_INFORMATION, PAGE_WRITECOMBINE, VirtualQuery,
    };
    let mut committed = [0u64; 7];
    let mut allocations: std::collections::HashMap<usize, (usize, usize, u64)> = std::collections::HashMap::new();
    let mut regions = 0usize;
    let mut at = 0usize;
    loop {
        // SAFETY: plain data filled in by the query.
        let mut m: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        if unsafe { VirtualQuery(at as *const _, &mut m, size_of_val(&m)) } == 0 {
            break;
        }
        if m.State != MEM_FREE {
            regions += 1;
            if m.State != MEM_COMMIT
                && let Some(a) = allocations.get_mut(&(m.AllocationBase as usize))
            {
                a.1 += m.RegionSize;
            }
        }
        if m.State == MEM_COMMIT {
            let kind = map_kind(m.AllocationBase as usize, m.RegionSize, m.Type == MEM_IMAGE, m.Type == MEM_MAPPED, m.Protect & PAGE_WRITECOMBINE != 0);
            committed[kind] += m.RegionSize as u64;
            if (2..=4).contains(&kind) {
                let a = allocations.entry(m.AllocationBase as usize).or_insert((kind, 0, 0));
                a.1 += m.RegionSize;
                a.2 += m.RegionSize as u64;
            }
        }
        let next = (m.BaseAddress as usize).saturating_add(m.RegionSize);
        if next <= at {
            break;
        }
        at = next;
    }
    let sizes = (2..=4).map(|kind| (kind, largest_sums(allocations.values().filter(|a| a.0 == kind).map(|a| (a.1, a.2))))).collect();
    (regions, committed, sizes)
}

#[allow(dead_code)]
fn largest_sums(allocations: impl Iterator<Item = (usize, u64)>) -> Sizes {
    let mut by_size: std::collections::HashMap<usize, (u64, u64)> = std::collections::HashMap::new();
    for (size, committed) in allocations {
        let sum = by_size.entry(size).or_default();
        sum.0 += 1;
        sum.1 += committed;
    }
    let mut all: Sizes = by_size.into_iter().map(|(size, (count, bytes))| (size, count, bytes)).collect();
    all.sort_by_key(|&(size, _, bytes)| (std::cmp::Reverse(bytes), size));
    all.truncate(8);
    all
}

#[allow(dead_code)]
fn map_kind(allocation: usize, size: usize, image: bool, mapped: bool, write_combined: bool) -> usize {
    const HOST: usize = 1 << 40;
    let console = allocation < HOST;
    if image {
        6
    } else if mapped {
        if console { 1 } else { 5 }
    } else if console {
        0
    } else if write_combined {
        2
    } else if size >= 64 << 20 {
        3
    } else {
        4
    }
}

// The texture sweep may run for seconds inside a single submitted frame.
static NEXT_COMMIT_SAMPLE: AtomicU64 = AtomicU64::new(0);
static AVAILABLE_COMMIT: AtomicU64 = AtomicU64::new(u64::MAX);
static RETRY_UPLOAD_AT: AtomicU64 = AtomicU64::new(0);

pub(crate) fn allocation_error(error: &windows::core::Error) {
    if error.code() == windows::Win32::Foundation::E_OUTOFMEMORY {
        RETRY_UPLOAD_AT.fetch_max(crate::host::coarse_ms().saturating_add(500), Ordering::Relaxed);
    }
}

thread_local! {
    static STAGING_DEFERRED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) fn note_staging_deferred() {
    STAGING_DEFERRED.set(true);
}

pub(crate) fn take_staging_deferred() -> bool {
    STAGING_DEFERRED.replace(false)
}

pub(crate) fn upload_refused() -> bool {
    crate::host::coarse_ms() < RETRY_UPLOAD_AT.load(Ordering::Relaxed)
}

fn sample_commit(now: u64) -> u64 {
    let next = NEXT_COMMIT_SAMPLE.load(Ordering::Relaxed);
    if now >= next
        && NEXT_COMMIT_SAMPLE
            .compare_exchange(next, now.saturating_add(32), Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        && let Some(status) = memory_status()
    {
        AVAILABLE_COMMIT.store(available_commit(&status), Ordering::Relaxed);
    }
    AVAILABLE_COMMIT.load(Ordering::Relaxed)
}

fn has_upload_reserve(commit: u64, bake: bool) -> bool {
    // Keep a protective floor against Rust/game OOM aborts without starving
    // bindless world textures or one-shot ped decoration bakes when steady-state
    // commit headroom sits in the 1-4 GiB range on 32 GiB hosts.
    commit >= if bake { 256 * MIB } else { 512 * MIB }
}

fn has_growth_reserve(commit: u64, bake: bool) -> bool {
    // Growing a fresh 64 MiB upload block for speculative bindless prefetch
    // requires more headroom than reusing slices already committed inside the
    // staging pool.
    commit >= if bake { 256 * MIB } else { 1024 * MIB }
}

/// Leave commit for game allocations and submissions already in flight while
/// still letting bindless textures and one-shot material bakes upload.
pub(crate) fn admit_texture_pass(bake: bool) -> bool {
    let now = crate::host::coarse_ms();
    if now < RETRY_UPLOAD_AT.load(Ordering::Relaxed) {
        return false;
    }
    has_upload_reserve(sample_commit(now), bake)
}

/// Whether the staging allocator may commit a brand-new OS upload buffer
/// (reusing existing free ranges in already-committed pool blocks stays open
/// whenever `admit_texture_pass` is true).
pub(crate) fn allow_staging_growth(bake: bool) -> bool {
    let now = crate::host::coarse_ms();
    if now < RETRY_UPLOAD_AT.load(Ordering::Relaxed) {
        return false;
    }
    // Under host memory pressure no new staging blocks outside the bake:
    // they are the PC's memory, which is what ran out.
    if pressured() && !bake {
        return false;
    }
    has_growth_reserve(sample_commit(now), bake)
}

/// The budgets of a smaller PC: with 32 GiB of RAM or less, or forced with
/// `VICTORY_RESIDENCY_LIMITED=1` (`=0` forces them off).
pub(crate) fn limited_host_ram() -> bool {
    static LIMITED: OnceLock<bool> = OnceLock::new();
    *LIMITED.get_or_init(|| {
        let forced = std::env::var("VICTORY_RESIDENCY_LIMITED").ok();
        let limited = match forced.as_deref() {
            Some("1") => true,
            Some("0") => false,
            _ => memory_status().is_some_and(|s| s.ullTotalPhys <= 32 * GIB),
        };
        if forced.is_some() {
            tracing::info!(limited, "host-memory budgets of a smaller PC (VICTORY_RESIDENCY_LIMITED)");
        }
        limited
    })
}

/// PCs with under 24 GiB of RAM: scale speculative caches down so shared L0
/// memory stays within Windows' half-RAM cap.
pub(crate) fn small_host_ram() -> bool {
    static SMALL: OnceLock<bool> = OnceLock::new();
    *SMALL.get_or_init(|| memory_status().is_some_and(|s| s.ullTotalPhys < 24 * GIB))
}

/// The default of a switch whose size follows [`small_host_ram`]: the value
/// read decides when given, else the small host's value or the large one's.
pub(crate) fn scaled_default(found: Option<u64>, small: u64, large: u64) -> u64 {
    found.unwrap_or(if small_host_ram() { small } else { large })
}

/// The least free physical RAM, in MiB, for making new card-side shadow
/// copies (`VICTORY_HOST_RAM_FLOOR_MB`, default 768; `0` turns the gate off).
/// Ported from Kelvaroq's 0091 host RAM floor: a run there died
/// `E_OUTOFMEMORY` with commit still showing 1,682 MB free but only
/// 147 MB of RAM resident — commit charge is not the resource that ran
/// out. Unlike [`limited_host_ram`] / [`small_host_ram`] (the machine's
/// total RAM, decided once), this looks at what is free right now.
pub(crate) fn host_ram_floor_mb() -> u64 {
    static FLOOR: OnceLock<u64> = OnceLock::new();
    *FLOOR.get_or_init(|| host_ram_floor_from(std::env::var("VICTORY_HOST_RAM_FLOOR_MB").ok().as_deref()))
}

/// `VICTORY_HOST_RAM_FLOOR_MB`'s value: the megabyte count it parses to
/// (default 768, junk reads as the default, clamped to 64 GiB).
fn host_ram_floor_from(value: Option<&str>) -> u64 {
    value
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(768)
        .min(1 << 26)
}

/// Whether new card-side shadow copies may be made with `avail` bytes of
/// free physical RAM: always when the floor is off or RAM could not be
/// asked (an unanswerable host counts as room, as in Kelvaroq's gate).
fn host_ram_ok_for(avail: Option<u64>, floor_mb: u64) -> bool {
    floor_mb == 0 || avail.is_none_or(|a| (a >> 20) >= floor_mb)
}

/// Whether a new card-side shadow copy may be made now: [`host_ram_ok_for`]
/// at the run's floor and the RAM available at this moment. Consulted only
/// where a copy is *optional* (a card-side shadow copy, `crate::shadow`):
/// paths that return host memory (uploads) are never gated on it.
pub(crate) fn host_ram_ok() -> bool {
    host_ram_ok_for(memory_status().map(|s| s.ullAvailPhys), host_ram_floor_mb())
}

/// `VICTORY_PRESSURE_RELATIVE=1` (off): host memory pressure by the PC's own
/// sizes ([`next_pressure_relative`]) instead of the fixed 3/4 GB to enter and
/// 5/6 GB to leave, which a 32 GB PC is under for all of play and a 16 GB
/// one would never leave; and under it the texture budget halves instead of
/// a flat 64 MB ([`prefetch_limit`]). Read once.
pub(crate) fn pressure_relative() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PRESSURE_RELATIVE").is_some_and(|v| v == "1"))
}

/// [`pressure_relative`]'s rule. Commit first: entered at a headroom of
/// max(3 GB, 8 % of the commit limit) or less, left at 1.5 times that.
/// Physical memory second, by the PC's RAM: entered at 6 % of it free or
/// less, left at 10 %. Either enters; both must clear to leave.
fn next_pressure_relative(was: bool, physical: u64, commit: u64, total_physical: u64, commit_limit: u64) -> bool {
    let commit_line = (3 * GIB).max(commit_limit / 100 * 8);
    let (physical_in, physical_out) = (total_physical / 100 * 6, total_physical / 10);
    if was {
        commit < commit_line / 2 * 3 || physical < physical_out
    } else {
        commit <= commit_line || physical <= physical_in
    }
}

fn next_pressure(was: bool, physical: u64, commit: u64) -> bool {
    if was {
        physical < 5 * GIB || commit < 6 * GIB
    } else {
        physical <= 3 * GIB || commit <= 4 * GIB
    }
}

/// Whether DXGI shared (L0) memory usage is pressured (85% enter / 75% exit)
/// and critical (95%). Windows caps non-local GPU memory at half of system RAM.
fn shared_levels(was: bool, usage: u64, budget: u64) -> (bool, bool) {
    if budget == 0 {
        return (false, false);
    }
    let percent = u128::from(usage) * 100 / u128::from(budget);
    let pressure = if was { percent >= 75 } else { percent >= 85 };
    (pressure, percent >= 95)
}

/// Samples the shared memory's use (once a second, by [`refresh`]).
/// `VICTORY_SHARED_PRESSURE=0`: not looked at, as before.
fn refresh_shared() {
    static ON: OnceLock<bool> = OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_SHARED_PRESSURE").is_none_or(|v| v != "0")) {
        return;
    }
    let Some([_, [budget, usage, ..]]) = crate::host::host().and_then(|h| h.video_memory_groups()) else {
        return;
    };
    let was = SHARED_PRESSURED.load(Ordering::Relaxed);
    let (pressure, critical) = shared_levels(was, usage, budget);
    SHARED_CRITICAL.store(critical, Ordering::Relaxed);
    if pressure != was {
        SHARED_PRESSURED.store(pressure, Ordering::Relaxed);
        if pressure {
            tracing::warn!(
                frame = crate::frame::current(),
                shared_used_mib = usage >> 20,
                shared_budget_mib = budget >> 20,
                buffer_mirror_span_mib = crate::shadow::live_span_bytes() >> 20,
                texture_staging_mib = crate::texture::live_staging_bytes() >> 20,
                "the card's share of the PC's memory is nearly used: limiting texture prefetch and idle upload storage (VICTORY_SHARED_PRESSURE=0: off)"
            );
        } else {
            tracing::info!(shared_used_mib = usage >> 20, shared_budget_mib = budget >> 20, "shared memory pressure cleared");
        }
    }
}

/// Called by the once-per-second submission sweep. A failed sample keeps the last good state.
pub(crate) fn refresh() {
    refresh_shared();
    let Some(status) = memory_status() else { return };
    let (physical, commit) = (status.ullAvailPhys, available_commit(&status));
    HEADROOM.store(physical.min(commit), Ordering::Relaxed);
    let was = PRESSURED.load(Ordering::Relaxed);
    // (Entered in the last 512 MiB, where the growth is not counted, it is not over right above them.)
    let next = if pressure_relative() {
        next_pressure_relative(was, physical, commit, status.ullTotalPhys, status.ullTotalPageFile)
    } else {
        next_pressure(was, physical, commit)
    };
    let pressure = next || was && status.ullAvailPageFile < 768 * MIB;
    {
        static WINDOW: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
        let now = crate::host::coarse_ms();
        if WINDOW[0].load(Ordering::Relaxed) == 0 {
            WINDOW[0].store(now, Ordering::Relaxed);
            WINDOW[1].store(now, Ordering::Relaxed);
        }
        let since_last = now.saturating_sub(WINDOW[1].swap(now, Ordering::Relaxed));
        if was || SHARED_PRESSURED.load(Ordering::Relaxed) {
            WINDOW[2].fetch_add(since_last, Ordering::Relaxed);
        }
        let seen = now.saturating_sub(WINDOW[0].load(Ordering::Relaxed));
        if seen >= 60_000 {
            let under = WINDOW[2].swap(0, Ordering::Relaxed);
            WINDOW[0].store(now, Ordering::Relaxed);
            let (seen, under) = (seen / 1000, under / 1000);
            tracing::info!(
                "host memory pressure in the last {seen} s: {under} s (physical free {} MB of {} MB, commit left {} MB of {} MB; \
                 VICTORY_PRESSURE_RELATIVE={})",
                physical >> 20,
                status.ullTotalPhys >> 20,
                commit >> 20,
                status.ullTotalPageFile >> 20,
                u8::from(pressure_relative()),
            );
        }
    }
    if pressure != was {
        PRESSURED.store(pressure, Ordering::Relaxed);
        if pressure {
            tracing::warn!(
                pid = std::process::id(),
                frame = crate::frame::current(),
                physical_free_mib = physical >> 20,
                available_commit_mib = commit >> 20,
                under_commit_limit_mib = status.ullAvailPageFile >> 20,
                buffer_mirror_span_mib = crate::shadow::live_span_bytes() >> 20,
                texture_staging_mib = crate::texture::live_staging_bytes() >> 20,
                spare_scratch_mib = crate::host::ALIVE[4].load(Ordering::Relaxed) >> 20,
                read_back_pool_mib = crate::texback::pool_bytes() >> 20,
                game_filled_gpu_texture_mib = crate::resource::KINDS[1].load(Ordering::Relaxed) >> 20,
                "host memory pressure: limiting texture prefetch and idle upload storage"
            );
        } else {
            tracing::info!(physical_free_mib = physical >> 20, available_commit_mib = commit >> 20, "host memory pressure cleared");
        }
    }
}

pub(crate) fn headroom() -> Option<u64> {
    let bytes = HEADROOM.load(Ordering::Relaxed);
    (bytes != u64::MAX).then_some(bytes)
}

pub(crate) fn pressured() -> bool {
    PRESSURED.load(Ordering::Relaxed) || SHARED_PRESSURED.load(Ordering::Relaxed)
}

/// True when commit is close to running out: 4 GiB or less of it left, or
/// [`critical_commit`]. Not "host memory pressure" ([`pressured`]), which a
/// PC of 32 GB is under for all of play; for caches whose absence costs
/// time on every frame (`shadow::snapshot_pool_cap`, `ahead`).
#[allow(dead_code)]
pub(crate) fn commit_close() -> bool {
    sample_commit(crate::host::coarse_ms()) <= 4 * GIB || critical_commit()
}

/// True when OS commit headroom is critically low (< 1.5 GiB), DXGI shared
/// (L0) memory usage is >= 95%, or an allocation just failed with
/// `E_OUTOFMEMORY`, requiring emergency throttling.
pub(crate) fn critical_commit() -> bool {
    let now = crate::host::coarse_ms();
    now < RETRY_UPLOAD_AT.load(Ordering::Relaxed)
        || SHARED_CRITICAL.load(Ordering::Relaxed)
        || sample_commit(now) < 1536 * MIB
}

/// A soft per-frame admission limit. A single texture can cross it. The
/// queue retains unserved slots so they can be retried on later frames.
pub(crate) fn prefetch_limit(bytes: u64, pressure: bool, critical: bool, limited: bool, staging: u64) -> u64 {
    if critical {
        bytes.min(16 << 20)
    } else if pressure && pressure_relative() && !(limited && staging >= GIB) {
        // (Graded: half the budget, not a cliff.)
        bytes / 2
    } else if pressure || (limited && staging >= GIB) {
        bytes.min(64 << 20)
    } else {
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_memory_pressure_has_a_gap_and_a_critical_level() {
        let budget = 12 * GIB;
        assert_eq!(shared_levels(false, budget / 100 * 80, budget), (false, false));
        assert_eq!(shared_levels(false, budget / 100 * 86, budget), (true, false));
        assert_eq!(shared_levels(true, budget / 100 * 80, budget), (true, false));
        assert_eq!(shared_levels(true, budget / 100 * 70, budget), (false, false));
        assert_eq!(shared_levels(false, budget / 100 * 96, budget), (true, true));
        assert_eq!(shared_levels(false, 5, 0), (false, false));
    }

    #[test]
    fn allocations_are_summed_by_size_largest_first() {
        let sums = largest_sums([(4 << 20, 4 << 20), (64 << 10, 64 << 10), (4 << 20, 1 << 20), (64 << 10, 64 << 10)].into_iter());
        assert_eq!(sums, vec![(4 << 20, 2, 5 << 20), (64 << 10, 2, 128 << 10)]);
        assert_eq!(largest_sums((1..=20usize).map(|n| (n << 12, 4096))).len(), 8);
    }

    #[test]
    fn a_region_is_the_titles_or_the_hosts_by_its_address() {
        let (console, host) = (0x4_0000_0000usize, 0x200_0000_0000usize);
        assert_eq!(map_kind(console, 1 << 20, false, false, false), 0);
        assert_eq!(map_kind(console, 1 << 30, false, true, false), 1);
        assert_eq!(map_kind(host, 4 << 20, false, false, true), 2);
        assert_eq!(map_kind(host, 64 << 20, false, false, false), 3);
        assert_eq!(map_kind(host, 1 << 20, false, false, false), 4);
        assert_eq!(map_kind(host, 1 << 20, false, true, false), 5);
        assert_eq!(map_kind(host, 1 << 20, true, false, false), 6);
    }

    #[test]
    fn paging_file_entries_match_by_path_and_drive_wildcard() {
        let of = largest;
        assert_eq!(of(r"?:\pagefile.sys", r"C:\pagefile.sys"), Some(Largest::Managed));
        assert_eq!(of(r"C:\pagefile.sys 0 0", r"c:\pagefile.sys"), Some(Largest::Managed));
        assert_eq!(of(r"D:\pagefile.sys 4096 16384", r"d:\pagefile.sys"), Some(Largest::Bytes(16384 * MIB)));
        assert_eq!(of(r"D:\pagefile.sys 4096 16384", r"C:\pagefile.sys"), None);
        assert_eq!(of(r"?:\pagefile.sys", r"C:\swapfile.sys"), None);
        assert_eq!(of("", r"C:\pagefile.sys"), None);
        assert_eq!(of(r"C:\pagefile.sys 16384", r"C:\pagefile.sys"), Some(Largest::Bytes(0)));
        assert_eq!(of(r"C:\pagefile.sys much more", r"C:\pagefile.sys"), Some(Largest::Bytes(0)));
    }

    #[test]
    fn pagefiles_grow_no_further_than_their_volumes_let_them() {
        let room = |files: &[(&str, u64, u64)]| {
            room_to_grow(&files.iter().map(|f| (f.0.to_string(), f.1 * GIB, f.2 * GIB)).collect::<Vec<_>>()) / GIB
        };
        assert_eq!(room(&[("C:\\", 24, 100)]), 24);
        assert_eq!(room(&[("C:\\", 24, 18)]), 10);
        assert_eq!(room(&[("C:\\", 24, 5)]), 0);
        assert_eq!(room(&[("C:\\", 24, 40), ("c:\\", 24, 40)]), 32);
        assert_eq!(room(&[("C:\\", 0, 500), ("D:\\", 91, 8)]), 0);
        assert_eq!(room(&[("C:\\", 92, 8), ("D:\\", 4, 500)]), 4);
        assert_eq!(room(&[]), 0);
    }

    #[test]
    fn pagefiles_in_use_are_listed_with_their_sizes() {
        let files = pagefiles_in_use();
        assert!(files.iter().all(|(path, size)| !path.is_empty() && *size > 0), "{files:?}");
    }

    #[test]
    fn growth_is_counted_but_not_at_the_very_limit() {
        assert_eq!(commit_left(GIB, 20 * GIB), 21 * GIB);
        assert_eq!(commit_left(GIB, 0), GIB);
        assert_eq!(commit_left(511 * MIB, 20 * GIB), 511 * MIB);
        assert_eq!(commit_left(u64::MAX, GIB), u64::MAX);
    }

    #[test]
    fn bake_and_lookahead_leave_room_for_live_game_allocations() {
        for (commit, bake, lookahead, growth) in [
            (128 * MIB, false, false, false),
            (256 * MIB, true, false, false),
            (512 * MIB, true, true, false),
            (768 * MIB, true, true, false),
            (1024 * MIB, true, true, true),
        ] {
            assert_eq!(has_upload_reserve(commit, true), bake);
            assert_eq!(has_upload_reserve(commit, false), lookahead);
            assert_eq!(has_growth_reserve(commit, false), growth);
        }
    }

    #[test]
    fn relative_pressure_goes_by_the_pcs_own_sizes() {
        let r = next_pressure_relative;
        assert!(!r(false, 2560 * MIB, 26 * GIB, 32 * GIB, 64 * GIB));
        assert!(r(false, 1800 * MIB, 26 * GIB, 32 * GIB, 64 * GIB));
        assert!(r(false, 8 * GIB, 5 * GIB, 32 * GIB, 64 * GIB));
        assert!(r(true, 3 * GIB, 26 * GIB, 32 * GIB, 64 * GIB));
        assert!(!r(true, 4 * GIB, 26 * GIB, 32 * GIB, 64 * GIB));
        assert!(r(true, 8 * GIB, 7 * GIB, 32 * GIB, 64 * GIB));
        assert!(!r(false, 1200 * MIB, 10 * GIB, 16 * GIB, 32 * GIB));
        assert!(r(false, 900 * MIB, 10 * GIB, 16 * GIB, 32 * GIB));
        assert!(r(false, 4 * GIB, 3 * GIB, 16 * GIB, 32 * GIB));
    }

    #[test]
    fn either_constraint_enters_pressure_and_both_must_recover() {
        assert!(next_pressure(false, 12 * GIB, 4 * GIB));
        assert!(next_pressure(false, 3 * GIB, 16 * GIB));
        assert!(next_pressure(true, 4 * GIB, 7 * GIB));
        assert!(next_pressure(true, 6 * GIB, 5 * GIB));
        assert!(!next_pressure(true, 5 * GIB, 6 * GIB));
        assert!(!next_pressure(false, 4 * GIB, 5 * GIB));
    }

    #[test]
    fn prefetch_respects_existing_budgets_and_resumes_after_recovery() {
        assert_eq!(prefetch_limit(512 << 20, false, false, true, GIB), 64 << 20);
        assert_eq!(prefetch_limit(512 << 20, false, false, true, GIB - 1), 512 << 20);
        assert_eq!(prefetch_limit(512 << 20, false, false, false, 2 * GIB), 512 << 20);
        assert_eq!(prefetch_limit(0, true, true, false, 0), 0);
        assert_eq!(prefetch_limit(8 << 20, true, true, false, 0), 8 << 20);
        assert_eq!(prefetch_limit(512 << 20, true, false, false, 0), 64 << 20);
        assert_eq!(prefetch_limit(512 << 20, true, true, false, 0), 16 << 20);
        assert_eq!(prefetch_limit(192 << 20, false, false, false, 0), 192 << 20);
    }

    #[test]
    fn the_ram_floor_is_a_megabyte_count_with_a_sane_default() {
        assert_eq!(host_ram_floor_from(None), 768);
        assert_eq!(host_ram_floor_from(Some("512")), 512);
        assert_eq!(host_ram_floor_from(Some(" 0 ")), 0);
        assert_eq!(host_ram_floor_from(Some("soon")), 768);
        assert_eq!(host_ram_floor_from(Some("768")), 768);
        // A huge count is clamped, not overflowed.
        assert_eq!(host_ram_floor_from(Some("999999999999")), 1 << 26);
        assert_eq!(host_ram_floor_from(Some(&u64::MAX.to_string())), 1 << 26);
    }

    #[test]
    fn the_measured_death_state_is_not_room() {
        // 147 MiB resident free with a 768 MiB floor: no new card-side copies.
        assert!(!host_ram_ok_for(Some(147 << 20), 768));
        assert!(host_ram_ok_for(Some(768 << 20), 768));
        assert!(!host_ram_ok_for(Some((768 << 20) - (1 << 20)), 768));
    }

    #[test]
    fn unknown_ram_and_a_zero_floor_count_as_room() {
        assert!(host_ram_ok_for(None, 768));
        assert!(host_ram_ok_for(Some(0), 0));
        assert!(host_ram_ok_for(None, 0));
    }
}
