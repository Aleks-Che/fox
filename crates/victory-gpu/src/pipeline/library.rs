//! Compiled host pipelines kept on disk, and the title pipelines worth
//! starting early (decision 0007, "Pipeline cache").
//!
//! 1. Every host pipeline goes into the host's pipeline library, named by
//!    a hash of all that its host description holds (the translated
//!    shaders' code, which changes when a translation does, our root
//!    signature, the graphics state). The library is saved under the cache
//!    folder for the active adapter (`adapters/<kind>-<ven>-<dev>-<subsys>-<rev>`).
//!    The host still checks compatibility with the adapter, driver and
//!    pipeline descriptions.
//! 2. The title pipelines a run drew or dispatched with are listed by a key
//!    known when the title creates them (their shader containers and
//!    graphics state); later runs can hand those to the workers at creation.
//!
//! Library calls overlap: the host documents the library as safe to use
//! from several threads, with one exception kept here: two loads of the same
//! pipeline are made one after the other ([`same_name`]).
//! `VICTORY_LIBRARY_LOCK=1`: one call at a time, as before.
//!
//! The library's file is mapped, not read into memory ([`Blob`]), with the
//! file handle kept open while mapped ([`holds`]) so replacing the file
//! under a mapping never turns unpaged regions into zeros.
//! `VICTORY_LIBRARY_MAP=0`: read and written through fallible buffers ([`zeroed`]).
//! `VICTORY_LIBRARY_HANDLE=0`: closed after mapping.
//! `VICTORY_LIBRARY_STORE_LATER=1`: hands pipelines out during a save and
//! stores them once the save finishes.
//! `VICTORY_LIBRARY_REBUILD`: rebuilds the library with only this run's
//! pipelines (`1` this run, `0` never; unset: when entries >= 2x used & >= 2000).
//! `VICTORY_LIBRARY_KEEP_MB`: compacts libraries larger than N MiB at exit
//! (default 1024, `0` off) using a deduplicated live pipeline set ([`LivePipelines`]).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, RwLock, TryLockError};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory2, DXGI_ADAPTER_DESC1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_CREATE_FACTORY_FLAGS, IDXGIAdapter1, IDXGIFactory4,
};
use windows::core::{HSTRING, Interface, PCWSTR};

static DIR: OnceLock<PathBuf> = OnceLock::new();

/// Sets the shared list directory and the root for adapter libraries.
pub fn use_pipeline_cache(dir: PathBuf) {
    let _ = DIR.set(dir);
}

/// The folder the library is kept in.
pub(super) fn folder() -> Option<PathBuf> {
    DIR.get().cloned()
}

/// The shared library folder configured by `VICTORY_LIBRARY_DIR`, if set
/// and non-empty.
fn shared_library_dir() -> Option<&'static Path> {
    static SHARED: OnceLock<Option<PathBuf>> = OnceLock::new();
    SHARED
        .get_or_init(|| std::env::var_os("VICTORY_LIBRARY_DIR").filter(|v| !v.is_empty()).map(PathBuf::from))
        .as_deref()
}

/// The root folder of the library's file itself: `VICTORY_LIBRARY_DIR`, else
/// the cache folder. The early and slow lists stay per cache folder.
fn library_dir() -> Option<PathBuf> {
    shared_library_dir().map(PathBuf::from).or_else(folder)
}

/// The lock a run holds on [`LOCK_FILE`] in `dir` while it writes the
/// library's file there, so that two runs sharing it do not write one
/// temporary file at once. Tried for `wait`; `None` if another run still
/// holds it.
fn writer(dir: &Path, wait: std::time::Duration) -> Option<std::fs::File> {
    let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join(LOCK_FILE)).ok()?;
    let began = std::time::Instant::now();
    loop {
        #[allow(clippy::incompatible_msrv)]
        match file.try_lock() {
            Ok(()) => return Some(file),
            Err(std::fs::TryLockError::WouldBlock) if began.elapsed() < wait => {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(_) => return None,
        }
    }
}

/// Host pipelines created, loaded from the library, and title pipelines
/// started at creation, since the start.
pub(crate) static MADE: AtomicU64 = AtomicU64::new(0);
pub(crate) static LOADED: AtomicU64 = AtomicU64::new(0);
pub(crate) static EARLY: AtomicU64 = AtomicU64::new(0);
/// For the memory lines: the bytes of the library's file, kept in memory
/// while the library lives, and the bytes the last save wrote.
pub(crate) static BLOB: AtomicU64 = AtomicU64::new(0);
pub(crate) static SAVED: AtomicU64 = AtomicU64::new(0);

/// Whether the library's file is mapped ([`Blob`]) and saved through a
/// mapping. On by default; `VICTORY_LIBRARY_MAP=0` uses buffers, as before.
fn mapped() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LIBRARY_MAP").is_none_or(|v| v != "0"))
}

/// Whether the mapped library file's handle is kept open while it is
/// mapped. On by default; `VICTORY_LIBRARY_HANDLE=0` closes it after mapping.
fn holds() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LIBRARY_HANDLE").is_none_or(|v| v != "0"))
}

/// A whole file mapped into memory: read-only (the library's file) or
/// writable (the file a save fills). Unmapped when dropped.
struct Mapped {
    at: windows_sys::Win32::System::Memory::MEMORY_MAPPED_VIEW_ADDRESS,
    len: usize,
    /// The file, for a mapping made by [`Mapped::open`] ([`holds`]): open
    /// until after the view is unmapped, so that the file a rename took
    /// the name from keeps its contents for the view.
    _file: Option<std::fs::File>,
}

impl Mapped {
    /// Maps `file` (`len` bytes, not zero) for reading, or for reading and
    /// writing.
    fn map(file: &std::fs::File, len: usize, write: bool) -> Option<Mapped> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Memory::{
            CreateFileMappingW, FILE_MAP_READ, FILE_MAP_WRITE, MapViewOfFile, PAGE_READONLY, PAGE_READWRITE,
        };
        if len == 0 {
            return None;
        }
        // SAFETY: a file we hold open; the view keeps the file's pages
        // after the mapping object and the file are closed.
        let at = unsafe {
            let mapping = CreateFileMappingW(
                file.as_raw_handle(),
                std::ptr::null(),
                if write { PAGE_READWRITE } else { PAGE_READONLY },
                0,
                0,
                std::ptr::null(),
            );
            if mapping.is_null() {
                return None;
            }
            let at = MapViewOfFile(mapping, if write { FILE_MAP_WRITE } else { FILE_MAP_READ }, 0, 0, 0);
            CloseHandle(mapping);
            at
        };
        (!at.Value.is_null()).then_some(Mapped { at, len, _file: None })
    }

    /// The file at `path`, mapped for reading; `None` if it is not there,
    /// is empty or cannot be mapped.
    fn open(path: &Path) -> Option<Mapped> {
        Mapped::open_holding(path, holds())
    }

    /// As [`Mapped::open`]; `hold` says whether the file stays open with
    /// the mapping.
    fn open_holding(path: &Path, hold: bool) -> Option<Mapped> {
        // Opened as the standard library opens a file to read: others may
        // read, write, rename and delete it meanwhile, so a save still
        // renames the new library over this one.
        let file = std::fs::File::open(path).ok()?;
        let len = usize::try_from(file.metadata().ok()?.len()).ok()?;
        let mut mapped = Mapped::map(&file, len, false)?;
        if hold {
            mapped._file = Some(file);
        }
        Some(mapped)
    }

    /// A new file of `len` bytes at `path` (replacing what is there),
    /// mapped for writing.
    fn create(path: &Path, len: usize) -> Option<Mapped> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .ok()?;
        file.set_len(len as u64).ok()?;
        Mapped::map(&file, len, true)
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: the view holds `len` readable bytes until dropped.
        unsafe { std::slice::from_raw_parts(self.at.Value.cast(), self.len) }
    }

    /// Only for a view made by [`Mapped::create`].
    fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: a writable view of `len` bytes, ours alone.
        unsafe { std::slice::from_raw_parts_mut(self.at.Value.cast(), self.len) }
    }
}

impl Drop for Mapped {
    fn drop(&mut self) {
        // SAFETY: our view.
        unsafe { windows_sys::Win32::System::Memory::UnmapViewOfFile(self.at) };
    }
}

/// The bytes a library is made from: the host reads them for as long as
/// the library lives, so they are kept beside it.
enum Blob {
    /// No file (an empty library).
    None,
    /// The file read into memory (`VICTORY_LIBRARY_MAP=0`, tests, or a file
    /// that could not be mapped).
    Held(Vec<u8>),
    /// The file itself, mapped.
    Mapped(Mapped),
}

