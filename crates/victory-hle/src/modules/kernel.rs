//! Overrides of shared Windows APIs whose console meaning differs.
//!
//! Only the differences live here; everything else passes through to the
//! host (see `HostPolicy`).
//!
//! Portions (MXCSR FTZ+DAZ console float mode, L3 CCD cache-domain pinning,
//! non-realtime thread priority cap, `SetProcessPriorityBoost`, and
//! `VICTORY_GAME_LANGUAGE` locale override) adapted from VODKA v0.6.3
//! (GPL-3.0-or-later).
#![allow(non_snake_case)]
// Title code calls these through its import table, passing pointers the real
// API would trust.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::{CStr, c_char, c_void};

use crate::{HleModule, HostPolicy, hle_export, registry, runtime};

/// `GetModuleHandleW(NULL)` must return the title's image, not our exe;
/// title images and our console modules are found by name.
pub extern "system" fn GetModuleHandleW(name: *const u16) -> *mut c_void {
    if name.is_null() {
        return runtime::main_image().unwrap_or(0) as *mut c_void;
    }
    find_module(&wide(name), false).unwrap_or_else(|| host::get_module_handle_w(name))
}

/// See [`GetModuleHandleW`].
pub extern "system" fn GetModuleHandleA(name: *const u8) -> *mut c_void {
    if name.is_null() {
        return runtime::main_image().unwrap_or(0) as *mut c_void;
    }
    find_module(&narrow(name), false).unwrap_or_else(|| host::get_module_handle_a(name))
}

/// A NUL-terminated string from the title.
fn narrow(text: *const u8) -> String {
    // SAFETY: the title passes a NUL-terminated string.
    unsafe { CStr::from_ptr(text.cast()) }
        .to_string_lossy()
        .into_owned()
}

/// See [`narrow`].
fn wide(text: *const u16) -> String {
    // SAFETY: the title passes a NUL-terminated string.
    unsafe {
        let len = (0..).take_while(|&i| *text.add(i) != 0).count();
        String::from_utf16_lossy(std::slice::from_raw_parts(text, len))
    }
}

/// A title image's path is its original file, not our cache copy;
/// `NULL` means the title's exe.
pub extern "system" fn GetModuleFileNameW(module: *mut c_void, out: *mut u16, size: u32) -> u32 {
    let Some(path) = title_path(module) else {
        return host::get_module_file_name_w(module, out, size);
    };
    let wide: Vec<u16> = path.encode_utf16().collect();
    copy_truncated(&wide, title_buffer(out, size))
}

/// See [`GetModuleFileNameW`].
pub extern "system" fn GetModuleFileNameA(module: *mut c_void, out: *mut u8, size: u32) -> u32 {
    let Some(path) = title_path(module) else {
        return host::get_module_file_name_a(module, out, size);
    };
    copy_truncated(path.as_bytes(), title_buffer(out, size))
}

/// The title's buffer of `size` elements; none for a null pointer (a slice
/// may not start at null, even an empty one, so `(NULL, 0)` would be
/// undefined behaviour).
fn title_buffer<'a, T>(out: *mut T, size: u32) -> &'a mut [T] {
    if out.is_null() {
        return &mut [];
    }
    // SAFETY: the title passes a buffer of `size` elements.
    unsafe { std::slice::from_raw_parts_mut(out, size as usize) }
}

fn title_path(module: *mut c_void) -> Option<String> {
    let base = if module.is_null() {
        runtime::main_image()?
    } else {
        module as usize
    };
    Some(runtime::image_path(base)?.to_string_lossy().into_owned())
}

/// `GetModuleFileName`'s contract: copy with a NUL; if it does not fit,
/// truncate to the buffer, report `ERROR_INSUFFICIENT_BUFFER` and return
/// the buffer size.
fn copy_truncated<T: Copy + Default>(text: &[T], out: &mut [T]) -> u32 {
    let Some(room) = out.len().checked_sub(1) else {
        host::set_last_error(ERROR_INSUFFICIENT_BUFFER);
        return 0;
    };
    let n = text.len().min(room);
    out[..n].copy_from_slice(&text[..n]);
    out[n] = T::default();
    if n < text.len() {
        host::set_last_error(ERROR_INSUFFICIENT_BUFFER);
        return out.len() as u32;
    }
    n as u32
}

const ERROR_INSUFFICIENT_BUFFER: u32 = 122;

/// Console-only DLLs we implement load as a pseudo handle (titles load
/// `xgameruntime.dll` this way), the title's DLLs as the images we map
/// (on first use if nothing imports them); anything else loads on the host.
pub extern "system" fn LoadLibraryExA(
    name: *const u8,
    file: *mut c_void,
    flags: u32,
) -> *mut c_void {
    if !name.is_null()
        && let Some(handle) = find_module(&narrow(name), runs_code(flags))
    {
        return handle;
    }
    host::load_library_ex_a(name, file, flags)
}

/// See [`LoadLibraryExA`].
pub extern "system" fn LoadLibraryExW(
    name: *const u16,
    file: *mut c_void,
    flags: u32,
) -> *mut c_void {
    if !name.is_null()
        && let Some(handle) = find_module(&wide(name), runs_code(flags))
    {
        return handle;
    }
    host::load_library_ex_w(name, file, flags)
}

/// False for loads as data or resources (`DONT_RESOLVE_DLL_REFERENCES`,
/// `LOAD_LIBRARY_AS_DATAFILE(_EXCLUSIVE)`, `AS_IMAGE_RESOURCE`): those run
/// no code, so a title DLL we have not mapped can go to the host.
fn runs_code(flags: u32) -> bool {
    flags & (0x1 | 0x2 | 0x20 | 0x40) == 0
}

pub extern "system" fn LoadLibraryA(name: *const u8) -> *mut c_void {
    LoadLibraryExA(name, std::ptr::null_mut(), 0)
}

pub extern "system" fn LoadLibraryW(name: *const u16) -> *mut c_void {
    LoadLibraryExW(name, std::ptr::null_mut(), 0)
}

/// Looks up our implementations behind a pseudo handle; real modules go to
/// the host.
pub extern "system" fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void {
    // `NULL` is the process's exe, which for the title is its own image.
    let module = if module.is_null() {
        runtime::main_image().unwrap_or(0) as *mut c_void
    } else {
        module
    };
    let Some(m) = registry().iter().find(|m| handle(m) == module) else {
        return host_override(module, name).unwrap_or_else(|| host::get_proc_address(module, name));
    };
    // Values below 0x10000 are ordinals; we export by name only.
    if (name as usize) < 0x1_0000 {
        tracing::warn!(
            module = m.name,
            ordinal = name as usize,
            "GetProcAddress by ordinal"
        );
        return std::ptr::null_mut();
    }
    // SAFETY: not an ordinal, so the title passes a NUL-terminated name.
    let name = unsafe { CStr::from_ptr(name.cast()) }.to_string_lossy();
    match m.exports.iter().find(|e| e.name == name) {
        Some(e) => e.address as *mut c_void,
        None => {
            tracing::warn!(module = m.name, %name, "GetProcAddress: not implemented");
            std::ptr::null_mut()
        }
    }
}

/// What a host module's `name` (or ordinal) is bound to at import binding
/// when we override it: a title that looks a function up by name must not
/// get past our overrides (the network guard, path rewriting).
fn host_override(module: *mut c_void, name: *const u8) -> Option<*mut c_void> {
    if module.is_null() || runtime::image_path(module as usize).is_some() {
        return None;
    }
    let symbol = if (name as usize) < 0x1_0000 {
        format!("#{}", name as usize)
    } else {
        narrow(name)
    };
    let mut path = [0u16; 260];
    let len = host::get_module_file_name_w(module, path.as_mut_ptr(), path.len() as u32) as usize;
    let path = String::from_utf16_lossy(&path[..len.min(path.len())]);
    let file = path.rsplit('\\').next()?;
    crate::registry::lookup(file, &symbol).map(|address| address as *mut c_void)
}

/// Our pseudo modules and the title's images stay loaded: `LoadLibrary`
/// took no reference on them, so the host's count must not drop.
pub extern "system" fn FreeLibrary(module: *mut c_void) -> i32 {
    if registry().iter().any(|m| handle(m) == module)
        || runtime::image_path(module as usize).is_some()
    {
        return 1;
    }
    host::free_library(module)
}

/// Title images hear of thread starts and ends from us, not from the
/// Windows loader (`victory_loader::disable_thread_calls`).
pub extern "system" fn DisableThreadLibraryCalls(module: *mut c_void) -> i32 {
    host::disable_thread_library_calls(module)
}

/// Title debug output goes to our log (no debugger needs to be attached).
pub extern "system" fn OutputDebugStringA(text: *const u8) {
    if !text.is_null() {
        let text = narrow(text);
        host::note_title_output(text.trim());
        tracing::info!(target: "title", "{}", text.trim_end());
    }
}

