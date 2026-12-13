//! Hang / stall watchdog (`VICTORY_STALL_S`, default `20` s, `0` disables;
//! `VICTORY_STALL=0|off|false` also disables).
//!
//! Each thread that blocks at a lock, fence, or pipeline wait notes what it is
//! waiting for in a cache-line-aligned slot ([`doing`]) using a coarse clock
//! refreshed every 100 ms by the background watchdog thread. When no new frame
//! has begun for `VICTORY_STALL_S` seconds, the watchdog writes a lock-free
//! diagnostic snapshot directly to `stalls.log` (in `VICTORY_DATA_DIR`, before
//! logging via `tracing::warn!` so diagnostics survive dead log pipes), and
//! triggers the registered stack dumper ([`stacks_with`]) at 20 s — before the
//! title's 30 s watchdog kills the process. A second report follows at 3x the
//! interval to distinguish slow progress from a true deadlock.
//!
//! Ported from VODKA (`crates/larp-gpu/src/stall.rs`, GPL-3.0-or-later).

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};

/// What a thread is doing, as noted in its cache-line-aligned slot.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u32)]
#[allow(dead_code)]
pub(crate) enum Doing {
    /// Nothing noted (running, or never waited).
    Nothing = 0,
    /// A worker thread idling between jobs.
    Idle,
    /// Waiting for the guards' lock (`crate::watch`).
    GuardsLock,
    /// Waiting for the write-watch journal's lock (`crate::watch`).
    JournalLock,
    /// Waiting to read title memory while a mapping change is active.
    ReadingWait,
    /// Waiting to change title memory mapping until readers finish.
    ChangeWait,
    /// Handling a guard page write fault.
    Handler,
    /// Waiting for the GPU (a D3D12 fence).
    CardWait,
    /// Waiting for the submission / relay line to advance.
    LineWait,
    /// Waiting for wide-refresh worker threads.
    WideWait,
    /// Waiting for a pipeline compiled on another thread.
    PipelineWait,
    /// Compiling a pipeline on this thread.
    PipelineMake,
}

impl Doing {
    fn from(n: u32) -> Doing {
        const ALL: [Doing; 12] = [
            Doing::Nothing,
            Doing::Idle,
            Doing::GuardsLock,
            Doing::JournalLock,
            Doing::ReadingWait,
            Doing::ChangeWait,
            Doing::Handler,
            Doing::CardWait,
            Doing::LineWait,
            Doing::WideWait,
            Doing::PipelineWait,
            Doing::PipelineMake,
        ];
        ALL.get(n as usize).copied().unwrap_or(Doing::Nothing)
    }
}

/// Maximum number of threads tracked concurrently; threads beyond this are no-ops.
const SLOTS: usize = 256;

/// One thread's stall slot on its own cache line to prevent false sharing.
#[repr(align(64))]
struct Slot {
    /// Windows thread ID (`0`: free).
    thread: AtomicU32,
    what: AtomicU32,
    arg: AtomicU64,
    /// Milliseconds since process start as read from [`COARSE`].
    since: AtomicU64,
}

static SLOT: [Slot; SLOTS] = [const {
    Slot {
        thread: AtomicU32::new(0),
        what: AtomicU32::new(0),
        arg: AtomicU64::new(0),
        since: AtomicU64::new(0),
    }
}; SLOTS];

/// Coarse clock in milliseconds updated every 100 ms by the watchdog thread.
static COARSE: AtomicU64 = AtomicU64::new(0);

fn coarse() -> u64 {
    match COARSE.load(Relaxed) {
        0 => now_ms(),
        at => at,
    }
}

static TAKEN: AtomicU32 = AtomicU32::new(0);

thread_local! {
    /// This thread's slot index (`u32::MAX`: unassigned; `SLOTS`: table full).
    static MINE: std::cell::Cell<u32> = const { std::cell::Cell::new(u32::MAX) };
}

fn now_ms() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

fn thread_id() -> u32 {
    // SAFETY: plain Win32 query.
    unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() }
}

fn slot() -> Option<&'static Slot> {
    let i = MINE.try_with(|m| {
        if m.get() == u32::MAX {
            let i = TAKEN.fetch_add(1, Relaxed).min(SLOTS as u32);
            if (i as usize) < SLOTS {
                SLOT[i as usize].thread.store(thread_id(), Relaxed);
            }
            m.set(i);
        }
        m.get()
    });
    i.ok().and_then(|i| SLOT.get(i as usize))
}

/// RAII guard returned by [`doing`] that restores the previous slot state on drop.
pub(crate) struct Noted {
    before: Option<(u32, u64, u64)>,
}

impl Drop for Noted {
    fn drop(&mut self) {
        if let (Some((what, arg, since)), Some(s)) = (self.before, slot()) {
            s.what.store(what, Relaxed);
            s.arg.store(arg, Relaxed);
            s.since.store(since, Relaxed);
        }
    }
}