impl Blob {
    /// Distinguishes a missing library from one present but unreadable.
    /// An empty file counts as present.
    fn read(path: &Path) -> std::io::Result<Option<Blob>> {
        if mapped()
            && let Some(file) = Mapped::open(path)
        {
            return Ok(Some(Blob::Mapped(file)));
        }
        match std::fs::read(path) {
            Ok(bytes) => Ok(Some(if bytes.is_empty() { Blob::None } else { Blob::Held(bytes) })),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The library file in `dir`: a library a save left beside it
    /// ([`NEXT_FILE`]) takes its place first.
    #[cfg(test)]
    fn of(dir: &Path) -> Blob {
        read_scoped(dir).ok().flatten().unwrap_or(Blob::None)
    }

    fn bytes(&self) -> &[u8] {
        match self {
            Blob::None => &[],
            Blob::Held(bytes) => bytes,
            Blob::Mapped(file) => file.bytes(),
        }
    }
}

/// The mapped library file's view (address, bytes; 0: not mapped), when a
/// pipeline was last loaded from the library (`crate::host::now_ms`), and
/// whether the view's pages were let go since ([`trim`]).
static VIEW: [std::sync::atomic::AtomicUsize; 2] = [const { std::sync::atomic::AtomicUsize::new(0) }; 2];
static LOADED_AT: AtomicU64 = AtomicU64::new(0);
static TRIMMED: AtomicBool = AtomicBool::new(false);
/// The bytes of the view let go so far, for the memory line.
pub(crate) static TRIMMED_BYTES: AtomicU64 = AtomicU64::new(0);
/// When the view's pages were last let go (`crate::host::now_ms`), and how
/// often and when a save of this run last renamed a new library over the
/// mapped file: for [`removal_note`].
static TRIMMED_AT: AtomicU64 = AtomicU64::new(0);
static REPLACED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The library calls running now: thread, what (load, make, store,
/// serialise), the pipeline, and since when (`crate::host::now_us`).
static CALLS: Mutex<Vec<(u32, &'static str, String, u64)>> = Mutex::new(Vec::new());

thread_local! {
    /// The pipeline this thread is making (its shaders), for [`CALLS`].
    static LABEL: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    /// Whether the pipeline this thread makes has static samplers
    /// ([`with_static_samplers`]).
    static STATIC_SAMPLERS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The library name of the pipeline [`pipeline`] was last asked for on this
    /// thread, taken by `make` to note it in the warm manifest
    /// ([`super::manifest`]). `None` until asked for another, or when the
    /// library was bypassed (no persisted blob to name).
    static LAST_NAME: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// The library name [`pipeline`] was last asked for on this thread, taken (so
/// `None` until it is asked for another): what the warm manifest keeps against
/// a title pipeline's key.
pub(crate) fn take_last_name() -> Option<String> {
    LAST_NAME.with(|name| name.borrow_mut().take())
}

/// The folder the warm manifest is kept in: beside the library's blobs (the
/// adapter-scoped cache dir), or the shared pipelines folder. `None` without a
/// library folder.
pub(crate) fn manifest_dir() -> Option<PathBuf> {
    library().and_then(|l| l.cache.clone()).or_else(folder)
}

/// Whether the library's blob file is on disk (the warm manifest passes a
/// pipeline over only when its persisted form is there to load). Read once:
/// the file's presence at the start is what the early pass decides by.
pub(crate) fn blob_on_disk() -> bool {
    static ON_DISK: OnceLock<bool> = OnceLock::new();
    *ON_DISK.get_or_init(|| {
        manifest_dir().is_some_and(|dir| {
            [LIBRARY_FILE, NEXT_FILE].iter().any(|f| {
                std::fs::metadata(dir.join(f)).is_ok_and(|m| m.is_file() && m.len() > 0)
            })
        })
    })
}

/// The pipelines this thread makes while the guard lives have static samplers
/// (`samplers`): they are compiled directly and never loaded from or stored in
/// the library unless `VICTORY_LIBRARY_STATIC_SAMPLERS=1`.
///
/// NVIDIA drivers embed static-sampler table indices into cached PSOs; across
/// runs with different root-signature creation orders, a loaded PSO can read
/// through the wrong sampler (e.g. unfiltered 3D color-grading LUTs in
/// `PS_CompositeNMB`).
pub(crate) fn with_static_samplers(samplers: bool) -> StaticSamplers {
    StaticSamplers(STATIC_SAMPLERS.replace(samplers && !static_samplers_kept()))
}

/// Guard restoring [`STATIC_SAMPLERS`] on drop.
pub(crate) struct StaticSamplers(bool);

impl Drop for StaticSamplers {
    fn drop(&mut self) {
        STATIC_SAMPLERS.set(self.0);
    }
}

/// `VICTORY_LIBRARY_STATIC_SAMPLERS=1`: pipelines with static samplers are
/// loaded from and stored in the library too.
fn static_samplers_kept() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LIBRARY_STATIC_SAMPLERS").is_some_and(|v| v == "1"))
}

/// Names the pipeline this thread makes next.
pub(crate) fn label(text: String) {
    LABEL.with(|l| *l.borrow_mut() = text);
}

/// A library call of this thread, listed in [`CALLS`] until dropped.
struct Call(u32, u64);

fn call(what: &'static str, name: &str) -> Call {
    let (thread, since) = (crate::host::thread_id(), crate::host::now_us());
    let label = LABEL.with(|l| l.borrow().clone());
    CALLS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((thread, what, format!("{name} {label}"), since));
    Call(thread, since)
}

impl Drop for Call {
    fn drop(&mut self) {
        CALLS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|c| (c.0, c.3) != (self.0, self.1));
    }
}

/// For the report when the host device is removed: the library calls
/// running at that moment, whether this run replaced the mapped file and
/// let its pages go, and how many pages of the mapping read as zeros now.
pub(crate) fn removal_note() -> String {
    use std::fmt::Write;
    let now = crate::host::now_us();
    let mut text = String::from("pipeline library: ");
    {
        let calls = CALLS.lock().unwrap_or_else(|e| e.into_inner());
        if calls.is_empty() {
            text.push_str("no call running");
        }
        for (i, (thread, what, name, since)) in calls.iter().enumerate() {
            let _ = write!(
                text,
                "{}{what} of {name} running for {:.1} ms on thread {thread}",
                if i == 0 { "" } else { ", " },
                now.saturating_sub(*since) as f64 / 1000.0
            );
        }
    }
    let (at, len) = (VIEW[0].load(Ordering::Relaxed), VIEW[1].load(Ordering::Relaxed));
    if at == 0 {
        text.push_str("; its file is not mapped");
        return text;
    }
    let ago = |ms: u64| crate::host::now_ms().saturating_sub(ms) as f64 / 1000.0;
    let _ = write!(
        text,
        "; its file is mapped ({len} bytes), the handle {}",
        if holds() { "kept open" } else { "closed (VICTORY_LIBRARY_HANDLE=0)" }
    );
    match REPLACED[0].load(Ordering::Relaxed) {
        0 => text.push_str("; this run has not replaced the file"),
        n => {
            let _ = write!(
                text,
                "; this run replaced the file under the mapping {n} times, last {:.1} s ago",
                ago(REPLACED[1].load(Ordering::Relaxed))
            );
        }
    }
    if TRIMMED_BYTES.load(Ordering::Relaxed) > 0 {
        let _ = write!(text, "; its pages were last let go {:.1} s ago", ago(TRIMMED_AT.load(Ordering::Relaxed)));
    }
    // Within two seconds: pages not in memory come from the disk.
    let started = std::time::Instant::now();
    // SAFETY: the view lives as long as the library, which is never dropped.
    let bytes = unsafe { std::slice::from_raw_parts(at as *const u8, len) };
    let (mut zero, mut looked, mut first) = (0u64, 0u64, None);
    for (n, page) in bytes.chunks(4096).enumerate() {
        if n.is_multiple_of(4096) && started.elapsed() > std::time::Duration::from_secs(2) {
            break;
        }
        looked += 1;
        if page.iter().all(|&b| b == 0) {
            zero += 1;
            if first.is_none() {
                first = Some(n);
            }
        }
    }
    let _ = write!(text, "; {zero} of the {looked} pages looked at read as zeros now");
    if let Some(first) = first {
        let _ = write!(text, " (the first is page {first}): the library's contents were lost there");
    }
    text
}

/// Lets the mapped library file's pages go from the process's memory once
/// no pipeline has been loaded for ten seconds.
/// `VICTORY_LIBRARY_TRIM=0`: the pages stay until Windows takes them.
pub(crate) fn trim() {
    static ON: OnceLock<bool> = OnceLock::new();
    let (at, len) = (VIEW[0].load(Ordering::Relaxed), VIEW[1].load(Ordering::Relaxed));
    if at == 0
        || TRIMMED.load(Ordering::Relaxed)
        || !*ON.get_or_init(|| std::env::var_os("VICTORY_LIBRARY_TRIM").is_none_or(|v| v != "0"))
    {
        return;
    }
    let quiet_ms = crate::host::ram_idle_ms(crate::host::available_physical_ram());
    if crate::host::now_ms() < LOADED_AT.load(Ordering::Relaxed) + quiet_ms
        || TRIMMED.swap(true, Ordering::Relaxed)
    {
        return;
    }
    let work = move || {
        // SAFETY: the view lives as long as the library, which is never dropped.
        unsafe { windows_sys::Win32::System::Memory::VirtualUnlock(at as *const _, len) };
        TRIMMED_BYTES.fetch_add(len as u64, Ordering::Relaxed);
        TRIMMED_AT.store(crate::host::now_ms(), Ordering::Relaxed);
        crate::host::trail(|| format!("pipeline library: the mapped file's pages let go from memory ({len} bytes)"));
    };
    if std::thread::Builder::new().name("victory-library-trim".into()).spawn(work).is_err() {
        TRIMMED.store(false, Ordering::Relaxed);
    }
}

struct Library {
    library: ID3D12PipelineLibrary1,
    /// The blob the library was made from: it must outlive the library.
    _blob: Blob,
    /// The adapter-scoped directory for saving this library.
    cache: Option<PathBuf>,
    /// Only a mapped scoped file can be replaced by this run's saves.
    mapped_scoped: bool,
    /// Pipelines stored since the last save.
    added: AtomicU64,
    /// Stores share it and a save takes it alone: the size the library
    /// asks for must still be its size when it is written out.
    saving: RwLock<()>,
    /// A rebuild ([`rebuild_asked`]): the new library every pipeline this run
    /// loads or makes is stored in, and what saves write instead.
    fresh: Option<ID3D12PipelineLibrary1>,
    /// Pipelines stored in what is saved, for [`COUNT_FILE`].
    entries: AtomicU64,
}

impl Library {
    /// What is stored in and saved: the new library of a rebuild, or this one.
    fn kept(&self) -> &ID3D12PipelineLibrary1 {
        self.fresh.as_ref().unwrap_or(&self.library)
    }
}

// SAFETY: D3D12 objects are free-threaded, and the library synchronises
// its own calls; what it does not, two loads of one name, is serialised
// by `same_name`.
unsafe impl Send for Library {}
// SAFETY: as above.
unsafe impl Sync for Library {}

/// Held by a load of the pipeline named `name`: loads of the same name
/// wait for each other. Names share 64 locks, so two different names seldom wait.
fn same_name(name: &str) -> MutexGuard<'static, ()> {
    static LOADING: [Mutex<()>; 64] = [const { Mutex::new(()) }; 64];
    let at = name.bytes().fold(0usize, |h, b| h.wrapping_mul(31).wrapping_add(usize::from(b)));
    LOADING[at % LOADING.len()].lock().unwrap_or_else(|e| e.into_inner())
}

/// With `VICTORY_LIBRARY_LOCK=1`: held by every library call, as before.
fn one_call() -> Option<MutexGuard<'static, ()>> {
    static ON: OnceLock<bool> = OnceLock::new();
    static CALLING: Mutex<()> = Mutex::new(());
    ON.get_or_init(|| std::env::var_os("VICTORY_LIBRARY_LOCK").is_some_and(|v| v == "1"))
        .then(|| CALLING.lock().unwrap_or_else(|e| e.into_inner()))
}

const LIBRARY_FILE: &str = "host-pipelines.bin";
/// A saved library that could not replace [`LIBRARY_FILE`] while this run
/// had it mapped: the next start renames it over the library first ([`read_scoped`]).
const NEXT_FILE: &str = "host-pipelines.next";
/// Held locked by the run writing the library ([`writer`]).
const LOCK_FILE: &str = "host-pipelines.lock";
const EARLY_FILE: &str = "early-pipelines.txt";
/// Title pipelines listed for an early start, at most.
const EARLY_MAX: usize = 100_000;
/// Beside the library: how many pipelines were stored in it (since this
/// count began), and how many the last run that saved it loaded or made.
const COUNT_FILE: &str = "host-pipelines.count";

fn device_adapter(device: &ID3D12Device) -> Option<DXGI_ADAPTER_DESC1> {
    // SAFETY: the queries use the live D3D12 device and DXGI adapters.
    unsafe {
        let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).ok()?;
        let luid = device.GetAdapterLuid();
        let adapter: IDXGIAdapter1 = factory
            .EnumAdapterByLuid(luid)
            .or_else(|_| factory.EnumWarpAdapter())
            .ok()?;
        let desc = adapter.GetDesc1().ok()?;
        (desc.AdapterLuid.HighPart == luid.HighPart && desc.AdapterLuid.LowPart == luid.LowPart).then_some(desc)
    }
}