/// See [`OutputDebugStringA`].
pub extern "system" fn OutputDebugStringW(text: *const u16) {
    if !text.is_null() {
        let text = wide(text);
        host::note_title_output(text.trim());
        tracing::info!(target: "title", "{}", text.trim_end());
    }
}

/// The CRT's `exit`, through which the title's entry point returns: logs
/// the code and the caller, drains saves / orderly shutdown hooks / playtime,
/// then exits on the host.
pub extern "C" fn exit(code: i32) -> ! {
    tracing::warn!(code, from = %host::callers(), "title exits");
    #[cfg(windows)]
    {
        super::lifecycle::drain_saves();
        super::lifecycle::run_orderly_shutdown_hooks();
    }
    #[cfg(not(windows))]
    super::xgamesave::shutdown();
    crate::playtime::checkpoint();
    super::gameinput::shutdown();
    #[cfg(windows)]
    victory_gpu::pipeline::save_pipeline_cache();
    host::exit(code)
}

/// Flushes pending async saves, checkpoints playtime, and saves compiled
/// pipelines if the Windows console's default handler exits (`CTRL_C_EVENT`,
/// `CTRL_BREAK_EVENT`, or `CTRL_CLOSE_EVENT`). Safe to call more than once.
#[cfg(windows)]
pub fn save_pipelines_on_console_close() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static INSTALLED: AtomicBool = AtomicBool::new(false);
    if INSTALLED.swap(true, Ordering::AcqRel) {
        return;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetConsoleCtrlHandler(
            handler: Option<unsafe extern "system" fn(u32) -> i32>,
            add: i32,
        ) -> i32;
    }

    unsafe extern "system" fn on_console_event(event: u32) -> i32 {
        // CTRL_C_EVENT (0), CTRL_BREAK_EVENT (1), or CTRL_CLOSE_EVENT (2).
        if event <= 2 {
            super::xgamesave::flush_on_console_event();
            crate::playtime::checkpoint();
            victory_gpu::pipeline::save_pipeline_cache();
        }
        0
    }

    // SAFETY: the handler has the Win32 callback ABI and static lifetime.
    unsafe { SetConsoleCtrlHandler(Some(on_console_event), 1) };
}

/// The CRT's `abort` (also reached from `terminate`): logged like [`exit`].
pub extern "C" fn abort() -> ! {
    tracing::error!(from = %host::callers(), "title aborts");
    super::gameinput::shutdown();
    host::abort()
}

/// The CRT's `terminate` and the STL's invalid-argument exit: logged, then
/// the host's `abort`.
pub extern "C" fn terminate() -> ! {
    tracing::error!(from = %host::callers(), "title calls terminate");
    super::gameinput::shutdown();
    host::abort()
}

/// See [`terminate`].
pub extern "C" fn _invalid_parameter_noinfo_noreturn() -> ! {
    tracing::error!(from = %host::callers(), "title passed an invalid parameter");
    super::gameinput::shutdown();
    host::abort()
}

/// The title's unhandled-exception filter. Ours stands in front of it and
/// reports the crash first; the title still gets its own back.
static TITLE_FILTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub extern "system" fn SetUnhandledExceptionFilter(filter: usize) -> usize {
    host::set_unhandled_exception_filter(report_unhandled);
    TITLE_FILTER.swap(filter, std::sync::atomic::Ordering::AcqRel)
}

extern "system" fn report_unhandled(info: *const c_void) -> i32 {
    host::report_unhandled(info);
    match TITLE_FILTER.load(std::sync::atomic::Ordering::Acquire) {
        0 => 0, // EXCEPTION_CONTINUE_SEARCH
        filter => {
            type Filter = extern "system" fn(*const c_void) -> i32;
            // SAFETY: the title registered this filter.
            let filter: Filter = unsafe { std::mem::transmute(filter) };
            filter(info)
        }
    }
}

/// See [`exit`]; only the current process is logged.
pub extern "system" fn TerminateProcess(process: *mut c_void, code: u32) -> i32 {
    if process as isize == -1 {
        tracing::warn!(code, from = %host::callers(), "title terminates the process");
        #[cfg(windows)]
        {
            super::lifecycle::drain_saves();
            super::lifecycle::run_orderly_shutdown_hooks();
        }
        #[cfg(not(windows))]
        super::xgamesave::shutdown();
        crate::playtime::checkpoint();
        super::gameinput::shutdown();
        #[cfg(windows)]
        victory_gpu::pipeline::save_pipeline_cache();
    }
    host::terminate_process(process, code)
}

/// The pseudo handle of one of our modules: its address, never a real image.
fn handle(m: &HleModule) -> *mut c_void {
    m as *const HleModule as *mut c_void
}

/// The title's images and our console modules by name; `None` leaves the
/// name to the host, which only DLLs `HostPolicy` passes through get (as at
/// import binding); others fail. With `load`, a title DLL not mapped yet is
/// mapped now.
fn find_module(path: &str, load: bool) -> Option<*mut c_void> {
    let file = path.rsplit(['\\', '/']).next().unwrap_or(path);
    // As the Windows loader does, a name without extension means a DLL.
    let file = if file.contains('.') {
        file.to_owned()
    } else {
        format!("{file}.dll")
    };
    // Loads go through the title DLL loader first: it waits for a DLL that
    // another thread is still initialising, as the Windows loader lock does.
    if load {
        match runtime::load_title_dll(&file) {
            Ok(Some(base)) => return Some(base as *mut c_void),
            Ok(None) => {}
            // Not the host: it would load the unpatched DLL from the title's folder.
            Err(error) => {
                tracing::error!(dll = file, %error, "mapping a title DLL failed");
                host::set_last_error(ERROR_MOD_NOT_FOUND);
                return Some(std::ptr::null_mut());
            }
        }
    }
    if let Some(base) = runtime::image_named(&file) {
        return Some(base as *mut c_void);
    }
    // DLLs the host has too are real host modules, whatever `--strict` says.
    let host_dll = HostPolicy::default().allows(&file);
    if !host_dll && let Some(m) = registry().iter().find(|m| m.serves(&file)) {
        if load {
            tracing::info!(dll = file, "loaded as a pseudo module");
        }
        return Some(handle(m));
    }
    if host_dll {
        return None;
    }
    // Any other host DLL (wininet, urlmon, ...) is beyond what we guard, and
    // the console does not have it.
    refuse(&file);
    host::set_last_error(ERROR_MOD_NOT_FOUND);
    Some(std::ptr::null_mut())
}

/// Logs a DLL name the title is refused, once.
fn refuse(file: &str) {
    static REFUSED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    let file = file.to_ascii_lowercase();
    let mut refused = REFUSED.lock().unwrap_or_else(|e| e.into_inner());
    if !refused.contains(&file) {
        tracing::warn!(dll = file, "a host DLL outside the host policy: refused");
        refused.push(file);
    }
}

const ERROR_MOD_NOT_FOUND: u32 = 126;

/// The title's argument list: the program, then what was given after `--`.
/// The host's own would be ours (`victory run <exe> ...`), and the title
/// looks at fixed places in it (`-skipToIIS` only as the first argument).
struct TitleArgv {
    count: std::cell::UnsafeCell<i32>,
    list: std::cell::UnsafeCell<*mut *mut c_char>,
}

// SAFETY: never written here after it was made; the title's C runtime start
// reads it once, on one thread.
unsafe impl Send for TitleArgv {}
// SAFETY: as above.
unsafe impl Sync for TitleArgv {}

/// Kept for the whole run: the title holds on to the pointers.
fn title_argv(program: &str, args: &[String]) -> TitleArgv {
    let list: Vec<*mut c_char> = std::iter::once(program)
        .chain(args.iter().map(String::as_str))
        .filter_map(|a| std::ffi::CString::new(a).ok())
        .map(std::ffi::CString::into_raw)
        .collect();
    let count = list.len() as i32;
    // `argv[argc]` is null.
    let list: Box<[*mut c_char]> = list.into_iter().chain(Some(std::ptr::null_mut())).collect();
    TitleArgv {
        count: count.into(),
        list: Box::leak(list).as_mut_ptr().into(),
    }
}

fn argv() -> &'static TitleArgv {
    static ARGV: std::sync::OnceLock<TitleArgv> = std::sync::OnceLock::new();
    ARGV.get_or_init(|| {
        // The program's name stays what the host says (as it was before).
        let program = std::env::args_os().next().unwrap_or_default();
        let args = runtime::title_args();
        tracing::info!(?args, "the title's arguments");
        title_argv(&program.to_string_lossy(), args)
    })
}

/// See [`TitleArgv`].
pub extern "C" fn __p___argc() -> *mut i32 {
    argv().count.get()
}