/// Notes in this thread's cache-line slot that it is performing `what` (with
/// context `arg`) until the returned [`Noted`] guard is dropped.
pub(crate) fn doing(what: Doing, arg: u64) -> Noted {
    let Some(s) = slot() else {
        return Noted { before: None };
    };
    let before = (
        s.what.load(Relaxed),
        s.arg.load(Relaxed),
        s.since.load(Relaxed),
    );
    s.arg.store(arg, Relaxed);
    s.since.store(coarse(), Relaxed);
    s.what.store(what as u32, Relaxed);
    Noted {
        before: Some(before),
    }
}

/// Last thread to acquire a tracked lock (`0` = `watch::GUARDS`, `1` = `watch::JOURNAL`)
/// and the coarse timestamp (`ms`) when it took it.
pub(crate) static TAKER: [[AtomicU64; 2]; 2] = [const { [const { AtomicU64::new(0) }; 2] }; 2];

/// Records that the current thread acquired tracked lock `which` (`0` or `1`).
pub(crate) fn took(which: usize) {
    let (thread, at) = (u64::from(thread_id()), coarse());
    if TAKER[which][0].load(Relaxed) != thread {
        TAKER[which][0].store(thread, Relaxed);
    }
    if TAKER[which][1].load(Relaxed) != at {
        TAKER[which][1].store(at, Relaxed);
    }
}

/// Parses `VICTORY_STALL` / `VICTORY_STALL_S` into the threshold in seconds
/// (`0` disables the background watchdog; default `20` s).
fn parse_after_s(toggle: Option<&str>, seconds: Option<&str>) -> u64 {
    if let Some(t) = toggle {
        let trimmed = t.trim();
        if trimmed == "0"
            || trimmed.eq_ignore_ascii_case("off")
            || trimmed.eq_ignore_ascii_case("false")
            || trimmed.eq_ignore_ascii_case("no")
        {
            return 0;
        }
    }
    seconds
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(20)
}

fn after_s() -> u64 {
    static S: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *S.get_or_init(|| {
        parse_after_s(
            std::env::var("VICTORY_STALL").ok().as_deref(),
            std::env::var("VICTORY_STALL_S").ok().as_deref(),
        )
    })
}

/// Optional callback that dumps every thread's call stack (`victory_loader::dump_stacks`).
static STACKS: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

/// Registers the stack-dump callback invoked on the first stall trigger (20 s default).
pub fn stacks_with(dump: fn()) {
    let _ = STACKS.set(dump);
}

fn stacks(why: &str) {
    static DONE: AtomicBool = AtomicBool::new(false);
    let Some(dump) = STACKS.get() else { return };
    if DONE.swap(true, Relaxed) {
        return;
    }
    tracing::warn!("stall: {why}; every thread's stack follows (said once)");
    dump();
}

/// Starts the background stall watchdog thread once (no-op when disabled or in tests).
pub(crate) fn start() {
    #[cfg(not(test))]
    {
        static ONCE: std::sync::Once = std::sync::Once::new();
        let bound = after_s();
        if bound == 0 {
            return;
        }
        ONCE.call_once(|| {
            COARSE.store(now_ms(), Relaxed);
            let _ = std::thread::Builder::new()
                .name("victory-stall".into())
                .spawn(move || {
                    let mut frame = crate::frame::current();
                    let mut since = std::time::Instant::now();
                    let mut said = 0u32;
                    loop {
                        std::thread::sleep(std::time::Duration::from_millis(100));
                        COARSE.store(now_ms(), Relaxed);
                        let now = crate::frame::current();
                        if now != frame {
                            (frame, since, said) = (now, std::time::Instant::now(), 0);
                            continue;
                        }
                        let s = since.elapsed().as_secs();
                        if (said == 0 && s >= bound) || (said == 1 && s >= 3 * bound) {
                            said += 1;
                            say(&format!("no frame begun for {s} s (frame {frame})"));
                            if said == 1 {
                                stacks("no frame begun");
                            }
                        }
                    }
                });
        });
    }
}

/// Resolves a thread's Win32 description (`GetThreadDescription`), probing
/// `kernel32.dll` dynamically so older Windows 10 builds degrade cleanly.
fn name_of(thread: u32) -> String {
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree};
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    use windows_sys::Win32::System::Threading::{OpenThread, THREAD_QUERY_LIMITED_INFORMATION};

    type GetDescFn = unsafe extern "system" fn(
        windows_sys::Win32::Foundation::HANDLE,
        *mut *mut u16,
    ) -> i32;
    static GET_DESC: std::sync::OnceLock<Option<GetDescFn>> = std::sync::OnceLock::new();
    let get_desc = *GET_DESC.get_or_init(|| {
        // SAFETY: queries already-loaded `kernel32.dll` for `GetThreadDescription`.
        unsafe {
            let k32: Vec<u16> = "kernel32.dll\0".encode_utf16().collect();
            let h = GetModuleHandleW(k32.as_ptr());
            if h.is_null() {
                return None;
            }
            let f = GetProcAddress(h, c"GetThreadDescription".as_ptr().cast())?;
            Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, GetDescFn>(f))
        }
    });
    let Some(get_desc) = get_desc else {
        return String::new();
    };
    // SAFETY: handle opened and closed here; system string freed via `LocalFree`.
    unsafe {
        let handle = OpenThread(THREAD_QUERY_LIMITED_INFORMATION, 0, thread);
        if handle.is_null() {
            return String::new();
        }
        let mut text: *mut u16 = std::ptr::null_mut();
        let ok = get_desc(handle, &mut text) >= 0 && !text.is_null();
        let mut name = String::new();
        if ok {
            let mut n = 0;
            while *text.add(n) != 0 && n < 256 {
                n += 1;
            }
            name = String::from_utf16_lossy(std::slice::from_raw_parts(text, n));
            LocalFree(text.cast());
        }
        CloseHandle(handle);
        name
    }
}