fn adapter_dir(root: &Path, adapter: &DXGI_ADAPTER_DESC1) -> PathBuf {
    // A LUID identifies the device for a DXGI query, and can change after reboot.
    let kind = if adapter.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
        "software"
    } else {
        "hardware"
    };
    root.join("adapters").join(format!(
        "{kind}-{:04x}-{:04x}-{:08x}-{:02x}",
        adapter.VendorId, adapter.DeviceId, adapter.SubSysId, adapter.Revision,
    ))
}

fn read_scoped(dir: &Path) -> std::io::Result<Option<Blob>> {
    let path = dir.join(LIBRARY_FILE);
    let next = dir.join(NEXT_FILE);
    if next.try_exists()? {
        let Some(_writer) = writer(dir, std::time::Duration::ZERO) else {
            return match Blob::read(&next)? {
                Some(blob) => Ok(Some(blob)),
                None => Blob::read(&path),
            };
        };
        if next.try_exists()? {
            std::fs::rename(&next, &path)?;
        }
    }
    Blob::read(&path)
}

fn load_cache(root: &Path, scoped: Option<PathBuf>) -> (Blob, Option<PathBuf>, bool) {
    if let Some(dir) = &scoped {
        match read_scoped(dir) {
            Ok(Some(blob)) => return (blob, scoped, true),
            Ok(None) => {}
            Err(error) => {
                // Leave this adapter's cache intact even if it becomes readable later.
                tracing::warn!(%error, path = %dir.display(), "host pipeline cache could not be read");
                let blob = Blob::read(&dir.join(LIBRARY_FILE)).ok().flatten().unwrap_or(Blob::None);
                return (blob, None, false);
            }
        }
    }
    // The old cache may hold a pending save. Read it without promoting it:
    // an older executable or another adapter may still use these files.
    let legacy = Blob::read(&root.join(NEXT_FILE)).and_then(|blob| match blob {
        Some(_) => Ok(blob),
        None => Blob::read(&root.join(LIBRARY_FILE)),
    });
    match legacy {
        Ok(blob) => (blob.unwrap_or(Blob::None), scoped, false),
        Err(error) => {
            tracing::warn!(%error, "legacy host pipeline cache could not be read");
            (Blob::None, scoped, false)
        }
    }
}

/// The host's pipeline library, made on first use.
///
/// `VICTORY_LIBRARY=0`: none, said once. Every pipeline is then made
/// ([`pipeline`]), nothing is saved, and there are no pages to let go.
fn library() -> Option<&'static Library> {
    static LIBRARY: OnceLock<Option<Library>> = OnceLock::new();
    LIBRARY
        .get_or_init(|| {
            if std::env::var_os("VICTORY_LIBRARY").is_some_and(|v| v == "0") {
                tracing::info!("no host pipeline library (VICTORY_LIBRARY=0): pipelines not kept");
                return None;
            }
            let device = &crate::host::host()?.device;
            let pipeline_device = device.cast::<ID3D12Device1>().ok()?;
            let (blob, cache, loaded_scoped) = library_dir().as_deref().map_or((Blob::None, None, false), |root| {
                let scoped = device_adapter(device).map(|adapter| adapter_dir(root, &adapter));
                if scoped.is_none() {
                    tracing::warn!("host adapter could not be identified; pipeline library writes are disabled");
                }
                load_cache(root, scoped)
            });
            let library = open(&pipeline_device, blob, cache.as_deref()).map(|mut library| {
                library.cache = cache;
                if let Blob::Mapped(file) = &library._blob {
                    library.mapped_scoped = loaded_scoped;
                    VIEW[1].store(file.len, Ordering::Relaxed);
                    VIEW[0].store(file.at.Value as usize, Ordering::Relaxed);
                    LOADED_AT.store(crate::host::now_ms(), Ordering::Relaxed);
                }
                library
            });
            if library.is_none() {
                tracing::warn!("no host pipeline library: pipelines are not kept");
            }
            library
        })
        .as_ref()
}

/// vkd3d-proton refuses a zero-length blob whose pointer is not null; a Rust
/// empty slice's pointer never is.
fn null_when_empty(bytes: &[u8]) -> *const std::ffi::c_void {
    if bytes.is_empty() {
        return std::ptr::null();
    }
    bytes.as_ptr().cast()
}

/// A host library of `bytes`, which must outlive it.
fn make(device: &ID3D12Device1, bytes: &[u8]) -> windows::core::Result<ID3D12PipelineLibrary1> {
    let pointer = null_when_empty(bytes);
    let mut library: Option<ID3D12PipelineLibrary> = None;
    // SAFETY: the caller keeps the bytes beside the library; null plus zero length creates an empty library.
    unsafe {
        (Interface::vtable(device).CreatePipelineLibrary)(
            Interface::as_raw(device),
            pointer,
            bytes.len(),
            &ID3D12PipelineLibrary::IID,
            (&raw mut library).cast(),
        )
        .ok()?;
    }
    library
        .ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_POINTER))?
        .cast()
}

/// The library in `blob`, or an empty one if the host rejects the blob (an
/// adapter or driver change, damage).
fn open(device: &ID3D12Device1, blob: Blob, count_dir: Option<&Path>) -> Option<Library> {
    if !blob.bytes().is_empty() {
        match make(device, blob.bytes()) {
            Ok(library) => {
                let bytes = blob.bytes().len();
                BLOB.store(bytes as u64, Ordering::Relaxed);
                tracing::info!(bytes, mapped = matches!(blob, Blob::Mapped(_)), "host pipeline library loaded");
                let (entries, used) = count_dir.or_else(|| DIR.get().map(PathBuf::as_path)).map_or((0, 0), read_counts);
                let fresh = rebuild_asked(entries, used).then(|| make(device, &[]).ok()).flatten();
                if fresh.is_some() {
                    tracing::info!(
                        file_mb = bytes >> 20,
                        entries,
                        used_last_run = used,
                        "host pipeline library rebuilt this run: what this run loads or makes goes into a new library, saved in the old one's place (VICTORY_LIBRARY_REBUILD: 1 this run, 0 never)"
                    );
                }
                return Some(Library {
                    library,
                    _blob: blob,
                    cache: None,
                    mapped_scoped: false,
                    added: AtomicU64::new(0),
                    saving: RwLock::new(()),
                    entries: AtomicU64::new(if fresh.is_some() { 0 } else { entries }),
                    fresh,
                });
            }
            Err(e) => tracing::info!(error = %e, "host pipeline library rejected; starting an empty one"),
        }
    } else {
        tracing::info!("no host pipeline library yet; starting an empty one");
    }
    // The rejected bytes are let go (a mapped file is unmapped) before the
    // empty library is made: nothing reads them any more.
    drop(blob);
    let library = match make(device, &[]) {
        Ok(library) => library,
        Err(e) => {
            tracing::info!(error = %e, "empty host pipeline library refused");
            return None;
        }
    };
    Some(Library {
        library,
        _blob: Blob::None,
        cache: None,
        mapped_scoped: false,
        added: AtomicU64::new(0),
        saving: RwLock::new(()),
        fresh: None,
        entries: AtomicU64::new(0),
    })
}

/// [`COUNT_FILE`]'s two numbers; zeros when there is none.
fn read_counts(dir: &Path) -> (u64, u64) {
    let text = std::fs::read_to_string(dir.join(COUNT_FILE)).unwrap_or_default();
    let mut words = text.split_whitespace().filter_map(|w| w.parse::<u64>().ok());
    (words.next().unwrap_or(0), words.next().unwrap_or(0))
}

/// Whether this run builds a new library of the pipelines it loads or makes
/// and saves that in the old one's place (`VICTORY_LIBRARY_REBUILD`: `1` this
/// run, `0` never; unset: when the library holds at least [`REBUILD_RATIO`]
/// times the pipelines the last run used, and at least [`REBUILD_LEAST`]).
fn rebuild_asked(entries: u64, used: u64) -> bool {
    static ASKED: OnceLock<Option<bool>> = OnceLock::new();
    match *ASKED.get_or_init(|| match std::env::var("VICTORY_LIBRARY_REBUILD").as_deref().map(str::trim) {
        Ok("1") => Some(true),
        Ok("0") => Some(false),
        _ => None,
    }) {
        Some(asked) => asked,
        None => rebuild_by_counts(entries, used),
    }
}

/// The library holds this many times what a run uses before it is rebuilt.
const REBUILD_RATIO: u64 = 2;
/// ... and at least this many pipelines.
const REBUILD_LEAST: u64 = 2000;

fn rebuild_by_counts(entries: u64, used: u64) -> bool {
    used > 0 && entries >= REBUILD_LEAST && entries >= used.saturating_mul(REBUILD_RATIO)
}

/// A pipeline's name in the library: the hash of what its host
/// description holds.
pub(crate) fn name(kind: &str, root: &[u8], code: &[&[u8]], state: &str) -> String {
    let parts = [kind.as_bytes(), root].into_iter().chain(code.iter().copied()).chain([state.as_bytes()]);
    // One contiguous input lets BLAKE3 hash multiple short shader chunks in
    // parallel. Keep the original streaming path for large pipeline descriptions.
    let size = parts.clone().try_fold(0usize, |n, p| n.checked_add(8)?.checked_add(p.len()));
    let mut hash = blake3::Hasher::new();
    if let Some(size) = size.filter(|&n| n <= 8 * blake3::CHUNK_LEN) {
        let mut frame = Vec::with_capacity(size);
        for part in parts {
            frame.extend_from_slice(&(part.len() as u64).to_le_bytes());
            frame.extend_from_slice(part);
        }
        hash.update(&frame);
    } else {
        for part in parts {
            hash.update(&(part.len() as u64).to_le_bytes());
            hash.update(part);
        }
    }
    hash.finalize().to_hex()[..32].to_owned()
}

