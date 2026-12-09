//! `victory warm`: host pipelines made ahead of a run (`known_pipelines`), in
//! processes of their own: a compiler that crashes or hangs costs the
//! pipelines its process was making, which are then made again one by one.
//!
//! AMD's driver keeps what a process compiles where later runs read it only
//! for the first [`DRIVER_CACHE_PARTS`] processes of one executable at a time.
//! The warm used to start two thirds of the logical cores' worth of processes
//! (21 on a 32-thread processor), and what the eleventh and later ones made
//! went into caches no run reads. Now it starts at most [`PROCESSES`] (fewer
//! while other processes of this executable run), each making pipelines on
//! several threads, so as many are made at once as before.
//! `VICTORY_WARM_PROCESSES=<n>` sets the number of processes. After ReVIctory
//! 164990664 (zeex64), GPL-3.0-or-later; xcl 49d6b34f3 (raylitebull) took the
//! same idea from it.

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use victory_hle::known_pipelines as known;

/// Pipelines a process makes before another takes its place: the compiler's
/// and the translations' memory goes with it.
const AT_ONCE: usize = 40;
/// A pipeline that takes longer is taken for one the compiler hangs on.
const LONGEST: Duration = Duration::from_secs(180);

/// As the runs count one that takes long.
const SLOW_MS: f64 = 1000.0;

/// AMD's driver shader-cache partition limit per executable file name.
/// PHASE2_HOOK: can re-export from `victory_hle::known_pipelines::DRIVER_CACHE_PARTS` once exposed.
pub(crate) const DRIVER_CACHE_PARTS: usize = 10;

/// Processes at most by default: of the driver's cache parts, one is left for
/// a run (or another tool) started meanwhile and one is the warm's own.
const PROCESSES: usize = 8;

/// NVIDIA's driver has no per-executable cache-part limit, so more processes
/// may compile at once (the AMD-safe [`PROCESSES`] cap does not apply to it).
const NVIDIA_PROCESSES: usize = 24;

/// Counts other running processes with this executable's file name (AMD's
/// driver cache parts are keyed per file name).
/// PHASE2_HOOK: can delegate to `victory_hle::known_pipelines::others_of_this_executable()` once exposed.
fn others_of_this_executable() -> usize {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    let Some(name) = std::env::current_exe()
        .ok()
        .and_then(|p| Some(p.file_name()?.to_string_lossy().to_lowercase()))
    else {
        return 0;
    };
    let me = std::process::id();
    let mut n = 0;
    // SAFETY: a snapshot of ours, walked with a sized entry and closed.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return 0;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut more = Process32FirstW(snapshot, &mut entry) != 0;
        while more {
            let len = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            if entry.th32ProcessID != me
                && String::from_utf16_lossy(&entry.szExeFile[..len]).to_lowercase() == name
            {
                n += 1;
            }
            more = Process32NextW(snapshot, &mut entry) != 0;
        }
        CloseHandle(snapshot);
    }
    n
}

/// The processes, and the threads in each, for `jobs` pipelines at once while
/// `others` other processes of this executable run: `asked`
/// (`VICTORY_WARM_PROCESSES`), else at most [`PROCESSES`] and no more than
/// the driver's cache parts left (at least one). The AMD-safe path.
fn processes_and_threads(jobs: usize, others: usize, asked: Option<usize>) -> (usize, usize) {
    processes_and_threads_for(jobs, others, asked, false)
}

/// As [`processes_and_threads`], with the NVIDIA raise: on NVIDIA the driver
/// keeps no per-executable cache parts, so up to [`NVIDIA_PROCESSES`] processes
/// compile at once (the `others` headroom does not apply). AMD and unknown hosts
/// keep the `<= 8` process invariant ([`PROCESSES`], [`DRIVER_CACHE_PARTS`]).
fn processes_and_threads_for(jobs: usize, others: usize, asked: Option<usize>, nvidia: bool) -> (usize, usize) {
    let jobs = jobs.max(1);
    let processes = asked
        .unwrap_or_else(|| {
            if nvidia {
                NVIDIA_PROCESSES
            } else {
                DRIVER_CACHE_PARTS.saturating_sub(1 + others).min(PROCESSES)
            }
        })
        .clamp(1, jobs);
    (processes, jobs.div_ceil(processes))
}