/// See [`TitleArgv`].
pub extern "C" fn __p___argv() -> *mut *mut *mut c_char {
    argv().list.get()
}

/// Processors the console gives a title, numbered from 0.
const CONSOLE_PROCESSORS: usize = 14;

/// MXCSR's flush-to-zero (results, bit 15) and denormals-are-zero (inputs, bit 6) bits.
#[cfg(target_arch = "x86_64")]
const FTZ_DAZ: u32 = 0x8000 | 0x0040;

/// Whether title and audio/DSP threads get [`FTZ_DAZ`]: on by default unless
/// `VICTORY_DENORMALS` is `0`, `off`, `false`, or `keep`.
fn flush_denormals() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let keep = std::env::var("VICTORY_DENORMALS").is_ok_and(|v| {
            let s = v.trim();
            s == "0"
                || s.eq_ignore_ascii_case("keep")
                || s.eq_ignore_ascii_case("off")
                || s.eq_ignore_ascii_case("false")
        });
        tracing::info!(
            flush = !keep,
            "denormal floats flushed to zero as on the console (VICTORY_DENORMALS=0 turns it off)"
        );
        !keep
    })
}

/// Enables the console's SSE denormal handling (MXCSR FTZ+DAZ, `0x8040`) on
/// the calling thread to avoid slow subnormal microcode assists in audio DSP
/// filters, XMA/Opus/convolver pipelines, and title SIMD/physics code.
///
/// Pure x86-64 SSE2 (`stmxcsr`/`ldmxcsr`), 100% Windows 10 compatible.
pub fn console_float_mode() {
    if !flush_denormals() {
        return;
    }
    #[cfg(target_arch = "x86_64")]
    {
        let mut csr = 0u32;
        // SAFETY: reads and writes only this thread's SSE MXCSR control word;
        // only FTZ (bit 15) and DAZ (bit 6) are set.
        unsafe {
            std::arch::asm!("stmxcsr [{}]", in(reg) &raw mut csr, options(nostack));
            csr |= FTZ_DAZ;
            std::arch::asm!("ldmxcsr [{}]", in(reg) &raw const csr, options(nostack));
        }
    }
}

/// Configures the calling thread as a title-running thread: enables console
/// MXCSR FTZ+DAZ and binds it to the primary L3 CCD domain when L3 CCD pinning
/// is active. Call once at the start of the title's main thread or HLE
/// callback threads.
pub fn title_thread() {
    console_float_mode();
    #[cfg(windows)]
    if let Some(mask) = primary_l3_pin_mask() {
        // SAFETY: pseudo-handle for current thread and valid non-zero mask.
        let current = unsafe { windows_sys::Win32::System::Threading::GetCurrentThread() };
        bind_to_l3(current, mask);
    }
}

/// Adjusts a title thread's priority request:
/// - ALWAYS preserves `THREAD_PRIORITY_TIME_CRITICAL` (`>= 15`) so real-time
///   audio mixers are never demoted.
/// - Lifts `IDLE..=LOWEST` (`-15..=-2`) to `BELOW_NORMAL` (`-1`) when
///   `lift_low` is enabled so streaming pagers aren't starved by host workers.
/// - Caps non-realtime priorities (`2..=14`) to `max_non_realtime` (default
///   `ABOVE_NORMAL` `+1` on `<= 12T` CPUs) so title workers cannot starve host
///   audio/GPU threads.
fn adjust_title_priority(asked: i32, lift_low: bool, max_non_realtime: Option<i32>) -> i32 {
    const IDLE: i32 = -15;
    const LOWEST: i32 = -2;
    const BELOW_NORMAL: i32 = -1;
    const TIME_CRITICAL: i32 = 15;
    if asked >= TIME_CRITICAL {
        return asked;
    }
    let priority = if lift_low && matches!(asked, IDLE..=LOWEST) {
        BELOW_NORMAL
    } else {
        asked
    };
    match max_non_realtime {
        Some(max_p) if priority > max_p => max_p,
        _ => priority,
    }
}

/// Floor lift alone (`IDLE..=LOWEST -> BELOW_NORMAL`), kept as a pure helper.
#[cfg(test)]
fn title_priority(asked: i32) -> i32 {
    adjust_title_priority(asked, true, None)
}

/// Maximum non-realtime thread priority for title threads: `Some(1)`
/// (`THREAD_PRIORITY_ABOVE_NORMAL`) on `<= 12` logical processors, `None` on
/// larger CPUs, overrideable via `VICTORY_TITLE_PRIORITY_MAX=<int>|off`.
fn title_priority_max(as_set: bool) -> Option<i32> {
    static MAX: std::sync::OnceLock<Option<i32>> = std::sync::OnceLock::new();
    *MAX.get_or_init(|| {
        if let Ok(raw) = std::env::var("VICTORY_TITLE_PRIORITY_MAX") {
            let s = raw.trim();
            if s.eq_ignore_ascii_case("off") || s.eq_ignore_ascii_case("none") {
                return None;
            }
            if let Ok(v) = s.parse::<i32>() {
                tracing::info!(
                    max_priority = v,
                    "title thread priority cap set via VICTORY_TITLE_PRIORITY_MAX"
                );
                return Some(v.clamp(-2, 15));
            }
        }
        if as_set {
            return None;
        }
        #[cfg(windows)]
        let logical = primary_l3_pin_mask()
            .map(|m| m.count_ones() as usize)
            .unwrap_or_else(|| std::thread::available_parallelism().map_or(8, |n| n.get()));
        #[cfg(not(windows))]
        let logical = std::thread::available_parallelism().map_or(8, |n| n.get());
        if logical <= 12 {
            tracing::info!(
                max_priority = 1,
                logical,
                "title thread priority capped at ABOVE_NORMAL (+1) on <=12T pool (VICTORY_TITLE_PRIORITY_MAX=off disables)"
            );
            Some(1)
        } else {
            None
        }
    })
}

/// [`adjust_title_priority`].
pub extern "system" fn SetThreadPriority(thread: *mut c_void, priority: i32) -> i32 {
    static AS_SET: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let as_set =
        *AS_SET.get_or_init(|| std::env::var_os("VICTORY_TITLE_PRIORITIES").is_some_and(|v| v == "0"));
    let priority = adjust_title_priority(priority, !as_set, title_priority_max(as_set));
    #[cfg(windows)]
    {
        // SAFETY: the title passes a thread handle.
        unsafe { windows_sys::Win32::System::Threading::SetThreadPriority(thread, priority) }
    }
    #[cfg(not(windows))]
    {
        let _ = (thread, priority);
        1
    }
}

/// Keeps Windows dynamic wake priority boosts active when the title tries to
/// disable them (`disable != 0`), unless `VICTORY_PRIORITY_BOOST=0` or `allow`.
pub extern "system" fn SetProcessPriorityBoost(process: *mut c_void, disable: i32) -> i32 {
    static KEEP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let keep = *KEEP.get_or_init(|| {
        !std::env::var("VICTORY_PRIORITY_BOOST")
            .is_ok_and(|v| v.trim() == "0" || v.trim().eq_ignore_ascii_case("allow"))
    });
    if keep && disable != 0 {
        tracing::debug!("priority boost: kept Windows wake boosts enabled");
        return 1;
    }
    #[cfg(windows)]
    {
        crate::modules::files::host!(
            "kernel32.dll",
            "SetProcessPriorityBoost": extern "system" fn(*mut c_void, i32) -> i32
        )(process, disable)
    }
    #[cfg(not(windows))]
    {
        let _ = (process, disable);
        1
    }
}

/// How the title's thread affinities are applied (`VICTORY_TITLE_AFFINITY`):
/// `fast` (the default) maps the title's processor numbers onto the host's
/// primary L3 CCD / fastest processors first (and pins title threads onto the
/// primary L3 domain on asymmetric X3D or `>= 14T`/CCD multi-CCD CPUs),
/// `free` leaves the title's threads to the host's scheduler, `keep` applies
/// them as asked.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TitleAffinity {
    Fast,
    Free,
    Keep,
}

#[cfg(windows)]
fn title_affinity() -> TitleAffinity {
    static MODE: std::sync::OnceLock<TitleAffinity> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| {
        match std::env::var("VICTORY_TITLE_AFFINITY")
            .ok()
            .as_deref()
            .map(str::trim)
        {
            Some("free") => TitleAffinity::Free,
            Some("keep") => TitleAffinity::Keep,
            _ => TitleAffinity::Fast,
        }
    })
}

/// Reads `n` little-endian bytes from `bytes[at..at + n]`.
#[cfg(windows)]
fn le_word(bytes: &[u8], at: usize, n: usize) -> u64 {
    bytes[at..at + n]
        .iter()
        .rev()
        .fold(0u64, |v, &b| (v << 8) | u64::from(b))
}