/// The pipeline named `name`: loaded from the library by `load` if it is
/// there with the same description, else made by `create` and stored.
pub(crate) fn pipeline(
    name: &str,
    load: impl FnOnce(&ID3D12PipelineLibrary1, PCWSTR) -> windows::core::Result<ID3D12PipelineState>,
    create: impl FnOnce() -> windows::core::Result<ID3D12PipelineState>,
) -> windows::core::Result<ID3D12PipelineState> {
    let wide = HSTRING::from(name);
    LAST_NAME.with(|n| *n.borrow_mut() = None);
    let Some(library) = library().filter(|_| !STATIC_SAMPLERS.get()) else {
        MADE.fetch_add(1, Ordering::Relaxed);
        return create();
    };
    // The warm manifest keeps this name against the title pipeline's key.
    LAST_NAME.with(|n| *n.borrow_mut() = Some(name.to_owned()));
    let began = std::time::Instant::now();
    let loaded = {
        let _all = one_call();
        let _one = same_name(name);
        let _call = call("load", name);
        load(&library.library, PCWSTR(wide.as_ptr()))
    };
    // The load read the library's file (see `trim`).
    LOADED_AT.store(crate::host::now_ms(), Ordering::Relaxed);
    TRIMMED.store(false, Ordering::Relaxed);
    let refused = match loaded {
        Ok(pso) => {
            LOADED.fetch_add(1, Ordering::Relaxed);
            note_live(&wide, &pso);
            // A rebuild keeps what this run loads (`rebuild_asked`).
            if let Some(fresh) = &library.fresh {
                let _all = one_call();
                let _stores = library.saving.read().unwrap_or_else(|e| e.into_inner());
                let _call = call("store", name);
                // SAFETY: a live pipeline; a name stored already is refused.
                if unsafe { fresh.StorePipeline(PCWSTR(wide.as_ptr()), &pso) }.is_ok() {
                    library.added.fetch_add(1, Ordering::Relaxed);
                    library.entries.fetch_add(1, Ordering::Relaxed);
                }
            }
            crate::host::trail(|| {
                let label = LABEL.with(|l| l.borrow().clone());
                format!("pipeline library: loaded {label} in {:.1} ms", began.elapsed().as_secs_f64() * 1e3)
            });
            return Ok(pso);
        }
        Err(e) => e,
    };
    // Compiled outside any lock: compiles take up to seconds.
    let pso = {
        let _call = call("make", name);
        create()?
    };
    MADE.fetch_add(1, Ordering::Relaxed);
    note_live(&wide, &pso);
    crate::host::trail(|| {
        let label = LABEL.with(|l| l.borrow().clone());
        format!(
            "pipeline library: made {label} in {:.1} ms (the library did not load it: {refused})",
            began.elapsed().as_secs_f64() * 1e3
        )
    });
    let _all = one_call();
    if stores_later() {
        let made = Later(wide, pso.clone());
        let stored = |Later(wide, pso)| store(library, &wide, &pso);
        store_or_defer(&library.saving, &LATER, made, stored);
        return Ok(pso);
    }
    let _stores = library.saving.read().unwrap_or_else(|e| e.into_inner());
    store(library, &wide, &pso);
    Ok(pso)
}

/// Stores `pso` as `wide`; the caller holds [`one_call`] and a read of
/// `saving`, in that order.
fn store(library: &Library, wide: &HSTRING, pso: &ID3D12PipelineState) {
    let _call = call("store", &wide.to_string_lossy());
    // SAFETY: a live pipeline; a name already stored (a description that
    // differs, or one made twice at once) is refused, which leaves the
    // library as it was.
    if unsafe { library.kept().StorePipeline(PCWSTR(wide.as_ptr()), pso) }.is_ok() {
        library.added.fetch_add(1, Ordering::Relaxed);
        library.entries.fetch_add(1, Ordering::Relaxed);
    }
}

/// Whether a pipeline made while a save holds the library is handed out at
/// once and stored by the save ([`store_later`]) instead of waiting for it.
/// Off by default; `VICTORY_LIBRARY_STORE_LATER=1` turns it on.
fn stores_later() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LIBRARY_STORE_LATER").is_some_and(|v| v == "1"))
}

/// A pipeline made while a save held the library, with its name: stored by
/// the next save ([`store_later`]).
struct Later(HSTRING, ID3D12PipelineState);
// SAFETY: D3D12 objects are free-threaded; it is only moved into and out
// of `LATER`.
unsafe impl Send for Later {}

/// A live pipeline handle kept for [`compact`].
struct LiveHandle(ID3D12PipelineState);
// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for LiveHandle {}

static LATER: Mutex<Vec<Later>> = Mutex::new(Vec::new());

/// Stores `item` under a read of `saving`, or, while a save holds it alone,
/// puts it in `later` without waiting.
fn store_or_defer<T>(saving: &RwLock<()>, later: &Mutex<Vec<T>>, item: T, store: impl FnOnce(T)) {
    let _stores = match saving.try_read() {
        Ok(stores) => stores,
        Err(TryLockError::Poisoned(e)) => e.into_inner(),
        Err(TryLockError::WouldBlock) => {
            later.lock().unwrap_or_else(|e| e.into_inner()).push(item);
            return;
        }
    };
    store(item);
}

/// Takes everything in `later` and stores each under `locks` (nothing taken
/// when there is nothing to store). What a store refuses is dropped.
fn drain<T, G>(later: &Mutex<Vec<T>>, locks: impl FnOnce() -> G, mut store: impl FnMut(T)) {
    let items = std::mem::take(&mut *later.lock().unwrap_or_else(|e| e.into_inner()));
    if items.is_empty() {
        return;
    }
    let _locks = locks();
    for item in items {
        store(item);
    }
}

/// Stores the pipelines a save kept waiting ([`stores_later`]), under
/// [`one_call`] then a read of `saving`, as [`pipeline`] does.
fn store_later(library: &Library) {
    let locks = || {
        let all = one_call();
        let stores = library.saving.read();
        (all, stores.unwrap_or_else(|e| e.into_inner()))
    };
    let stored = |Later(wide, pso)| store(library, &wide, &pso);
    drain(&LATER, locks, stored);
}

/// Deduplicated set of live pipelines keyed by library name.
///
/// Keeping at most one entry per unique name bounds memory and COM reference
/// counts to the number of unique pipelines used in the run, avoids duplicate
/// work during [`compact`], and makes [`compacts`] count unique pipelines
/// rather than repeated loads of the same ones.
struct LivePipelines<T> {
    by_name: BTreeMap<HSTRING, T>,
    again: usize,
}

impl<T> LivePipelines<T> {
    const fn new() -> Self {
        Self { by_name: BTreeMap::new(), again: 0 }
    }

    /// Records `make()` under `name` if `name` has not been recorded yet.
    /// Returns `true` when inserted and `false` when `name` was already seen.
    fn record(&mut self, name: &HSTRING, make: impl FnOnce() -> T) -> bool {
        if self.by_name.contains_key(name) {
            self.again += 1;
            return false;
        }
        self.by_name.insert(name.clone(), make());
        true
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.by_name.len()
    }

    #[cfg(test)]
    fn again(&self) -> usize {
        self.again
    }

    fn take(&mut self) -> (Vec<(HSTRING, T)>, usize) {
        let entries = std::mem::take(&mut self.by_name).into_iter().collect();
        let again = std::mem::take(&mut self.again);
        (entries, again)
    }
}

/// The pipelines this run loaded from the library or stored in it, by
/// name ([`compact`] keeps those).
static LIVE: Mutex<LivePipelines<LiveHandle>> = Mutex::new(LivePipelines::new());
/// The library was rebuilt at the end of the run ([`compact`]).
static COMPACTED: AtomicBool = AtomicBool::new(false);

fn note_live(name: &HSTRING, pso: &ID3D12PipelineState) {
    if keep_bytes() != 0 {
        LIVE.lock().unwrap_or_else(|e| e.into_inner()).record(name, || LiveHandle(pso.clone()));
    }
}