fn folder() -> Result<PathBuf> {
    let cfg = victory_core::Config::load()?;
    Ok(cfg.cache_subdir("shaders")?.with_file_name("pipelines"))
}

pub fn run(
    jobs: Option<usize>,
    limit: Option<usize>,
    again: bool,
    used: bool,
    these: Option<String>,
    threads: Option<usize>,
) -> Result<()> {
    let dir = folder()?;
    if let Some(these) = these {
        return make(&dir, &these, threads.unwrap_or(1));
    }
    let began = Instant::now();
    victory_hle::known_pipelines::use_translations(dir.with_file_name("shaders"));
    let fingerprint = known::fingerprint();
    let done_file = dir.join("warm-done.txt");
    let bad_file = dir.join("warm-bad.txt");
    let keys = known::keys(&dir);
    let listed = std::fs::read_to_string(&done_file).unwrap_or_default();
    let mut done: HashSet<&str> = HashSet::new();
    for line in listed.lines() {
        if let Some((of, key)) = line.split_once(' ')
            && of == fingerprint
        {
            done.insert(key);
        }
    }
    let bad = std::fs::read_to_string(&bad_file).unwrap_or_default();
    let bad: HashSet<&str> = bad.lines().filter_map(|l| l.split(' ').next()).collect();
    let early = std::fs::read_to_string(dir.join("early-pipelines.txt")).unwrap_or_default();
    let early: HashSet<&str> = early.lines().collect();
    // Those earlier runs drew with first, the others in no order (by key).
    let mut all: Vec<usize> = (0..keys.len())
        .filter(|&n| {
            let key = keys[n].as_str();
            (again || !done.contains(key)) && !bad.contains(key) && (!used || early.contains(key))
        })
        .collect();
    all.sort_by_key(|&n| (!early.contains(keys[n].as_str()), &keys[n]));
    all.truncate(limit.unwrap_or(usize::MAX));
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get());
    // NVIDIA has no driver-cache-part limit: more pipelines (and processes) at
    // once. AMD and unknown hosts keep the conservative default and the <= 8
    // process invariant (the driver throws its cache past 10 processes).
    let nvidia = known::nvidia_host();
    let jobs = jobs.unwrap_or(if nvidia { cores } else { cores * 2 / 3 }).max(1);
    let others = others_of_this_executable();
    let asked = std::env::var("VICTORY_WARM_PROCESSES")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok());
    let (processes, threads) = processes_and_threads_for(jobs, others, asked, nvidia);
    if !nvidia && processes + 1 + others > DRIVER_CACHE_PARTS {
        println!(
            "warning: {processes} processes with this one and {others} others of this program: past {DRIVER_CACHE_PARTS} at once, AMD's driver keeps what a process compiles where no run reads it"
        );
    }
    println!(
        "{} pipelines known, {} made before ({fingerprint}), {} bad; {} to make, {processes} processes of {threads} threads ({jobs} at once; {others} other processes of this program)",
        keys.len(),
        done.len(),
        bad.len(),
        all.len()
    );
    let chunks: Vec<&[usize]> = all.chunks(AT_ONCE * threads).collect();
    let next = AtomicUsize::new(0);
    let state = Mutex::new((Vec::<f64>::new(), 0usize, 0usize));
    let done_out = Mutex::new(
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&done_file)?,
    );
    // (Read back by the runs: these are made beside the others, not before.)
    let slow_out = Mutex::new(
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("slow-pipelines.txt"))?,
    );
    let bad_out = Mutex::new(
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&bad_file)?,
    );
    let each = |n: usize, ms: f64, there: bool| {
        if ms >= SLOW_MS {
            let _ = writeln!(lock(&slow_out), "\n{} {ms:.0}", keys[n]);
        }
        let mut state = lock(&state);
        state.0.push(ms);
        state.1 += usize::from(!there);
        let count = state.0.len();
        if count.is_multiple_of(1000) {
            println!(
                "{count} of {}, {:.0} s",
                all.len(),
                began.elapsed().as_secs_f64()
            );
        }
        drop(state);
        let _ = writeln!(lock(&done_out), "{fingerprint} {}", keys[n]);
    };
    let bad_one = |n: usize, why: &str| {
        println!("pipeline {n} {}: {why}", keys[n]);
        // The fingerprint last: a run leaves the pipeline out only under the same one (`library::bad`).
        let _ = writeln!(
            lock(&bad_out),
            "{} {why} fingerprint={fingerprint}",
            keys[n]
        );
        lock(&state).2 += 1;
    };
    std::thread::scope(|s| {
        for _ in 0..processes.min(chunks.len()) {
            s.spawn(|| {
                while let Some(&chunk) = chunks.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let mut rest: Vec<usize> = chunk.to_vec();
                    while !rest.is_empty() {
                        let (made, begun, ended) = child(&rest, threads, each);
                        let Some(why) = ended else { break };
                        rest.retain(|n| !made.contains(n));
                        if begun.is_empty() {
                            // Ended before it began one: drop the first left, as before.
                            if let Some(n) = rest.first().copied() {
                                rest.remove(0);
                                bad_one(n, &why);
                            }
                            continue;
                        }
                        // Retry each in-flight pipeline alone so only the crashing one is marked bad.
                        rest.retain(|n| !begun.contains(n));
                        if let [n] = begun[..] {
                            bad_one(n, &why);
                            continue;
                        }
                        for n in begun {
                            let (made, _, ended) = child(&[n], 1, each);
                            if let Some(why) = ended.filter(|_| !made.contains(&n)) {
                                bad_one(n, &why);
                            }
                        }
                    }
                }
            });
        }
    });
    let (mut times, refused, crashed) = state.into_inner().unwrap_or_else(|e| e.into_inner());
    times.sort_by(f64::total_cmp);
    let at = |q: f64| {
        times
            .get((times.len() as f64 * q) as usize)
            .copied()
            .unwrap_or(0.0)
    };
    println!(
        "{} made in {:.0} s ({refused} have no host pipeline, {crashed} ended their process); ms each: median {:.1}, p90 {:.1}, p99 {:.1}, most {:.0}, sum {:.0} s",
        times.len(),
        began.elapsed().as_secs_f64(),
        at(0.5),
        at(0.9),
        at(0.99),
        times.last().copied().unwrap_or(0.0),
        times.iter().sum::<f64>() / 1e3
    );
    Ok(())
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Has a process make `these` on `threads` threads; returns those it made,
/// those it had begun and not finished, and how it ended if not well (when
/// well, every one counts as made).
fn child(
    these: &[usize],
    threads: usize,
    mut each: impl FnMut(usize, f64, bool),
) -> (HashSet<usize>, Vec<usize>, Option<String>) {
    let all = || these.iter().copied().collect::<HashSet<usize>>();
    let list: Vec<String> = these.iter().map(usize::to_string).collect();
    let spawned = std::env::current_exe().and_then(|exe| {
        use std::os::windows::process::CommandExt;
        const IDLE_PRIORITY_CLASS: u32 = 0x40;
        Command::new(exe)
            .args([
                "warm",
                "--threads",
                &threads.max(1).to_string(),
                "--these",
                &list.join(","),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(IDLE_PRIORITY_CLASS)
            .spawn()
    });
    let Ok(mut process) = spawned else {
        return (all(), Vec::new(), None);
    };
    let Some(out) = process.stdout.take() else {
        return (all(), Vec::new(), None);
    };
    let process = Mutex::new(process);
    let (heard, over) = (Mutex::new(Instant::now()), AtomicBool::new(false));
    let hung = AtomicBool::new(false);
    let mut made = HashSet::new();
    // In the order begun, without those made since.
    let mut begun: Vec<usize> = Vec::new();
    std::thread::scope(|s| {
        let watchdog = s.spawn(|| {
            loop {
                std::thread::park_timeout(Duration::from_millis(500));
                if over.load(Ordering::Acquire) {
                    return;
                }
                if lock(&heard).elapsed() > LONGEST {
                    hung.store(true, Ordering::Relaxed);
                    let _ = lock(&process).kill();
                    return;
                }
            }
        });
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            *lock(&heard) = Instant::now();
            let mut words = line.split(' ');
            match words.next() {
                Some("at") => {
                    if let Some(Ok(n)) = words.next().map(str::parse::<usize>) {
                        begun.push(n);
                    }
                }
                Some("made") => {
                    if let (Some(n), Some(ms), Some(there)) =
                        (words.next(), words.next(), words.next())
                        && let (Ok(n), Ok(ms)) = (n.parse::<usize>(), ms.parse())
                    {
                        begun.retain(|&b| b != n);
                        made.insert(n);
                        each(n, ms, there == "1");
                    }
                }
                _ => {}
            }
        }
        over.store(true, Ordering::Release);
        watchdog.thread().unpark();
    });
    let status = lock(&process).wait();
    let well = status.as_ref().is_ok_and(|s| s.success());
    if well {
        return (all(), Vec::new(), None);
    }
    let why = if hung.load(Ordering::Relaxed) {
        format!("hung for {} s", LONGEST.as_secs())
    } else {
        status.map_or_else(|e| e.to_string(), |s| format!("{s}"))
    };
    (made, begun, Some(why))
}

/// What such a process does: `these` on `threads` threads, each with every
/// `threads`-th of them (a line per pipeline begun and made, whole lines).
fn make(dir: &Path, these: &str, threads: usize) -> Result<()> {
    let these: Vec<usize> = these
        .split(',')
        .map(|n| n.parse().context("--these"))
        .collect::<Result<_>>()?;
    let cfg = victory_core::Config::load()?;
    victory_hle::known_pipelines::use_translations(cfg.cache_subdir("shaders")?);
    let out = Mutex::new(std::io::stdout());
    let threads = threads.clamp(1, these.len().max(1));
    std::thread::scope(|s| {
        for t in 0..threads {
            let mine: Vec<usize> = these.iter().skip(t).step_by(threads).copied().collect();
            let out = &out;
            s.spawn(move || {
                known::make(dir, &mine, |n, came| {
                    let mut out = lock(out);
                    let told = match came {
                        None => writeln!(out, "at {n}"),
                        Some((ms, there)) => {
                            writeln!(out, "made {n} {ms:.2} {}", u8::from(there))
                        }
                    };
                    if told.and_then(|()| out.flush()).is_err() {
                        // Whoever asked is gone.
                        std::process::exit(1);
                    }
                });
            });
        }
    });
    // Without what a run's end does (nothing to save, the host's threads).
    let _ = lock(&out).flush();
    std::process::exit(0)
}

#[cfg(test)]
mod tests {
    use super::{NVIDIA_PROCESSES, PROCESSES, processes_and_threads, processes_and_threads_for};

    /// At most eight processes, fewer while others of this program run, as many
    /// at once as asked; `VICTORY_WARM_PROCESSES` wins.
    #[test]
    fn processes_keep_to_the_drivers_cache_parts() {
        assert_eq!(processes_and_threads(21, 0, None), (8, 3));
        assert_eq!(processes_and_threads(21, 3, None), (6, 4));
        assert_eq!(processes_and_threads(21, 12, None), (1, 21));
        assert_eq!(processes_and_threads(4, 0, None), (4, 1));
        assert_eq!(processes_and_threads(21, 0, Some(21)), (21, 1));
        assert_eq!(processes_and_threads(0, 0, None), (1, 1));
    }

    /// The AMD-safe path keeps `<= 8` processes whatever the job count; the
    /// NVIDIA raise lifts the cap (no driver-cache-part limit) but an explicit
    /// `VICTORY_WARM_PROCESSES` still wins on both.
    #[test]
    fn only_nvidia_lifts_the_process_cap_amd_keeps_eight() {
        // AMD / unknown: never past PROCESSES by default, even with many jobs.
        assert_eq!(processes_and_threads_for(64, 0, None, false), (PROCESSES, 8));
        assert_eq!(processes_and_threads_for(64, 3, None, false), (6, 11));
        assert!(processes_and_threads_for(1000, 0, None, false).0 <= PROCESSES);
        // NVIDIA: up to NVIDIA_PROCESSES, the `others` headroom does not apply.
        assert_eq!(processes_and_threads_for(64, 0, None, true), (NVIDIA_PROCESSES, 3));
        assert_eq!(processes_and_threads_for(64, 12, None, true), (NVIDIA_PROCESSES, 3));
        assert_eq!(processes_and_threads_for(8, 0, None, true), (8, 1));
        // An explicit count wins on both paths.
        assert_eq!(processes_and_threads_for(64, 0, Some(3), true), (3, 22));
        assert_eq!(processes_and_threads_for(64, 0, Some(3), false), (3, 22));
        // The AMD invariant the existing test guards is the default path.
        assert_eq!(processes_and_threads(64, 0, None), processes_and_threads_for(64, 0, None, false));
    }
}