/// Queries group-0 Level 3 caches via `GetLogicalProcessorInformationEx(RelationCache)`
/// as `(cache_size_bytes, logical_processor_mask)` pairs. Win10+ native.
#[cfg(windows)]
fn query_l3_caches() -> Vec<(u64, u64)> {
    /// `RelationCache` = 2; `SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX` with
    /// `CACHE_RELATIONSHIP` has level at +8, size at +12, group mask at +40,
    /// and group number at +48 (56 bytes total on x64).
    const RELATION_CACHE: u32 = 2;
    const ENTRY_MIN: usize = 56;
    let describe = crate::modules::files::host!(
        "kernel32.dll",
        "GetLogicalProcessorInformationEx": extern "system" fn(u32, *mut u8, *mut u32) -> i32
    );
    let mut len = 0u32;
    describe(RELATION_CACHE, std::ptr::null_mut(), &mut len);
    if len == 0 {
        return Vec::new();
    }
    let mut words = vec![0u64; (len as usize).div_ceil(8)];
    if describe(RELATION_CACHE, words.as_mut_ptr().cast(), &mut len) == 0 {
        return Vec::new();
    }
    let bytes: Vec<u8> = words
        .iter()
        .flat_map(|w| w.to_le_bytes())
        .take(len as usize)
        .collect();
    let mut caches = Vec::new();
    let mut at = 0usize;
    while at + 8 <= bytes.len() {
        let rel = le_word(&bytes, at, 4) as u32;
        let size = le_word(&bytes, at + 4, 4) as usize;
        if size < 8 || at + size > bytes.len() {
            break;
        }
        if rel == RELATION_CACHE && size >= ENTRY_MIN {
            let entry = &bytes[at..at + size];
            let level = entry[8];
            let group = le_word(entry, 48, 2);
            if level == 3 && group == 0 {
                let cache_size = le_word(entry, 12, 4);
                let mask = le_word(entry, 40, 8);
                if mask != 0 {
                    caches.push((cache_size, mask));
                }
            }
        }
        at += size;
    }
    caches
}

/// The processors under the largest L3 cache(s), restricted to the fastest core
/// class (`fast`).
///
/// On asymmetric multi-CCD CPUs (e.g. Ryzen 7950X3D/9950X3D with 96 MiB V-Cache
/// CCD0 vs 32 MiB CCD1), selects only the larger L3 domain. On symmetric
/// multi-CCD CPUs (e.g. 7950X/9950X), picks the lowest-numbered L3 domain when
/// it provides at least [`CONSOLE_PROCESSORS`] (14) logical processors;
/// otherwise unions equal-sized domains so smaller CCDs aren't starved.
fn largest_cache_mask(caches: &[(u64, u64)], fast: u64) -> u64 {
    let largest = caches
        .iter()
        .filter(|(_, mask)| *mask & fast != 0)
        .map(|(size, _)| *size)
        .max();
    let Some(largest) = largest else {
        return 0;
    };
    let mut masks: Vec<u64> = caches
        .iter()
        .filter(|(size, mask)| *size == largest && *mask & fast != 0)
        .map(|(_, mask)| *mask & fast)
        .collect();
    masks.sort_unstable();
    masks.dedup();
    masks.sort_unstable_by_key(|mask| mask.trailing_zeros());
    if masks.len() > 1
        && let Some(mask) = masks
            .iter()
            .copied()
            .find(|mask| mask.count_ones() >= CONSOLE_PROCESSORS as u32)
    {
        return mask;
    }
    masks.into_iter().fold(0, |all, mask| all | mask)
}

/// Group-0 processor topology combining efficiency class and L3 cache domains.
#[cfg(windows)]
struct CpuTopology {
    /// Logical processors ordered `[primary-L3 P-cores] -> [other P-cores] -> [E-cores]`.
    order: Vec<u8>,
    /// Number of highest-efficiency-class (P-core) logical processors.
    fast_count: usize,
    /// Number of lower-efficiency-class (E-core) logical processors in process mask.
    ecore_count: usize,
    /// Primary L3 CCD bitmask to pin title threads to when asymmetric (X3D) or
    /// `>= 14T`/CCD multi-CCD and strictly narrower than process affinity.
    l3_pin_mask: Option<usize>,
}

#[cfg(windows)]
fn topology() -> Option<&'static CpuTopology> {
    static TOPO: std::sync::OnceLock<Option<CpuTopology>> = std::sync::OnceLock::new();
    TOPO.get_or_init(|| {
        use windows_sys::Win32::System::SystemInformation::{
            GetSystemCpuSetInformation, SYSTEM_CPU_SET_INFORMATION,
        };
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        let mut bytes = 0u32;
        // SAFETY: size query, then read into an aligned buffer of that size.
        unsafe {
            GetSystemCpuSetInformation(
                std::ptr::null_mut(),
                0,
                &mut bytes,
                GetCurrentProcess(),
                0,
            )
        };
        let mut buffer = vec![0u64; (bytes as usize).div_ceil(8).max(1)];
        // SAFETY: `buffer` holds `bytes` bytes, aligned for the records.
        let ok = unsafe {
            GetSystemCpuSetInformation(
                buffer.as_mut_ptr().cast(),
                bytes,
                &mut bytes,
                GetCurrentProcess(),
                0,
            )
        };
        if ok == 0 {
            return None;
        }
        let mut cores = Vec::new();
        let mut at = 0usize;
        while at + size_of::<SYSTEM_CPU_SET_INFORMATION>() <= bytes as usize {
            // SAFETY: a record inside the buffer; each says its own size.
            let info = unsafe {
                &*(buffer
                    .as_ptr()
                    .cast::<u8>()
                    .add(at)
                    .cast::<SYSTEM_CPU_SET_INFORMATION>())
            };
            if info.Size == 0 {
                break;
            }
            // SAFETY: the record's type is CpuSet.
            let set = unsafe { &info.Anonymous.CpuSet };
            if set.Group == 0 {
                cores.push((set.LogicalProcessorIndex, set.EfficiencyClass));
            }
            at += info.Size as usize;
        }
        if cores.is_empty() {
            return None;
        }

        let top_eff = cores.iter().map(|c| c.1).max().unwrap_or(0);
        let fast_mask = cores
            .iter()
            .filter(|c| c.1 == top_eff && u32::from(c.0) < u64::BITS)
            .fold(0u64, |m, c| m | (1u64 << c.0));
        let caches = query_l3_caches();
        let primary_l3 = largest_cache_mask(&caches, fast_mask);
        let order = order_with_l3(&cores, primary_l3);
        let fast_count = fastest(&cores);

        let get_aff = crate::modules::files::host!(
            "kernel32.dll",
            "GetProcessAffinityMask": extern "system" fn(*mut c_void, *mut usize, *mut usize) -> i32
        );
        let (mut allowed, mut system) = (0usize, 0usize);
        // SAFETY: valid process pseudo-handle and out pointers.
        let has_allowed = unsafe { get_aff(GetCurrentProcess(), &mut allowed, &mut system) } != 0;
        let allowed_u64 = if has_allowed { allowed as u64 } else { u64::MAX };

        let slow_mask = cores
            .iter()
            .filter(|c| c.1 < top_eff && u32::from(c.0) < u64::BITS)
            .fold(0u64, |m, c| m | (1u64 << c.0));
        let ecore_count = (slow_mask & allowed_u64).count_ones() as usize;

        // Pin to the primary L3 CCD domain only when L3 genuinely splits the
        // fastest core class (asymmetric X3D V-Cache CCD or symmetric multi-CCD
        // with >= 14 logical threads per CCD).
        let l3_pin_mask = if primary_l3 != 0 && primary_l3 != fast_mask && has_allowed {
            let wanted = primary_l3 & allowed_u64;
            if wanted != 0 && wanted != allowed_u64 {
                tracing::info!(
                    primary_l3 = format_args!("{wanted:#x}"),
                    fast_mask = format_args!("{fast_mask:#x}"),
                    allowed = format_args!("{allowed_u64:#x}"),
                    threads = wanted.count_ones(),
                    "L3 CCD domain pinning active: title threads bound to primary L3 CCD"
                );
                Some(wanted as usize)
            } else {
                None
            }
        } else {
            None
        };

        Some(CpuTopology {
            order,
            fast_count,
            ecore_count,
            l3_pin_mask,
        })
    })
    .as_ref()
}

/// Number of background E-core logical processors available within the process
/// affinity mask (`0` on non-hybrid CPUs).
#[cfg(windows)]
pub(crate) fn background_ecores_count() -> usize {
    topology().map_or(0, |t| t.ecore_count)
}

/// Primary L3 CCD affinity mask for title threads when `VICTORY_TITLE_AFFINITY`
/// is `fast` and L3 domain pinning applies.
#[cfg(windows)]
fn primary_l3_pin_mask() -> Option<usize> {
    if title_affinity() != TitleAffinity::Fast {
        return None;
    }
    topology()?.l3_pin_mask
}