/// The library is rebuilt at the end of a title's run once it is larger
/// than this (`VICTORY_LIBRARY_KEEP_MB`, 1024; 0: never).
fn keep_bytes() -> u64 {
    static BYTES: OnceLock<u64> = OnceLock::new();
    *BYTES.get_or_init(|| {
        std::env::var("VICTORY_LIBRARY_KEEP_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(1024)
            << 20
    })
}

/// A run that used fewer pipelines than this (one that ended at the menu)
/// leaves the library as it is: rebuilt from those, it would lose the world's.
const COMPACT_LEAST: usize = 1000;

/// Whether a library of `bytes`, at the end of a run that used `used`
/// pipelines, is rebuilt from those alone.
fn compacts(bytes: u64, used: usize, keep: u64) -> bool {
    keep != 0 && bytes > keep && used >= COMPACT_LEAST
}

/// What [`rebuild_from_live`] put in the new library.
#[derive(Debug, Default, PartialEq)]
struct Rebuilt {
    kept: usize,
    again: usize,
    refused: usize,
}

/// A new library holding `live` alone (each name once), and what it holds.
fn rebuild_from_live(
    device: &ID3D12Device1,
    live: &[(HSTRING, LiveHandle)],
) -> windows::core::Result<(ID3D12PipelineLibrary1, Rebuilt)> {
    let fresh = make(device, &[])?;
    let mut seen = HashSet::new();
    let mut rebuilt = Rebuilt::default();
    for (name, LiveHandle(pso)) in live {
        if !seen.insert(name.to_string_lossy()) {
            rebuilt.again += 1;
            continue;
        }
        // SAFETY: a live pipeline; a name stored twice is refused.
        if unsafe { fresh.StorePipeline(PCWSTR(name.as_ptr()), pso) }.is_ok() {
            rebuilt.kept += 1;
        } else {
            rebuilt.refused += 1;
        }
    }
    Ok((fresh, rebuilt))
}

/// Outcome of trying to write a rebuilt library under a directory's [`writer`] lock.
#[derive(Debug, PartialEq, Eq)]
enum CompactWrite<T> {
    /// Rebuilt library written and installed under the lock.
    Written(T),
    /// Another run held [`LOCK_FILE`] past the wait window; nothing was written.
    Locked,
}

/// Ensures `target` exists, acquires [`writer`] for up to `wait`, populates
/// `host-pipelines.tmp` via `write_tmp`, and installs it with
/// [`replace_library`] while holding the lock. Marks `compacted` true only
/// when the replacement succeeds.
fn compact_to_dir<T>(
    target: &Path,
    wait: std::time::Duration,
    compacted: &AtomicBool,
    write_tmp: impl FnOnce(&Path) -> std::io::Result<T>,
) -> std::io::Result<CompactWrite<T>> {
    std::fs::create_dir_all(target)?;
    let Some(_lock) = writer(target, wait) else {
        return Ok(CompactWrite::Locked);
    };
    let tmp = target.join(LIBRARY_FILE).with_extension("tmp");
    let value = match write_tmp(&tmp) {
        Ok(value) => value,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
    };
    if let Err(e) = replace_library(target, &tmp) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    compacted.store(true, Ordering::Relaxed);
    Ok(CompactWrite::Written(value))
}

/// At the end of a title's run: a library grown past [`keep_bytes`] is
/// written anew with the pipelines this run used alone, in place of the whole.
fn compact() {
    let (Some(library), Some(host)) = (library(), crate::host::host()) else {
        return;
    };
    // If an active rebuild (`VICTORY_LIBRARY_REBUILD`) already populated `library.fresh`, let `save` write it.
    if library.fresh.is_some() {
        return;
    }
    let Some(dir) = library.cache.as_deref() else { return };
    let Ok(device) = host.device.cast::<ID3D12Device1>() else { return };
    let (live, skipped_again) = LIVE.lock().unwrap_or_else(|e| e.into_inner()).take();
    let _all = one_call();
    let _alone = library.saving.write().unwrap_or_else(|e| e.into_inner());
    // SAFETY: a plain query.
    let before = unsafe { library.library.GetSerializedSize() } as u64;
    if !compacts(before, live.len(), keep_bytes()) {
        if keep_bytes() != 0 && before > keep_bytes() {
            tracing::info!(
                bytes = before,
                used = live.len(),
                "host pipeline library not rebuilt: this run used too few pipelines"
            );
        }
        return;
    }
    let wait = std::time::Duration::from_secs(30);
    let written = compact_to_dir(dir, wait, &COMPACTED, |tmp| {
        let _call = call("rebuild", "the whole library");
        let (fresh, rebuilt) = rebuild_from_live(&device, &live).map_err(|e| std::io::Error::other(e.to_string()))?;
        // SAFETY: a plain query.
        let size = unsafe { fresh.GetSerializedSize() };
        serialise(&fresh, tmp, size)?;
        Ok((rebuilt, size))
    });
    match written {
        Ok(CompactWrite::Written((Rebuilt { kept, again, refused }, size))) => {
            library.added.store(0, Ordering::Relaxed);
            library.entries.store(kept as u64, Ordering::Relaxed);
            SAVED.store(size as u64, Ordering::Relaxed);
            let used = MADE.load(Ordering::Relaxed) + LOADED.load(Ordering::Relaxed);
            let _ = write_atomically(&dir.join(COUNT_FILE), format!("{kept} {used}").as_bytes());
            if !dir.join(NEXT_FILE).exists() && library.mapped_scoped {
                REPLACED[1].store(crate::host::now_ms(), Ordering::Relaxed);
                REPLACED[0].fetch_add(1, Ordering::Relaxed);
            }
            tracing::info!(
                before,
                after = size,
                kept,
                again = again + skipped_again,
                refused,
                "host pipeline library rebuilt with the pipelines this run used (VICTORY_LIBRARY_KEEP_MB=0: never)"
            );
        }
        Ok(CompactWrite::Locked) => {
            tracing::warn!("host pipeline library not rebuilt: another run is saving it");
        }
        Err(e) => tracing::warn!(error = %e, "host pipeline library not rebuilt; saved whole"),
    }
}

/// At the end of a title's run: [`compact`], then [`save`] what is left.
pub(crate) fn finish() {
    compact();
    save(true);
}

/// As [`save`], from a worker while more pipelines are still queued.
///
/// Throttled to one save every `VICTORY_LIBRARY_SAVE_BUSY_S` seconds (default 180);
/// saves when the queue drains and at exit still run through [`save`].
pub(crate) fn save_while_busy() {
    static LAST: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    static EVERY: OnceLock<std::time::Duration> = OnceLock::new();
    let every = *EVERY.get_or_init(|| {
        let secs = std::env::var("VICTORY_LIBRARY_SAVE_BUSY_S")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(180);
        std::time::Duration::from_secs(secs)
    });
    {
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        match *last {
            None => {
                *last = Some(std::time::Instant::now());
                return;
            }
            Some(t) if t.elapsed() < every => return,
            _ => *last = Some(std::time::Instant::now()),
        }
    }
    save(false);
}

/// How often a save may come: `VICTORY_LIBRARY_SAVE_S` seconds, 20 by
/// default and at least 5 (each writes the whole library).
fn save_every() -> std::time::Duration {
    static EVERY: OnceLock<std::time::Duration> = OnceLock::new();
    *EVERY.get_or_init(|| {
        let value = std::env::var("VICTORY_LIBRARY_SAVE_S").ok();
        std::time::Duration::from_secs(save_seconds(value.as_deref()))
    })
}

fn save_seconds(value: Option<&str>) -> u64 {
    let seconds = value.and_then(|v| v.trim().parse().ok());
    seconds.unwrap_or(20).max(5)
}

/// Writes the library and the early list if pipelines were added since the
/// last save and [`save_every`] has passed (or `now`). With no library
/// (`VICTORY_LIBRARY=0`) nothing is written, the early and slow lists neither.
///
/// Under host memory pressure ([`crate::residency::pressured`]) the interval
/// is 600 s instead, except at exit (`now`).
pub(crate) fn save(now: bool) {
    static LAST: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    const SAVE_EVERY_PRESSURED: std::time::Duration = std::time::Duration::from_secs(600);
    let (Some(dir), Some(library)) = (DIR.get(), library()) else { return };
    // Keep periodic and shutdown saves in order through publication.
    let mut last = if now {
        LAST.lock().unwrap_or_else(|e| e.into_inner())
    } else {
        match LAST.try_lock() {
            Ok(last) => last,
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
            Err(TryLockError::WouldBlock) => return,
        }
    };
    let every = if crate::residency::pressured() {
        SAVE_EVERY_PRESSURED
    } else {
        save_every()
    };
    if !now && last.is_some_and(|t| t.elapsed() < every) {
        return;
    }
    *last = Some(std::time::Instant::now());
    store_later(library);
    let saved = save_library(library, now);
    store_later(library);
    let bytes = match saved {
        Ok(bytes) => bytes,
        Err(error) => {
            tracing::warn!(%error, "host pipeline library not saved");
            0
        }
    };
    if !USED_CHANGED.swap(false, Ordering::Relaxed) && bytes == 0 {
        return;
    }
    // Through `used`: a process that asked for none yet (`victory shaders`)
    // must not write the earlier runs' list over with nothing.
    let used: Vec<String> = used().as_ref().map(|u| kept_lines(u, keep_runs())).unwrap_or_default();
    let slow: Vec<String> = slow_ones().iter().flatten().map(|(key, ms)| format!("{key} {ms}")).collect();
    let written = std::fs::create_dir_all(dir)
        .and_then(|()| write_atomically(&dir.join(SLOW_FILE), slow.join("\n").as_bytes()))
        .and_then(|()| write_atomically(&dir.join(EARLY_FILE), used.join("\n").as_bytes()));
    match written {
        Ok(()) => {
            flush_drawn(dir);
            if let Some(result) = super::manifest::flush()
                && let Err(e) = result
            {
                tracing::warn!(error = %e, "the warm manifest was not written");
            }
            tracing::info!(
                bytes,
                early = used.len(),
                made = MADE.load(Ordering::Relaxed),
                loaded = LOADED.load(Ordering::Relaxed),
                started_early = EARLY.load(Ordering::Relaxed),
                "host pipeline library saved"
            )
        }
        Err(e) => {
            USED_CHANGED.store(true, Ordering::Relaxed);
            tracing::warn!(error = %e, "host pipeline library not saved");
        }
    }
}

fn save_library(library: &Library, now: bool) -> std::io::Result<usize> {
    let Some(dir) = library.cache.as_deref() else { return Ok(0) };
    let _all = one_call();
    // No store between asking the size and writing; loads go on.
    let _alone = library.saving.write().unwrap_or_else(|e| e.into_inner());
    if COMPACTED.load(Ordering::Relaxed) || library.added.load(Ordering::Relaxed) == 0 {
        return Ok(0);
    }
    std::fs::create_dir_all(dir)?;
    let wait = std::time::Duration::from_secs(if now { 30 } else { 0 });
    let Some(_writer) = writer(dir, wait) else {
        tracing::warn!("host pipeline library not saved this time: could not acquire the writer lock");
        return Ok(0);
    };
    let tmp = dir.join(format!("host-pipelines.tmp-{}", std::process::id()));
    // SAFETY: a plain query.
    let size = unsafe { library.kept().GetSerializedSize() };
    let serialised = {
        let _call = call("serialise", "the whole library");
        serialise(library.kept(), &tmp, size)
    };
    let in_place = match serialised.and_then(|()| replace_library(dir, &tmp)) {
        Ok(in_place) => in_place,
        Err(error) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(error);
        }
    };
    library.added.store(0, Ordering::Relaxed);
    SAVED.store(size as u64, Ordering::Relaxed);
    if in_place && library.mapped_scoped {
        REPLACED[1].store(crate::host::now_ms(), Ordering::Relaxed);
        REPLACED[0].fetch_add(1, Ordering::Relaxed);
    }
    let used = MADE.load(Ordering::Relaxed) + LOADED.load(Ordering::Relaxed);
    let entries = library.entries.load(Ordering::Relaxed);
    let _ = write_atomically(&dir.join(COUNT_FILE), format!("{entries} {used}").as_bytes());
    if library.fresh.is_some() {
        tracing::info!(
            before_mb = BLOB.load(Ordering::Relaxed) >> 20,
            after_mb = size >> 20,
            entries,
            "host pipeline library rebuilt: the file before and after (VICTORY_LIBRARY_REBUILD)"
        );
    }
    crate::host::trail(|| {
        format!(
            "pipeline library: saved {size} bytes, {}",
            if in_place {
                "renamed over the library's file"
            } else {
                "left beside the library's file for the next start"
            }
        )
    });
    Ok(size)
}