/// Logs what every tracked thread is waiting for, plus queue/lock/pipeline state,
/// writing directly to `stalls.log` before `tracing::warn!`.
pub(crate) fn say(why: &str) {
    let now = now_ms();
    let taken = (TAKEN.load(Relaxed) as usize).min(SLOTS);
    let mut lines = Vec::new();
    let mut idle = 0usize;
    for s in &SLOT[..taken] {
        let what = Doing::from(s.what.load(Relaxed));
        match what {
            Doing::Nothing => continue,
            Doing::Idle => {
                idle += 1;
                continue;
            }
            _ => {}
        }
        let thread = s.thread.load(Relaxed);
        let arg = s.arg.load(Relaxed);
        lines.push(format!(
            "thread {thread} \"{}\": {what:?} at {arg:#x} for {} ms",
            name_of(thread),
            now.saturating_sub(s.since.load(Relaxed))
        ));
    }
    let queues = crate::queue::held_report();
    let locks = crate::watch::locks_state();
    let [made, loaded, making_now, queued] = crate::pipeline::host_counts();
    let taker = |w: usize| {
        let (t, at) = (TAKER[w][0].load(Relaxed), TAKER[w][1].load(Relaxed));
        if t == 0 {
            "untouched".to_owned()
        } else {
            format!(
                "last taken by thread {t} \"{}\" {} ms ago",
                name_of(t as u32),
                now.saturating_sub(at)
            )
        }
    };
    let head = format!(
        "stall: {why}; {}; pipelines made={made} loaded={loaded} making_now={making_now} queued={queued}; \
         {} threads noted a wait ({idle} idle); guards' lock {} ({}), journal's {} ({})",
        crate::host::submitting_now(),
        lines.len(),
        if locks.0 { "held" } else { "free" },
        taker(0),
        if locks.1 { "held" } else { "free" },
        taker(1),
    );
    // Write to `stalls.log` first so diagnostics survive a wedged log pipe.
    if let Some(dir) = std::env::var_os("VICTORY_DATA_DIR") {
        use std::io::Write;
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(std::path::Path::new(&dir).join("stalls.log"))
        {
            let _ = writeln!(file, "{head}");
            for line in lines.iter().chain(&queues) {
                let _ = writeln!(file, "  {line}");
            }
        }
    }
    tracing::warn!("{head}");
    for line in lines.iter().chain(&queues) {
        tracing::warn!("  stall: {line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doing_guard_nests_and_restores_slot_state() {
        {
            let _outer = doing(Doing::CardWait, 0x1234);
            let s = slot().expect("test thread should claim a stall slot");
            assert_eq!(Doing::from(s.what.load(Relaxed)), Doing::CardWait);
            assert_eq!(s.arg.load(Relaxed), 0x1234);
            {
                let _inner = doing(Doing::PipelineWait, 0x5678);
                assert_eq!(Doing::from(s.what.load(Relaxed)), Doing::PipelineWait);
                assert_eq!(s.arg.load(Relaxed), 0x5678);
            }
            assert_eq!(Doing::from(s.what.load(Relaxed)), Doing::CardWait);
            assert_eq!(s.arg.load(Relaxed), 0x1234);
        }
        let s = slot().unwrap();
        assert_eq!(Doing::from(s.what.load(Relaxed)), Doing::Nothing);
    }

    #[test]
    fn stall_env_parser_defaults_and_disables_cleanly() {
        assert_eq!(parse_after_s(None, None), 20);
        assert_eq!(parse_after_s(Some("1"), Some("15")), 15);
        assert_eq!(parse_after_s(Some("0"), Some("15")), 0);
        assert_eq!(parse_after_s(Some("off"), None), 0);
        assert_eq!(parse_after_s(Some("FALSE"), Some("30")), 0);
        assert_eq!(parse_after_s(None, Some("0")), 0);
        assert_eq!(parse_after_s(None, Some(" 45 ")), 45);
        assert_eq!(parse_after_s(None, Some("bad")), 20);
    }
}