/// Binds `thread` to the primary L3 CCD mask (warning once if the OS refuses).
#[cfg(windows)]
fn bind_to_l3(thread: *mut c_void, mask: usize) {
    let set = crate::modules::files::host!(
        "kernel32.dll",
        "SetThreadAffinityMask": extern "system" fn(*mut c_void, usize) -> usize
    );
    if set(thread, mask) == 0 {
        static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            tracing::warn!(
                mask = format_args!("{mask:#x}"),
                error = %std::io::Error::last_os_error(),
                "L3 CCD pinning: host refused to bind a title thread"
            );
        }
    }
}

/// The host's logical processors of group 0, ordered
/// `[primary-L3 P-cores] -> [other P-cores] -> [E-cores]`, and how many are of
/// the fastest efficiency class. `None` if topology could not be read.
#[cfg(windows)]
fn fast_first() -> Option<(&'static [u8], usize)> {
    topology().map(|t| (t.order.as_slice(), t.fast_count))
}

/// Logical processor numbers ordered
/// `[primary-L3 P-cores] -> [other P-cores] -> [E-cores]` (stable by processor
/// index within each tier).
fn order_with_l3(cores: &[(u8, u8)], primary_l3_mask: u64) -> Vec<u8> {
    let top = cores.iter().map(|c| c.1).max();
    let mut cores = cores.to_vec();
    cores.sort_by(|a, b| {
        let a_primary = Some(a.1) == top
            && u32::from(a.0) < u64::BITS
            && (primary_l3_mask & (1u64 << a.0)) != 0;
        let b_primary = Some(b.1) == top
            && u32::from(b.0) < u64::BITS
            && (primary_l3_mask & (1u64 << b.0)) != 0;
        b_primary
            .cmp(&a_primary)
            .then(b.1.cmp(&a.1))
            .then(a.0.cmp(&b.0))
    });
    cores.into_iter().map(|c| c.0).collect()
}

/// Logical processor numbers ordered fastest first (stable by number), from
/// `(number, efficiency class)` pairs.
#[cfg(test)]
fn order_fast_first(cores: &[(u8, u8)]) -> Vec<u8> {
    order_with_l3(cores, 0)
}

/// How many of the host's logical processors are of its fastest kind (the
/// highest efficiency class): all of them where they are alike.
fn fastest(cores: &[(u8, u8)]) -> usize {
    let top = cores.iter().map(|c| c.1).max();
    cores.iter().filter(|c| Some(c.1) == top).count()
}

/// `VICTORY_TITLE_SLOW_SPREAD=1` (with `fast` affinity): a pool of title
/// processors (more than one) that lands on slow cores may run on any slow core
/// ([`spread_mask`]).
#[cfg(windows)]
fn title_slow_spread() -> bool {
    // PHASE2_HOOK: if A/B live switch support is added, check victory_gpu::switched("VICTORY_TITLE_SLOW_SPREAD").
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TITLE_SLOW_SPREAD").is_some_and(|v| v == "1"))
}

/// [`remap_mask`], except that a pool of title processors (more than one)
/// past the `fast` first of `order` may run on any processor past them: on
/// the slow cores together. A thread pinned to one processor stays on its one
/// core.
fn spread_mask(mask: usize, order: &[u8], fast: usize) -> usize {
    if mask.count_ones() < 2 {
        return remap_mask(mask, order);
    }
    let slow = order
        .iter()
        .skip(fast)
        .filter(|&&p| u32::from(p) < usize::BITS)
        .fold(0usize, |m, &p| m | 1 << p);
    let mut out = 0usize;
    for i in 0..usize::BITS as usize {
        if mask & (1 << i) == 0 {
            continue;
        }
        out |= if i >= fast && i < order.len() {
            slow
        } else {
            remap_mask(1 << i, order)
        };
    }
    out
}

/// The title's processor mask with its processor `i` taken as the `i`-th of
/// `order`; bits past `order` stay as they are.
fn remap_mask(mask: usize, order: &[u8]) -> usize {
    let mut out = 0usize;
    for i in 0..usize::BITS as usize {
        if mask & (1 << i) == 0 {
            continue;
        }
        let to = order.get(i).map_or(i, |&p| p as usize);
        if to < usize::BITS as usize {
            out |= 1 << to;
        }
    }
    out
}

/// Constrains a remapped affinity mask to the primary L3 CCD domain if active,
/// keeping any bits already inside `bound` or falling back to `bound` so no
/// title thread escapes the V-Cache / primary CCD.
fn constrain_to_l3(mapped: usize, bound: Option<usize>) -> usize {
    match bound {
        Some(b) if b != 0 => {
            let clipped = mapped & b;
            if clipped != 0 { clipped } else { b }
        }
        _ => mapped,
    }
}

/// Start routine & parameter boxed for [`title_start`] so every title-created
/// thread enables MXCSR FTZ+DAZ before entering title code.
#[cfg(windows)]
struct ThreadStart {
    start: extern "system" fn(*mut c_void) -> u32,
    parameter: *mut c_void,
}

#[cfg(windows)]
extern "system" fn title_start(raw: *mut c_void) -> u32 {
    // SAFETY: created with `Box::into_raw` by `CreateThread` below for this
    // thread alone.
    let ThreadStart { start, parameter } = *unsafe { Box::from_raw(raw.cast::<ThreadStart>()) };
    console_float_mode();
    start(parameter)
}

/// Intercepts `CreateThread` for title images:
/// 1. Wraps the thread entry point so [`console_float_mode`] (MXCSR FTZ+DAZ)
///    is enabled on every title-created thread before title code runs.
/// 2. When L3 CCD pinning is active, creates the thread suspended, binds it to
///    the primary L3 CCD domain, then resumes it (unless the caller asked for
///    `CREATE_SUSPENDED`).
#[cfg(windows)]
pub extern "system" fn CreateThread(
    attributes: *const c_void,
    stack: usize,
    start: *const c_void,
    parameter: *mut c_void,
    flags: u32,
    id: *mut u32,
) -> *mut c_void {
    const CREATE_SUSPENDED: u32 = 4;
    let create = crate::modules::files::host!(
        "kernel32.dll",
        "CreateThread": extern "system" fn(*const c_void, usize, *const c_void, *mut c_void, u32, *mut u32) -> *mut c_void
    );
    let (start, parameter, wrapped) = if !start.is_null() && flush_denormals() {
        // SAFETY: title passes a Win32 LPTHREAD_START_ROUTINE.
        let routine = unsafe {
            std::mem::transmute::<*const c_void, extern "system" fn(*mut c_void) -> u32>(start)
        };
        let boxed = Box::into_raw(Box::new(ThreadStart {
            start: routine,
            parameter,
        }));
        (
            title_start as *const c_void,
            boxed.cast::<c_void>(),
            Some(boxed),
        )
    } else {
        (start, parameter, None)
    };
    let l3_mask = primary_l3_pin_mask();
    let host_flags = if l3_mask.is_some() {
        flags | CREATE_SUSPENDED
    } else {
        flags
    };
    let thread = create(attributes, stack, start, parameter, host_flags, id);
    if thread.is_null() {
        if let Some(boxed) = wrapped {
            // SAFETY: OS failed to create the thread, so we still own the box.
            drop(unsafe { Box::from_raw(boxed) });
        }
    } else if let Some(mask) = l3_mask {
        bind_to_l3(thread, mask);
        if flags & CREATE_SUSPENDED == 0 {
            crate::modules::files::host!(
                "kernel32.dll",
                "ResumeThread": extern "system" fn(*mut c_void) -> u32
            )(thread);
        }
    }
    thread
}

/// Intercepts `SetThreadAffinityMask`: respects [`title_affinity`], remaps
/// console masks through the L3/P-core processor order, and constrains to the
/// primary L3 CCD domain when L3 pinning is active.
#[cfg(windows)]
pub extern "system" fn SetThreadAffinityMask(thread: *mut c_void, mask: usize) -> usize {
    let host_set = crate::modules::files::host!(
        "kernel32.dll",
        "SetThreadAffinityMask": extern "system" fn(*mut c_void, usize) -> usize
    );
    let mode = title_affinity();
    if mask == 0 || mode == TitleAffinity::Keep {
        return host_set(thread, mask);
    }
    if mode == TitleAffinity::Free {
        let mut group = windows_sys::Win32::System::SystemInformation::GROUP_AFFINITY {
            Mask: 0,
            Group: 0,
            Reserved: [0; 3],
        };
        // SAFETY: valid thread handle and out struct.
        let ok = unsafe {
            windows_sys::Win32::System::Threading::GetThreadGroupAffinity(thread, &mut group)
        };
        return if ok != 0 && group.Mask != 0 {
            group.Mask
        } else {
            1
        };
    }
    let bound = primary_l3_pin_mask();
    let mapped = if let Some((order, fast)) = fast_first() {
        let m = if title_slow_spread() {
            spread_mask(mask, order, fast)
        } else {
            remap_mask(mask, order)
        };
        if m != 0 { m } else { mask }
    } else {
        mask
    };
    let final_mask = constrain_to_l3(mapped, bound);
    host_set(thread, final_mask)
}