/// Writes the library's `size` serialised bytes to the file `tmp`: through
/// a mapping of that file, or through a fallible allocation ([`zeroed`])
/// where the file cannot be mapped or `VICTORY_LIBRARY_MAP=0`.
fn serialise(library: &ID3D12PipelineLibrary1, tmp: &Path, size: usize) -> std::io::Result<()> {
    let failed = |e: windows::core::Error| std::io::Error::other(e.to_string());
    if mapped()
        && let Some(mut file) = Mapped::create(tmp, size)
    {
        // SAFETY: a buffer of the size the library asks for.
        return unsafe { library.Serialize(file.bytes_mut()) }.map_err(failed);
    }
    // The library can exceed 1.7 GB: a fallible allocation avoids aborting on OOM.
    let mut bytes = zeroed(size).ok_or_else(|| std::io::Error::from(std::io::ErrorKind::OutOfMemory))?;
    // SAFETY: a buffer of the size the library asks for.
    unsafe { library.Serialize(&mut bytes) }.map_err(failed)?;
    std::fs::write(tmp, &bytes)
}

/// `n` zero bytes, or `None` when the host has no memory for them.
fn zeroed(n: usize) -> Option<Vec<u8>> {
    let mut v = Vec::new();
    v.try_reserve_exact(n).ok()?;
    v.resize(n, 0);
    Some(v)
}

/// Renames the written library `tmp` over the library's file in `dir`, or
/// leaves it as [`NEXT_FILE`] when the primary file cannot be replaced now.
fn replace_library(dir: &Path, tmp: &Path) -> std::io::Result<bool> {
    let next = dir.join(NEXT_FILE);
    // An existing pending save would take precedence over the primary file.
    if !next.try_exists()? && std::fs::rename(tmp, dir.join(LIBRARY_FILE)).is_ok() {
        return Ok(true);
    }
    std::fs::rename(tmp, next).map(|()| false)
}

/// Writes `bytes` to a temporary file beside `path`, then renames it over
/// `path`: a reader never sees a part. Serialised so concurrent worker and
/// shutdown saves do not race on the same staging file or target rename.
fn write_atomically(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    static WRITING: Mutex<()> = Mutex::new(());
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let _guard = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".tmp-{}-{n}", std::process::id()));
    let tmp = path.with_file_name(name);
    let res = std::fs::write(&tmp, bytes).and_then(|()| std::fs::rename(&tmp, path));
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// How long each title pipeline that took long to make took, in ms (beside
/// the early list; a key may be there more than once).
const SLOW_FILE: &str = "slow-pipelines.txt";
/// A pipeline that takes this long is one ([`slow`]).
pub(crate) const SLOW_MS: u64 = 1000;
static SLOW: Mutex<Option<HashMap<String, u64>>> = Mutex::new(None);

fn slow_ones() -> std::sync::MutexGuard<'static, Option<HashMap<String, u64>>> {
    let mut slow = SLOW.lock().unwrap_or_else(|e| e.into_inner());
    if slow.is_none() {
        let listed = DIR.get().and_then(|d| std::fs::read_to_string(d.join(SLOW_FILE)).ok()).unwrap_or_default();
        *slow = Some(
            listed
                .lines()
                .filter_map(|l| l.split_once(' '))
                .filter_map(|(key, ms)| Some((key.to_owned(), ms.parse().ok()?)))
                .collect(),
        );
    }
    slow
}

/// Whether making the title pipeline with `key` took [`SLOW_MS`] in this or
/// an earlier run.
pub(crate) fn slow(key: &str) -> bool {
    slow_ones().as_ref().is_some_and(|s| s.contains_key(key))
}

/// Pipelines that hung or ended `victory warm`'s worker process (`warm-bad.txt`).
const BAD_FILE: &str = "warm-bad.txt";

/// Whether the pipeline `key` is named in [`BAD_FILE`] under this translator
/// and driver (`known::fingerprint`). `VICTORY_WARM_BAD_SKIP=0`: none left out.
pub(crate) fn bad(key: &str) -> bool {
    static BAD: OnceLock<HashSet<String>> = OnceLock::new();
    BAD.get_or_init(|| {
        if std::env::var_os("VICTORY_WARM_BAD_SKIP").is_some_and(|v| v == "0") {
            return HashSet::new();
        }
        let listed = DIR.get().and_then(|d| std::fs::read_to_string(d.join(BAD_FILE)).ok()).unwrap_or_default();
        let set = bad_under(&listed, &super::known::fingerprint());
        if !set.is_empty() {
            tracing::info!(
                "{} pipelines named in {BAD_FILE} under this translator and driver are left out (they hung or ended the warm pass's worker); delete the file to try them again (VICTORY_WARM_BAD_SKIP=0: none left out)",
                set.len()
            );
        }
        set
    })
    .contains(key)
}

/// The keys of `listed` ([`BAD_FILE`]'s lines: key, reason, `fingerprint=<f>` last) written under
/// `fingerprint`.
fn bad_under(listed: &str, fingerprint: &str) -> HashSet<String> {
    let mark = format!("fingerprint={fingerprint}");
    listed
        .lines()
        .filter(|l| l.split_whitespace().last() == Some(mark.as_str()))
        .filter_map(|l| l.split_whitespace().next())
        .map(str::to_owned)
        .collect()
}

/// The title pipeline with `key` took `ms` to make. One listed as slow that
/// came quickly this time (loaded from the library, or found by the driver's
/// cache) leaves the list.
pub(crate) fn note_time(key: &str, ms: u64) {
    if ms < SLOW_MS {
        if slow_ones().as_mut().and_then(|s| s.remove(key)).is_some() {
            USED_CHANGED.store(true, Ordering::Relaxed);
        }
        return;
    }
    let mut slow = slow_ones();
    let known = slow.get_or_insert_default().entry(key.to_owned()).or_insert(0);
    if ms > *known {
        *known = ms;
        // With the next save of the early list.
        USED_CHANGED.store(true, Ordering::Relaxed);
    }
}

/// Title pipeline keys requested by draws or dispatches, each with the last
/// run that asked for it ([`Used`]).
static USED: Mutex<Option<Used>> = Mutex::new(None);
static USED_CHANGED: AtomicBool = AtomicBool::new(false);

/// The early list as this run keeps it: this run's number (one more than the
/// highest in the file), and each key with the last run that asked for it.
struct Used {
    run: u32,
    keys: HashMap<String, u32>,
}

/// Runs a key stays in the early list after the last one that asked for it
/// (`VICTORY_EARLY_KEEP_RUNS`; 0: for good, as before).
fn keep_runs() -> u32 {
    static RUNS: OnceLock<u32> = OnceLock::new();
    *RUNS.get_or_init(|| std::env::var("VICTORY_EARLY_KEEP_RUNS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(5))
}

/// The lines of an early list: `key run`, or `key` alone (a list of an
/// earlier build: run 0). This run's number is one more than the highest.
fn parse_used(listed: &str) -> Used {
    let mut keys = HashMap::new();
    let mut highest: u32 = 0;
    for line in listed.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let (key, run) = match line.split_once(' ') {
            Some((key, run)) => (key, run.trim().parse().unwrap_or(0)),
            None => (line, 0),
        };
        highest = highest.max(run);
        let at = keys.entry(key.to_owned()).or_insert(run);
        *at = (*at).max(run);
    }
    Used { run: highest.saturating_add(1), keys }
}

/// The lines to write: the keys asked for within the last [`keep_runs`] runs
/// (this one counted), each with its run.
fn kept_lines(used: &Used, keep: u32) -> Vec<String> {
    let mut lines: Vec<String> = used
        .keys
        .iter()
        .filter(|&(_, &run)| keep == 0 || used.run - run.min(used.run) < keep)
        .map(|(key, run)| format!("{key} {run}"))
        .collect();
    lines.sort_unstable();
    lines
}

/// Whether no title pipeline was listed to start early when the list was
/// first read: a first start, or the first after the cache was emptied.
static COLD: OnceLock<bool> = OnceLock::new();

/// A first start ([`COLD`]): every pipeline a place draws with is made when
/// a draw first wants it.
#[allow(dead_code)] // Phase 2 wires pipeline::hold_present
pub(crate) fn cold_start() -> bool {
    COLD.get().copied().unwrap_or(false)
}

fn used() -> std::sync::MutexGuard<'static, Option<Used>> {
    let mut used = USED.lock().unwrap_or_else(|e| e.into_inner());
    if used.is_none() {
        let listed = DIR
            .get()
            .and_then(|d| std::fs::read_to_string(d.join(EARLY_FILE)).ok())
            .unwrap_or_default();
        let list = parse_used(&listed);
        let keep = keep_runs();
        let kept = list.keys.values().filter(|&&run| keep == 0 || list.run - run.min(list.run) <= keep).count();
        tracing::info!(
            pipelines = list.keys.len(),
            asked_for_lately = kept,
            run = list.run,
            keep_runs = keep,
            "title pipelines to start early (VICTORY_EARLY_KEEP_RUNS: runs a pipeline no run asks for stays listed)"
        );
        let _ = COLD.set(list.keys.is_empty());
        *used = Some(list);
    }
    used
}

/// Whether the title pipeline with `key` was requested in this or an earlier run.
///
/// `VICTORY_EARLY_ALL=1`: every title pipeline is started at creation,
/// requested before or not, so that the driver's own cache holds it for
/// later runs.
pub(crate) fn wanted_early(key: &str) -> bool {
    static ALL: OnceLock<bool> = OnceLock::new();
    if *ALL.get_or_init(|| std::env::var_os("VICTORY_EARLY_ALL").is_some_and(|v| v == "1")) {
        return true;
    }
    used().as_ref().is_some_and(|s| s.keys.contains_key(key))
}

/// A draw or dispatch requested the title pipeline with `key`: listed, or
/// marked as asked for by this run.
pub(crate) fn note_used(key: &str) {
    let mut used = used();
    let list = used.get_or_insert_with(|| Used { run: 1, keys: HashMap::new() });
    let run = list.run;
    let full = list.keys.len() >= EARLY_MAX;
    match list.keys.get_mut(key) {
        Some(at) if *at < run => {
            *at = run;
            USED_CHANGED.store(true, Ordering::Relaxed);
        }
        Some(_) => {}
        None if !full => {
            list.keys.insert(key.to_owned(), run);
            USED_CHANGED.store(true, Ordering::Relaxed);
        }
        None => {}
    }
}