/// [`title_affinity`], L3 CCD pinning, and [`title_slow_spread`].
#[cfg(windows)]
pub extern "system" fn SetThreadGroupAffinity(
    thread: *mut c_void,
    affinity: *const windows_sys::Win32::System::SystemInformation::GROUP_AFFINITY,
    previous: *mut windows_sys::Win32::System::SystemInformation::GROUP_AFFINITY,
) -> i32 {
    use windows_sys::Win32::System::Threading::{
        GetThreadGroupAffinity, SetThreadGroupAffinity as host_set,
    };
    let mode = title_affinity();
    if affinity.is_null() || mode == TitleAffinity::Keep {
        // SAFETY: the title's arguments, as given.
        return unsafe { host_set(thread, affinity, previous) };
    }
    if mode == TitleAffinity::Free {
        if !previous.is_null() {
            // SAFETY: the title's thread handle and its out pointer.
            return unsafe { GetThreadGroupAffinity(thread, previous) };
        }
        return 1;
    }
    // SAFETY: the title passes a valid affinity to read.
    let mut asked = unsafe { *affinity };
    if asked.Group == 0
        && let Some((order, fast)) = fast_first()
    {
        let mapped = if title_slow_spread() {
            spread_mask(asked.Mask, order, fast)
        } else {
            remap_mask(asked.Mask, order)
        };
        let given = if mapped != 0 {
            constrain_to_l3(mapped, primary_l3_pin_mask())
        } else {
            constrain_to_l3(asked.Mask, primary_l3_pin_mask())
        };
        static SAID: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());
        let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
        if said.len() < 64 && !said.contains(&asked.Mask) {
            said.push(asked.Mask);
            tracing::info!(
                asked = format_args!("{:#x}", asked.Mask),
                given = format_args!("{given:#x}"),
                "a title thread asks for these processors (logged once per mask)"
            );
        }
        drop(said);
        if given != 0 {
            asked.Mask = given;
        }
    }
    // SAFETY: the title's thread handle and out pointer, our copy of its affinity.
    unsafe { host_set(thread, &asked, previous) }
}

/// Validates a BCP-47 locale override from `VICTORY_GAME_LANGUAGE` (e.g.
/// `"en-US"`, `"es-MX"`, `"zh-CN"`, `"fr-FR"`). Returns `None` for empty /
/// `"auto"` / `"default"` / `"system"`.
fn parse_game_language(raw: Option<&str>) -> Option<String> {
    let tag = raw?.trim();
    if tag.is_empty()
        || tag.eq_ignore_ascii_case("auto")
        || tag.eq_ignore_ascii_case("default")
        || tag.eq_ignore_ascii_case("system")
    {
        return None;
    }
    if tag.len() <= 32
        && tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        Some(tag.replace('_', "-"))
    } else {
        tracing::warn!(
            value = tag,
            "VICTORY_GAME_LANGUAGE: invalid locale tag, ignoring"
        );
        None
    }
}

/// Configured in-game language override from `VICTORY_GAME_LANGUAGE`, if any.
pub(crate) fn game_language_override() -> Option<&'static str> {
    static LANG: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    LANG.get_or_init(|| {
        let parsed = parse_game_language(std::env::var("VICTORY_GAME_LANGUAGE").ok().as_deref());
        if let Some(ref locale) = parsed {
            tracing::info!(
                locale = %locale,
                "game language: overriding system locale (VICTORY_GAME_LANGUAGE)"
            );
        }
        parsed
    })
    .as_deref()
}

/// Writes `locale` as NUL-terminated UTF-16 into `out[..cap]`, returning the
/// number of UTF-16 code units written (including NUL) or `0` on insufficient
/// buffer.
fn write_locale_wide(locale: &str, out: *mut u16, cap: i32) -> i32 {
    let wide: Vec<u16> = locale.encode_utf16().chain(Some(0)).collect();
    if out.is_null() || cap <= 0 || (cap as usize) < wide.len() {
        return 0;
    }
    // SAFETY: caller supplied `out` writable for `cap` UTF-16 code units.
    unsafe {
        std::ptr::copy_nonoverlapping(wide.as_ptr(), out, wide.len());
    }
    wide.len() as i32
}

/// `int GetUserDefaultLocaleName(LPWSTR lpLocaleName, int cchLocaleName)`:
/// titles query this at startup (followed by `LocaleNameToLCID`) to choose
/// their in-game text/subtitle language. Overrides with `VICTORY_GAME_LANGUAGE`
/// when set; falls back to host `kernelbase.dll!GetUserDefaultLocaleName`.
pub extern "system" fn GetUserDefaultLocaleName(out: *mut u16, cap: i32) -> i32 {
    if let Some(locale) = game_language_override() {
        let written = write_locale_wide(locale, out, cap);
        if written == 0 {
            host::set_last_error(ERROR_INSUFFICIENT_BUFFER);
        }
        return written;
    }
    #[cfg(windows)]
    {
        crate::modules::files::host!(
            "kernelbase.dll",
            "GetUserDefaultLocaleName": extern "system" fn(*mut u16, i32) -> i32
        )(out, cap)
    }
    #[cfg(not(windows))]
    {
        write_locale_wide("en-US", out, cap)
    }
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "kernel",
        dlls: &[
            "kernel32.dll",
            "kernelbase.dll",
            "api-ms-win-core-libraryloader-*",
            "api-ms-win-core-localization-*",
            "api-ms-win-core-processthreads-*",
            "api-ms-win-core-processtopology-*",
            "api-ms-win-core-debug-*",
            "api-ms-win-core-errorhandling-*",
            "api-ms-win-crt-runtime-*",
        ],
        exports: vec![
            hle_export!(__p___argc),
            hle_export!(__p___argv),
            hle_export!(GetModuleHandleW),
            hle_export!(GetModuleHandleA),
            hle_export!(GetModuleFileNameW),
            hle_export!(GetModuleFileNameA),
            hle_export!(GetUserDefaultLocaleName),
            hle_export!(LoadLibraryExA),
            hle_export!(LoadLibraryExW),
            hle_export!(LoadLibraryA),
            hle_export!(LoadLibraryW),
            hle_export!(GetProcAddress),
            hle_export!(FreeLibrary),
            hle_export!(DisableThreadLibraryCalls),
            hle_export!(OutputDebugStringA),
            hle_export!(OutputDebugStringW),
            hle_export!(exit),
            hle_export!(abort),
            hle_export!(terminate),
            hle_export!(_invalid_parameter_noinfo_noreturn),
            hle_export!(TerminateProcess),
            hle_export!(SetUnhandledExceptionFilter),
            hle_export!(SetThreadPriority),
            hle_export!(SetProcessPriorityBoost),
            #[cfg(windows)]
            hle_export!(CreateThread),
            #[cfg(windows)]
            hle_export!(SetThreadAffinityMask),
            #[cfg(windows)]
            hle_export!(SetThreadGroupAffinity),
        ],
    }
}

/// The return addresses above the caller, as `module+rva`, for logs.
#[cfg(feature = "diagnostics")]
pub(crate) fn callers() -> String {
    host::callers()
}

#[cfg(windows)]
mod host {
    use std::ffi::c_void;

    use windows_sys::Win32::Foundation::{FreeLibrary, SetLastError};
    use windows_sys::Win32::System::Diagnostics::Debug::RtlCaptureStackBackTrace;
    use windows_sys::Win32::System::LibraryLoader::{
        DisableThreadLibraryCalls, GetModuleFileNameA, GetModuleFileNameW, GetModuleHandleA,
        GetModuleHandleW, GetProcAddress, LoadLibraryExA, LoadLibraryExW,
    };
    use windows_sys::Win32::System::Threading::TerminateProcess;

    unsafe extern "C" {
        #[link_name = "exit"]
        fn crt_exit(code: i32) -> !;
        #[link_name = "abort"]
        fn crt_abort() -> !;
    }

    // SAFETY (every function): forwarding the title's own arguments to the
    // host API of the same name.

    pub(super) fn get_module_handle_w(name: *const u16) -> *mut c_void {
        // SAFETY: see above.
        unsafe { GetModuleHandleW(name) }
    }

    pub(super) fn get_module_handle_a(name: *const u8) -> *mut c_void {
        // SAFETY: see above.
        unsafe { GetModuleHandleA(name) }
    }