/// The graphics pipelines a draw actually asked for, a line each (`drawn-pipelines.txt`).
/// From the second start this hot subset is started at creation and kept resident
/// in system RAM ([`super::make`]'s drawn gate). Append-only, with external-change
/// detection; only graphics pipelines are ever noted ([`note_drawn`]).
const DRAWN_FILE: &str = "drawn-pipelines.txt";

/// This run's drawn notes and the file boundary as last indexed/written.
struct Drawn {
    /// Keys known (read from disk plus this run's), for deduplication.
    drawn: HashSet<String>,
    /// This run's new keys, not yet written.
    fresh_drawn: Vec<String>,
    /// The file's length up to its last whole line, as last indexed or written.
    drawn_whole: u64,
}

static DRAWN: Mutex<Option<Drawn>> = Mutex::new(None);

/// A draw asked for the graphics pipeline with `key` (called at most once per
/// pipeline per run from `make::ready`). Recorded only while the feature is on
/// (`VICTORY_KEEP_DRAWN_PIPELINES`, off for a preload run): with it off nothing
/// is noted and no file is written, as before.
pub(crate) fn note_drawn(key: &str) {
    if !super::make::keep_drawn_pipelines_enabled() {
        return;
    }
    let mut drawn = DRAWN.lock().unwrap_or_else(|e| e.into_inner());
    let drawn = drawn.get_or_insert_with(|| Drawn { drawn: HashSet::new(), fresh_drawn: Vec::new(), drawn_whole: 0 });
    if note_drawn_into(drawn, key) {
        USED_CHANGED.store(true, Ordering::Relaxed);
    }
}

/// Notes `key` in `drawn` once: true if it is new this run (added to `fresh_drawn`).
fn note_drawn_into(drawn: &mut Drawn, key: &str) -> bool {
    if drawn.drawn.insert(key.to_owned()) {
        drawn.fresh_drawn.push(key.to_owned());
        true
    } else {
        false
    }
}

/// The keys of the graphics pipelines draws of earlier runs asked for
/// ([`DRAWN_FILE`]), read once for the drawn gate (`make::drawn_before`).
pub(crate) fn drawn_keys() -> HashSet<String> {
    DIR.get()
        .and_then(|d| std::fs::read(d.join(DRAWN_FILE)).ok())
        .map_or_else(HashSet::new, |bytes| drawn_index(&bytes).0)
}

/// `make::key_of` emits 32 hex digits. Only a short hex suffix is a torn key.
/// Preserve complete keys without LF and leave unfamiliar records intact.
fn drawn_index(bytes: &[u8]) -> (HashSet<String>, usize) {
    let start = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    let tail = &bytes[start..];
    let partial = !tail.is_empty() && tail.len() < 32 && tail.iter().all(u8::is_ascii_hexdigit);
    let whole = if partial { start } else { bytes.len() };
    let keys = bytes[..whole]
        .split(|&b| b == b'\n')
        .filter_map(|line| std::str::from_utf8(line).ok())
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    (keys, whole)
}

/// Appends this run's fresh drawn keys to `path`, re-indexing first if the file
/// changed under us (`file.metadata()?.len() != drawn_whole`): an external edit
/// is never clobbered, the index starts anew from what is there. A torn last
/// line is trimmed (refusing if the file changed while reading); a whole file
/// without a trailing LF gets one before the append.
fn append_drawn(path: &Path, state: &mut Drawn) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    if file.metadata()?.len() != state.drawn_whole {
        let bytes = std::fs::read(path)?;
        let (keys, whole) = drawn_index(&bytes);
        let mut end = whole as u64;
        if whole != bytes.len() {
            // Windows append handles cannot truncate. Refuse to trim a file
            // that changed while we were reading it.
            let repair = std::fs::OpenOptions::new().write(true).open(path)?;
            if repair.metadata()?.len() != bytes.len() as u64 {
                return Err(std::io::Error::other("drawn pipeline history changed during recovery"));
            }
            repair.set_len(end)?;
        } else if !bytes.is_empty() && !bytes.ends_with(b"\n") {
            file.write_all(b"\n")?;
            end += 1;
        }
        state.drawn = keys;
        state.drawn_whole = end;
    }
    state.fresh_drawn.retain(|key| !state.drawn.contains(key));
    let batch: String = state.fresh_drawn.iter().map(|key| format!("{key}\n")).collect();
    file.write_all(batch.as_bytes())?;
    state.drawn_whole += batch.len() as u64;
    for key in state.fresh_drawn.drain(..) {
        state.drawn.insert(key);
    }
    Ok(())
}

/// Writes this run's fresh drawn keys ([`append_drawn`]) beside the early list.
/// A failed write keeps them for the next save.
fn flush_drawn(dir: &Path) {
    let mut drawn = DRAWN.lock().unwrap_or_else(|e| e.into_inner());
    let Some(state) = drawn.as_mut() else { return };
    if state.fresh_drawn.is_empty() {
        return;
    }
    if let Err(e) = append_drawn(&dir.join(DRAWN_FILE), state) {
        USED_CHANGED.store(true, Ordering::Relaxed);
        tracing::warn!(error = %e, "the drawn pipeline history was not written");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_change_with_what_goes_into_the_pipeline() {
        let a = name("graphics", b"root", &[b"vs", b"ps"], "state");
        assert_eq!(a, name("graphics", b"root", &[b"vs", b"ps"], "state"));
        assert_ne!(a, name("graphics", b"root", &[b"vs", b"ps2"], "state"));
        assert_ne!(a, name("graphics", b"root", &[b"vs", b"ps"], "state2"));
        assert_ne!(a, name("graphics", b"root2", &[b"vs", b"ps"], "state"));
        assert_ne!(a, name("mesh", b"root", &[b"vs", b"ps"], "state"));
        // Parts do not run into each other.
        assert_ne!(a, name("graphics", b"root", &[b"vsp", b"s"], "state"));
    }

    #[test]
    fn a_rejected_blob_gives_an_empty_library() {
        let Some(device) = crate::host::host().and_then(|h| h.device.cast::<ID3D12Device1>().ok()) else {
            return; // no host GPU here
        };
        let library = open(&device, Blob::Held(b"not a pipeline library".repeat(16)), None).expect("an empty library");
        // SAFETY: a plain query on a live library.
        assert!(unsafe { library.library.GetSerializedSize() } > 0);
        assert!(matches!(library._blob, Blob::None));
    }

    #[test]
    fn the_library_file_is_mapped_and_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LIBRARY_FILE);
        assert!(matches!(Blob::of(dir.path()), Blob::None), "no file yet");
        std::fs::write(&path, b"").unwrap();
        assert!(matches!(Blob::of(dir.path()), Blob::None), "an empty file");
        let old: Vec<u8> = (0..200_000u32).map(|i| i as u8).collect();
        std::fs::write(&path, &old).unwrap();
        let blob = Blob::of(dir.path());
        assert!(matches!(blob, Blob::Mapped(_)) || !mapped());
        assert_eq!(blob.bytes(), &old[..]);
        // A save while the old file is mapped.
        let tmp = path.with_extension("tmp");
        let new: Vec<u8> = (0..300_000u32).map(|i| (i * 7) as u8).collect();
        {
            let mut file = Mapped::create(&tmp, new.len()).expect("a new file, mapped");
            file.bytes_mut().copy_from_slice(&new);
        }
        assert_eq!(std::fs::read(&tmp).unwrap(), new);
        replace_library(dir.path(), &tmp).unwrap();
        assert!(!tmp.exists());
        // The mapping still reads the old library.
        assert_eq!(blob.bytes(), &old[..]);
        drop(blob);
        // The next start reads the new one, wherever the save left it.
        assert_eq!(Blob::of(dir.path()).bytes(), &new[..]);
        assert!(!dir.path().join(NEXT_FILE).exists());
    }

    fn pattern(at: usize, out: &mut [u8]) {
        for (i, word) in out.chunks_exact_mut(4).enumerate() {
            let v = ((at / 4 + i) as u32).wrapping_mul(2_654_435_761).wrapping_add(1);
            word.copy_from_slice(&v.to_le_bytes());
        }
    }

    fn write_uncached(path: &Path, len: usize) -> bool {
        use std::io::Write;
        use std::os::windows::fs::OpenOptionsExt;
        const UNCACHED: u32 = 0x2000_0000 | 0x8000_0000;
        const CHUNK: usize = 1 << 20;
        let Ok(mut file) = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .custom_flags(UNCACHED)
            .open(path)
        else {
            return false;
        };
        let mut store = vec![0u8; CHUNK + 4096];
        let start = store.as_ptr().align_offset(4096);
        for at in (0..len).step_by(CHUNK) {
            let chunk = &mut store[start..start + CHUNK];
            pattern(at, chunk);
            if file.write_all(chunk).is_err() {
                return false;
            }
        }
        true
    }

    #[test]
    fn a_replaced_library_file_still_reads_from_the_disk() {
        const LEN: usize = 8 << 20;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LIBRARY_FILE);
        if !write_uncached(&path, LEN) {
            return;
        }
        let mapped = Mapped::open_holding(&path, true).expect("the file, mapped");
        let tmp = path.with_extension("tmp");
        {
            let mut file = Mapped::create(&tmp, LEN).expect("a new file, mapped");
            file.bytes_mut().fill(0xEE);
        }
        replace_library(dir.path(), &tmp).unwrap();
        let mut expected = vec![0u8; 4096];
        for (page, bytes) in mapped.bytes().chunks(4096).enumerate() {
            pattern(page * 4096, &mut expected);
            assert!(bytes == &expected[..], "page {page} of the replaced library no longer reads as the old file");
        }
    }

    #[test]
    fn the_save_interval_is_read_with_a_floor() {
        assert_eq!(save_seconds(None), 20);
        assert_eq!(save_seconds(Some("60")), 60);
        assert_eq!(save_seconds(Some(" 30 ")), 30);
        assert_eq!(save_seconds(Some("5")), 5);
        assert_eq!(save_seconds(Some("1")), 5);
        assert_eq!(save_seconds(Some("0")), 5);
        assert_eq!(save_seconds(Some("")), 20);
        assert_eq!(save_seconds(Some("-3")), 20);
        assert_eq!(save_seconds(Some("ten")), 20);
    }

    #[test]
    fn pipelines_made_during_a_save_are_stored_once() {
        let saving = RwLock::new(());
        let later: Mutex<Vec<&str>> = Mutex::new(Vec::new());
        let mut stored: Vec<&str> = Vec::new();
        store_or_defer(&saving, &later, "a", |n| stored.push(n));
        {
            let _alone = saving.write().unwrap();
            store_or_defer(&saving, &later, "b", |n| stored.push(n));
            store_or_defer(&saving, &later, "c", |n| stored.push(n));
        }
        assert_eq!(stored, ["a"]);
        assert_eq!(later.lock().unwrap().len(), 2);
        store_or_defer(&saving, &later, "d", |n| stored.push(n));
        drain(&later, || saving.read().unwrap(), |n| stored.push(n));
        {
            let _alone = saving.write().unwrap();
            store_or_defer(&saving, &later, "e", |n| stored.push(n));
        }
        drain(&later, || saving.read().unwrap(), |n| stored.push(n));
        let locked = std::cell::Cell::new(false);
        drain(&later, || locked.set(true), |n| stored.push(n));
        assert!(!locked.get());
        assert!(later.lock().unwrap().is_empty());
        stored.sort_unstable();
        assert_eq!(stored, ["a", "b", "c", "d", "e"]);
        let _ = std::panic::catch_unwind(|| {
            let _alone = saving.write().unwrap();
            panic!("a save that failed");
        });
        let mut after: Vec<&str> = Vec::new();
        store_or_defer(&saving, &later, "f", |n| after.push(n));
        assert_eq!(after, ["f"]);
    }

    #[test]
    fn concurrent_write_atomically_never_fails_or_truncates() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("host-pipelines.bin");
        let threads: Vec<_> = (0..4)
            .map(|t| {
                let target = target.clone();
                std::thread::spawn(move || {
                    let payload = vec![b'a' + t as u8; 4096];
                    for _ in 0..30 {
                        write_atomically(&target, &payload).unwrap();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let final_bytes = std::fs::read(&target).unwrap();
        assert_eq!(final_bytes.len(), 4096);
        assert!(final_bytes.iter().all(|&b| b == final_bytes[0]));
    }

    #[test]
    fn the_early_list_forgets_pipelines_no_run_asks_for() {
        let old = parse_used("a\nb\n\n");
        assert_eq!(old.run, 1);
        assert_eq!(old.keys.get("a"), Some(&0));
        let mut list = parse_used("a 3\nb 9\nc 10\nc 7\n");
        assert_eq!(list.run, 11);
        assert_eq!(list.keys.get("c"), Some(&10));
        list.keys.insert("a".into(), list.run);
        assert_eq!(kept_lines(&list, 5), ["a 11", "b 9", "c 10"]);
        assert_eq!(kept_lines(&list, 2), ["a 11", "c 10"]);
        assert_eq!(kept_lines(&list, 0).len(), 3);
    }

    #[test]
    fn a_library_far_larger_than_a_run_uses_is_rebuilt() {
        assert!(!rebuild_by_counts(0, 0));
        assert!(!rebuild_by_counts(50_000, 0), "no run counted yet");
        assert!(!rebuild_by_counts(1_999, 100), "too few to matter");
        assert!(rebuild_by_counts(4_000, 2_000));
        assert!(!rebuild_by_counts(3_999, 2_000));
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_counts(dir.path()), (0, 0));
        std::fs::write(dir.path().join(COUNT_FILE), "8123 2500").unwrap();
        assert_eq!(read_counts(dir.path()), (8123, 2500));
    }

    #[test]
    fn only_this_fingerprints_lines_leave_a_pipeline_out() {
        let listed = "aa11 hung for 120 s fingerprint=f00d\nbb22 ended the worker fingerprint=beef\ncc33 hung\n\n";
        let set = bad_under(listed, "f00d");
        assert!(set.contains("aa11"));
        assert!(!set.contains("bb22") && !set.contains("cc33"));
        assert_eq!(set.len(), 1);
    }

    #[test]
    fn live_pipelines_deduplicates_by_name_without_pinning_duplicates() {
        use std::sync::Arc;

        let mut live: LivePipelines<Arc<u32>> = LivePipelines::new();
        let name_a = HSTRING::from("pipeline-a");
        let name_b = HSTRING::from("pipeline-b");
        let name_c = HSTRING::from("pipeline-c");

        let pso_a1 = Arc::new(1);
        let pso_a2 = Arc::new(2);
        let pso_b = Arc::new(3);
        let pso_c = Arc::new(4);

        assert!(live.record(&name_a, || Arc::clone(&pso_a1)));
        assert!(!live.record(&name_a, || Arc::clone(&pso_a2)));
        assert!(!live.record(&name_a, || Arc::clone(&pso_a1)));
        assert_eq!(live.len(), 1);
        assert_eq!(live.again(), 2);
        assert_eq!(Arc::strong_count(&pso_a1), 2, "only one ref pinned in LIVE");
        assert_eq!(Arc::strong_count(&pso_a2), 1, "duplicate handle must not be retained");

        assert!(live.record(&name_b, || Arc::clone(&pso_b)));
        assert!(live.record(&name_c, || Arc::clone(&pso_c)));
        assert_eq!(live.len(), 3);
        assert_eq!(live.again(), 2);

        let (entries, skipped_again) = live.take();
        assert_eq!(skipped_again, 2);
        assert_eq!(entries.len(), 3);
        assert_eq!(live.len(), 0);
        assert_eq!(live.again(), 0);
        drop(entries);
        assert_eq!(Arc::strong_count(&pso_a1), 1);
        assert_eq!(Arc::strong_count(&pso_b), 1);
        assert_eq!(Arc::strong_count(&pso_c), 1);
    }

    #[test]
    fn compact_skips_cleanly_when_writer_lock_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let library_path = dir.path().join(LIBRARY_FILE);
        std::fs::write(&library_path, b"original-library").unwrap();

        let held_lock = writer(dir.path(), std::time::Duration::ZERO).expect("acquire writer lock");
        let compacted = AtomicBool::new(false);
        let write_invoked = AtomicBool::new(false);

        let outcome = compact_to_dir(dir.path(), std::time::Duration::ZERO, &compacted, |tmp| {
            write_invoked.store(true, Ordering::Relaxed);
            std::fs::write(tmp, b"clobbered")
        })
        .unwrap();

        assert_eq!(outcome, CompactWrite::Locked);
        assert!(!write_invoked.load(Ordering::Relaxed), "must not rebuild or write while locked");
        assert!(!compacted.load(Ordering::Relaxed), "COMPACTED must remain false when locked");
        assert_eq!(std::fs::read(&library_path).unwrap(), b"original-library");
        assert!(!library_path.with_extension("tmp").exists());

        drop(held_lock);
        let outcome = compact_to_dir(dir.path(), std::time::Duration::ZERO, &compacted, |tmp| {
            std::fs::write(tmp, b"rebuilt-after-unlock")
        })
        .unwrap();

        assert_eq!(outcome, CompactWrite::Written(()));
        assert!(compacted.load(Ordering::Relaxed));
        assert_eq!(std::fs::read(&library_path).unwrap(), b"rebuilt-after-unlock");
    }

    #[test]
    fn compact_cleans_up_temp_and_keeps_uncompacted_on_write_error() {
        let dir = tempfile::tempdir().unwrap();
        let library_path = dir.path().join(LIBRARY_FILE);
        std::fs::write(&library_path, b"original-library").unwrap();

        let compacted = AtomicBool::new(false);
        let res: std::io::Result<CompactWrite<()>> = compact_to_dir(dir.path(), std::time::Duration::ZERO, &compacted, |tmp| {
            std::fs::write(tmp, b"partial-data")?;
            Err(std::io::Error::other("simulated serialise failure"))
        });

        assert!(res.is_err());
        assert!(!compacted.load(Ordering::Relaxed));
        assert_eq!(std::fs::read(&library_path).unwrap(), b"original-library");
        assert!(!library_path.with_extension("tmp").exists());
    }

    #[test]
    fn zeroed_returns_none_for_impossible_size() {
        assert!(zeroed(usize::MAX).is_none());
        assert_eq!(zeroed(16), Some(vec![0u8; 16]));
    }

    fn drawn_state() -> Drawn {
        Drawn { drawn: HashSet::new(), fresh_drawn: Vec::new(), drawn_whole: 0 }
    }

    #[test]
    fn note_drawn_deduplicates_and_lists_the_fresh_once() {
        let mut state = drawn_state();
        assert!(note_drawn_into(&mut state, "aa"));
        assert!(note_drawn_into(&mut state, "bb"));
        assert!(!note_drawn_into(&mut state, "aa"), "a key already noted is not fresh again");
        assert_eq!(state.fresh_drawn, ["aa", "bb"]);
        assert_eq!(state.drawn.len(), 2);
    }

    #[test]
    fn drawn_index_keeps_whole_keys_and_drops_a_torn_hex_tail() {
        let key = "0123456789abcdef0123456789abcdef";
        let whole = format!("{key}\n{key}\n");
        let (keys, end) = drawn_index(whole.as_bytes());
        assert_eq!(keys.len(), 1);
        assert_eq!(end, whole.len());
        // A torn short hex suffix is dropped; the whole lines before it stay.
        let torn = format!("{whole}0123456789abcde");
        let (keys, end) = drawn_index(torn.as_bytes());
        assert_eq!(keys.len(), 1);
        assert_eq!(end, whole.len());
        // A full-length line without LF is whole (not torn).
        let no_lf = format!("{whole}{key}");
        let (keys, end) = drawn_index(no_lf.as_bytes());
        assert_eq!(keys.len(), 1);
        assert_eq!(end, no_lf.len());
    }

    #[test]
    fn append_drawn_starts_anew_when_the_file_changed_under_us() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(DRAWN_FILE);
        let key = "0123456789abcdef0123456789abcdef";
        let other = "fedcba9876543210fedcba9876543210";
        let third = "00112233445566778899aabbccddeeff";
        let mut state = drawn_state();
        state.fresh_drawn.push(key.to_owned());
        append_drawn(&path, &mut state).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), format!("{key}\n"));
        assert!(state.fresh_drawn.is_empty());
        assert_eq!(state.drawn_whole, 33);

        // An external edit (another run / the user) changes the length: the next
        // append re-indexes from what is there and never clobbers it.
        std::fs::write(&path, format!("{other}\n{third}\n")).unwrap();
        state.fresh_drawn.push(key.to_owned());
        append_drawn(&path, &mut state).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), format!("{other}\n{third}\n{key}\n"));
        assert!(state.drawn.contains(other) && state.drawn.contains(third), "the external keys are kept in the index");

        // A torn tail is trimmed before appending, and a duplicate is not written again.
        std::fs::write(&path, format!("{other}\n0123456789abcde")).unwrap();
        state.fresh_drawn.push(key.to_owned());
        state.fresh_drawn.push(other.to_owned());
        append_drawn(&path, &mut state).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), format!("{other}\n{key}\n"));
    }
}