    pub(super) fn get_module_file_name_w(module: *mut c_void, out: *mut u16, size: u32) -> u32 {
        // SAFETY: see above.
        unsafe { GetModuleFileNameW(module, out, size) }
    }

    pub(super) fn get_module_file_name_a(module: *mut c_void, out: *mut u8, size: u32) -> u32 {
        // SAFETY: see above.
        unsafe { GetModuleFileNameA(module, out, size) }
    }

    pub(super) fn set_last_error(code: u32) {
        // SAFETY: see above.
        unsafe { SetLastError(code) }
    }

    pub(super) fn load_library_ex_a(name: *const u8, file: *mut c_void, flags: u32) -> *mut c_void {
        // SAFETY: see above.
        unsafe { LoadLibraryExA(name, file, flags) }
    }

    pub(super) fn load_library_ex_w(
        name: *const u16,
        file: *mut c_void,
        flags: u32,
    ) -> *mut c_void {
        // SAFETY: see above.
        unsafe { LoadLibraryExW(name, file, flags) }
    }

    pub(super) fn get_proc_address(module: *mut c_void, name: *const u8) -> *mut c_void {
        // SAFETY: see above.
        unsafe { GetProcAddress(module, name) }.map_or(std::ptr::null_mut(), |f| f as *mut c_void)
    }

    pub(super) fn free_library(module: *mut c_void) -> i32 {
        // SAFETY: see above.
        unsafe { FreeLibrary(module) }
    }

    pub(super) fn disable_thread_library_calls(module: *mut c_void) -> i32 {
        match victory_loader::disable_thread_calls(module as usize) {
            Some(done) => i32::from(done),
            // SAFETY: see above.
            None => unsafe { DisableThreadLibraryCalls(module) },
        }
    }

    pub(super) fn exit(code: i32) -> ! {
        // SAFETY: see above.
        unsafe { crt_exit(code) }
    }

    pub(super) fn abort() -> ! {
        // SAFETY: see above.
        unsafe { crt_abort() }
    }

    pub(super) fn terminate_process(process: *mut c_void, code: u32) -> i32 {
        // SAFETY: see above.
        unsafe { TerminateProcess(process, code) }
    }

    pub(super) fn set_unhandled_exception_filter(filter: extern "system" fn(*const c_void) -> i32) {
        // SAFETY: our filter takes the exception pointers as an opaque pointer.
        unsafe {
            windows_sys::Win32::System::Diagnostics::Debug::SetUnhandledExceptionFilter(
                std::mem::transmute::<
                    extern "system" fn(*const c_void) -> i32,
                    windows_sys::Win32::System::Diagnostics::Debug::LPTOP_LEVEL_EXCEPTION_FILTER,
                >(filter),
            )
        };
    }

    pub(super) fn report_unhandled(info: *const c_void) {
        // SAFETY: the system's exception pointers, passed to the filter.
        unsafe { victory_loader::report_unhandled(info.cast()) };
    }

    pub(super) fn note_title_output(line: &str) {
        victory_loader::note_title_output(line);
    }

    /// Our caller's callers, as `module+rva`.
    pub(super) fn callers() -> String {
        let mut frames = [std::ptr::null_mut(); 12];
        // SAFETY: fills at most `frames.len()` return addresses.
        let n = unsafe {
            RtlCaptureStackBackTrace(
                2,
                frames.len() as u32,
                frames.as_mut_ptr(),
                std::ptr::null_mut(),
            )
        };
        let names: Vec<_> = frames[..usize::from(n)]
            .iter()
            .map(|&f| victory_loader::locate(f as usize))
            .collect();
        names.join(" < ")
    }
}

#[cfg(not(windows))]
mod host {
    use std::ffi::c_void;

    pub(super) fn get_module_handle_w(_: *const u16) -> *mut c_void {
        std::ptr::null_mut()
    }

    pub(super) fn get_module_handle_a(_: *const u8) -> *mut c_void {
        std::ptr::null_mut()
    }

    pub(super) fn load_library_ex_a(_: *const u8, _: *mut c_void, _: u32) -> *mut c_void {
        std::ptr::null_mut()
    }

    pub(super) fn get_module_file_name_w(_: *mut c_void, _: *mut u16, _: u32) -> u32 {
        0
    }

    pub(super) fn get_module_file_name_a(_: *mut c_void, _: *mut u8, _: u32) -> u32 {
        0
    }

    pub(super) fn set_last_error(_: u32) {}

    pub(super) fn load_library_ex_w(_: *const u16, _: *mut c_void, _: u32) -> *mut c_void {
        std::ptr::null_mut()
    }

    pub(super) fn get_proc_address(_: *mut c_void, _: *const u8) -> *mut c_void {
        std::ptr::null_mut()
    }

    pub(super) fn free_library(_: *mut c_void) -> i32 {
        0
    }

    pub(super) fn disable_thread_library_calls(_: *mut c_void) -> i32 {
        0
    }

    pub(super) fn exit(code: i32) -> ! {
        std::process::exit(code)
    }

    pub(super) fn abort() -> ! {
        std::process::abort()
    }

    pub(super) fn terminate_process(_: *mut c_void, code: u32) -> i32 {
        std::process::exit(code as i32)
    }

    pub(super) fn set_unhandled_exception_filter(_: extern "system" fn(*const c_void) -> i32) {}

    pub(super) fn report_unhandled(_: *const c_void) {}

    pub(super) fn note_title_output(_: &str) {}

    pub(super) fn callers() -> String {
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The title's idle and lowest threads run below normal; the others as
    /// it sets them.
    #[test]
    fn no_title_thread_waits_for_idle_processors() {
        let given: Vec<i32> = [-15, -2, -1, 0, 1, 2, 15].into_iter().map(title_priority).collect();
        assert_eq!(given, [-1, -1, -1, 0, 1, 2, 15]);
        use windows_sys::Win32::System::Threading::{GetCurrentThread, GetThreadPriority};
        std::thread::spawn(|| {
            // SAFETY: plain calls on this thread.
            let thread = unsafe { GetCurrentThread() };
            assert_eq!(SetThreadPriority(thread, -15), 1);
            // SAFETY: as above.
            assert_eq!(unsafe { GetThreadPriority(thread) }, -1);
        })
        .join()
        .unwrap();
    }

    #[test]
    fn title_images_report_their_original_path() {
        let base = 0x7000_0000_0000;
        runtime::set_image_path(base, std::path::Path::new(r"C:\title\game.exe"));
        let module = base as *mut c_void;
        let mut buf = [0xFFFFu16; 32];
        let n = GetModuleFileNameW(module, buf.as_mut_ptr(), buf.len() as u32);
        assert_eq!(
            String::from_utf16_lossy(&buf[..n as usize]),
            r"C:\title\game.exe"
        );
        assert_eq!(buf[n as usize], 0);

        // Too small: truncated, NUL-terminated, the buffer size returned.
        let mut small = [0u8; 4];
        assert_eq!(GetModuleFileNameA(module, small.as_mut_ptr(), 4), 4);
        assert_eq!(&small, &[b'C', b':', b'\\', 0]);
    }

    /// The title's arguments come right after the program, and the list ends
    /// in a null pointer; without any there is only the program.
    #[test]
    fn the_title_gets_its_own_arguments() {
        let read = |made: &TitleArgv| {
            // SAFETY: made above, kept for the whole run.
            unsafe {
                let (count, list) = (*made.count.get() as usize, *made.list.get());
                assert!((*list.add(count)).is_null());
                (0..count)
                    .map(|i| CStr::from_ptr(*list.add(i)).to_str().unwrap().to_owned())
                    .collect::<Vec<_>>()
            }
        };
        let some = title_argv("victory.exe", &["-skipToIIS".into(), "-x=1".into()]);
        assert_eq!(read(&some), ["victory.exe", "-skipToIIS", "-x=1"]);
        assert_eq!(read(&title_argv("victory.exe", &[])), ["victory.exe"]);
        // What the title is given: the same list every time.
        assert_eq!(__p___argc(), __p___argc());
        // SAFETY: as above.
        unsafe { assert_eq!((*__p___argc(), (**__p___argv()).is_null()), (1, false)) };
    }

    fn w(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(Some(0)).collect()
    }

    #[cfg(windows)]
    #[test]
    fn host_lookups_by_name_get_our_overrides() {
        let kernel32 = GetModuleHandleW(w("kernel32.dll").as_ptr());
        assert!(!kernel32.is_null());
        let ours = crate::registry::lookup("kernel32.dll", "CreateFileW").unwrap();
        assert_eq!(
            GetProcAddress(kernel32, c"CreateFileW".as_ptr().cast()) as usize,
            ours
        );
        // A plain name stays the host's.
        let host = host::get_proc_address(kernel32, c"GetTickCount".as_ptr().cast());
        assert!(!host.is_null());
        assert_eq!(
            GetProcAddress(kernel32, c"GetTickCount".as_ptr().cast()),
            host
        );
        // Host DLLs outside the host policy do not exist for the title.
        assert!(LoadLibraryW(w("wininet.dll").as_ptr()).is_null());
        assert!(LoadLibraryA(c"C:\\Windows\\System32\\urlmon".as_ptr().cast()).is_null());
        assert!(GetModuleHandleW(w("WININET.DLL").as_ptr()).is_null());
        assert_eq!(
            // SAFETY: reads this thread's last error.
            unsafe { windows_sys::Win32::Foundation::GetLastError() },
            ERROR_MOD_NOT_FOUND
        );
        assert!(!LoadLibraryW(w("kernel32").as_ptr()).is_null());
        // By ordinal too (ws2_32 #4 is `connect`).
        let ws2 = LoadLibraryW(w("ws2_32.dll").as_ptr());
        assert_eq!(
            GetProcAddress(ws2, 4 as *const u8) as usize,
            crate::registry::lookup("ws2_32.dll", "connect").unwrap()
        );
    }

    #[test]
    fn title_dlls_and_pseudo_modules_are_found_by_name() {
        let base = 0x7100_0000_0000usize;
        runtime::set_image_path(base, std::path::Path::new(r"C:\title\Mapped.dll"));
        runtime::set_title_dll_loader(Box::new(|file| match file {
            "late.dll" => Ok(Some(0x7200_0000_0000)),
            "broken.dll" => Err("bad image".into()),
            _ => Ok(None),
        }));
        let mapped = base as *mut c_void;
        assert_eq!(GetModuleHandleW(w("MAPPED").as_ptr()), mapped);
        assert_eq!(GetModuleHandleA(c"sub\\mapped.dll".as_ptr().cast()), mapped);
        assert_eq!(LoadLibraryW(w("mapped.dll").as_ptr()), mapped);
        assert_eq!(FreeLibrary(mapped), 1, "title images stay loaded");

        // Not mapped yet: `LoadLibrary` maps it, `GetModuleHandle` does not.
        assert!(GetModuleHandleW(w("late.dll").as_ptr()).is_null());
        assert_eq!(
            LoadLibraryA(c"late".as_ptr().cast()) as usize,
            0x7200_0000_0000
        );
        assert!(LoadLibraryA(c"broken.dll".as_ptr().cast()).is_null());
        // As data it runs no code, so the host loads it (and finds nothing).
        let data = LoadLibraryExW(w("late.dll").as_ptr(), std::ptr::null_mut(), 0x2);
        assert_ne!(data as usize, 0x7200_0000_0000);

        let runtime = LoadLibraryA(c"xgameruntime.dll".as_ptr().cast());
        assert!(!runtime.is_null());
        assert_eq!(GetModuleHandleW(w("XGameRuntime.dll").as_ptr()), runtime);
    }

    /// No buffer: nothing written, the error says it was too small.
    #[test]
    fn a_title_image_name_into_no_buffer() {
        let base = 0x7300_0000_0000;
        runtime::set_image_path(base, std::path::Path::new(r"C:\title\game.exe"));
        let module = base as *mut c_void;
        assert_eq!(GetModuleFileNameW(module, std::ptr::null_mut(), 0), 0);
        assert_eq!(GetModuleFileNameA(module, std::ptr::null_mut(), 0), 0);
        #[cfg(windows)]
        {
            // SAFETY: reads this thread's last error.
            let last = unsafe { windows_sys::Win32::Foundation::GetLastError() };
            assert_eq!(last, ERROR_INSUFFICIENT_BUFFER);
        }
    }

    #[test]
    fn fast_cores_come_first_and_slow_pools_spread_across_slow_cores() {
        let fast = [0u8, 1, 6, 7, 8, 9, 18, 19];
        let cores: Vec<(u8, u8)> = (0..20u8)
            .map(|p| (p, u8::from(fast.contains(&p))))
            .collect();
        let order = order_fast_first(&cores);
        let n = fastest(&cores);
        assert_eq!(n, 8);
        assert_eq!(&order[..8], &fast);
        // Past the host's processors a bit stays where it is.
        assert_eq!(remap_mask(1 << 40, &order), 1 << 40);
        // Slow cores are 2-5 and 10-17.
        let slow = 0x3_FC3C;
        assert_eq!(spread_mask(0x1F00, &order, n), slow);
        // A single-core pin stays on its single core.
        assert_eq!(spread_mask(1 << 13, &order, n), remap_mask(1 << 13, &order));
        // A fast-only pool stays one-to-one on the fast cores.
        assert_eq!(spread_mask(0x00FF, &order, n), remap_mask(0x00FF, &order));
        // When all cores are alike, nothing spreads.
        let alike: Vec<(u8, u8)> = (0..8u8).map(|p| (p, 0)).collect();
        let alike_order = order_fast_first(&alike);
        assert_eq!(fastest(&alike), 8);
        assert_eq!(spread_mask(0xF0, &alike_order, 8), 0xF0);
    }

    #[test]
    fn priority_cap_preserves_floor_lift_and_time_critical() {
        let capped: Vec<i32> = [-15, -2, -1, 0, 1, 2, 14, 15, 16]
            .into_iter()
            .map(|p| adjust_title_priority(p, true, Some(1)))
            .collect();
        assert_eq!(capped, [-1, -1, -1, 0, 1, 1, 1, 15, 16]);

        let raw: Vec<i32> = [-15, -2, 2, 15]
            .into_iter()
            .map(|p| adjust_title_priority(p, false, None))
            .collect();
        assert_eq!(raw, [-15, -2, 2, 15]);
    }

    #[test]
    fn l3_cache_domain_selection_and_ordering() {
        // Symmetric dual-CCD >= 14T/CCD picks lowest-numbered CCD.
        let first = 0xffffu64;
        let second = 0xffff_0000u64;
        assert_eq!(
            largest_cache_mask(&[(32, second), (32, first)], first | second),
            first
        );
        // Symmetric dual-CCD < 14T/CCD keeps the union.
        let twelve_a = 0x0fffu64;
        let twelve_b = 0x0fff_0000u64;
        assert_eq!(
            largest_cache_mask(&[(32, twelve_a), (32, twelve_b)], twelve_a | twelve_b),
            twelve_a | twelve_b
        );
        // Asymmetric X3D picks larger V-Cache CCD (even if higher-numbered).
        assert_eq!(
            largest_cache_mask(&[(32, first), (96, second)], first | second),
            second
        );
        // Ordering places primary-L3 P-cores -> other P-cores -> E-cores.
        let cores = vec![(0, 1), (1, 1), (2, 1), (3, 1), (4, 0), (5, 0)];
        let ordered = order_with_l3(&cores, 0b1100);
        assert_eq!(ordered, vec![2, 3, 0, 1, 4, 5]);
        // Constrain clamps into primary L3 domain.
        assert_eq!(constrain_to_l3(0b0011, Some(0b1100)), 0b1100);
        assert_eq!(constrain_to_l3(0b0101, Some(0b1100)), 0b0100);
    }

    #[test]
    fn game_language_override_accepts_bcp47_and_ignores_auto_or_invalid() {
        assert_eq!(parse_game_language(None), None);
        assert_eq!(parse_game_language(Some("")), None);
        assert_eq!(parse_game_language(Some("auto")), None);
        assert_eq!(parse_game_language(Some("Default")), None);
        assert_eq!(parse_game_language(Some("system")), None);
        assert_eq!(parse_game_language(Some("es-MX")).as_deref(), Some("es-MX"));
        assert_eq!(
            parse_game_language(Some(" zh_CN ")).as_deref(),
            Some("zh-CN")
        );
        assert_eq!(parse_game_language(Some("bad locale!")), None);
    }

    #[test]
    fn locale_wide_writes_nul_terminated_utf16_and_checks_capacity() {
        let mut buf = [0u16; 16];
        let len = write_locale_wide("fr-FR", buf.as_mut_ptr(), buf.len() as i32);
        assert_eq!(len, 6);
        assert_eq!(String::from_utf16_lossy(&buf[..5]), "fr-FR");
        assert_eq!(buf[5], 0);
        assert_eq!(write_locale_wide("fr-FR", buf.as_mut_ptr(), 5), 0);
        assert_eq!(write_locale_wide("fr-FR", std::ptr::null_mut(), 16), 0);
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn console_float_mode_sets_ftz_and_daz_bits() {
        std::thread::spawn(|| {
            console_float_mode();
            let mut csr = 0u32;
            // SAFETY: reads this thread's MXCSR.
            unsafe {
                std::arch::asm!("stmxcsr [{}]", in(reg) &raw mut csr, options(nostack));
            }
            if flush_denormals() {
                assert_eq!(csr & FTZ_DAZ, FTZ_DAZ);
            }
        })
        .join()
        .unwrap();
    }
}
