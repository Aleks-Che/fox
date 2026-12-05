//! What the title does with queries (`VICTORY_QUERY_COUNT=1`; off): the
//! first step before real occlusion answers. Today a query runs nowhere:
//! `BeginQuery`/`EndQuery` do nothing, and `ResolveQueryData` writes fixed
//! values (an occlusion count of 2^20 samples, binary occlusion "visible",
//! the GPU clock for timestamps; `super::resolve_queries`). Whether that
//! costs frame rate depends on what the title does with the results: this
//! counts, by query type, the queries begun and ended and those resolved,
//! where each resolve writes (a heap the processor reads, or one the card
//! reads), and how many indirect executions later take their arguments or
//! their count from memory a resolve wrote. Predication is not counted
//! here: the list's `SetPredication` has no handler, and an unhandled slot
//! logs itself once (`crate::object`); no log shows it.
//!
//! A line every 5 s while any query was seen:
//! "queries (VICTORY_QUERY_COUNT), last N s: ...".

use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Query types of D3D12: occlusion, binary occlusion, timestamp, pipeline
/// statistics, and all others together.
pub(crate) const KINDS: usize = 5;
const KIND_NAMES: [&str; KINDS] = ["occlusion", "binary occlusion", "timestamp", "pipeline statistics", "other"];

/// Where a resolve writes, by the destination buffer's heap: one the
/// processor reads (read-back, or custom with write-back pages), one only
/// the card reads (default, custom without CPU pages), an upload heap,
/// title memory by address, not known, or a custom heap with write-combined
/// pages (the processor maps it, slow to read: told apart so that it does
/// not pass for card-only).
pub(crate) const PLACES: usize = 6;
const PLACE_NAMES: [&str; PLACES] = ["CPU-read", "card-only", "upload", "title memory", "unknown", "CPU-mapped write-combined"];

pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_QUERY_COUNT").is_some_and(|v| v == "1"))
}

/// The index of a D3D12 query type (`D3D12_QUERY_TYPE`) in the counts.
pub(crate) fn kind_index(kind: u32) -> usize {
    match kind {
        0 => 0,
        1 => 1,
        2 => 2,
        3 => 3,
        _ => 4,
    }
}

/// Where a heap of `heap_kind` (`D3D12_HEAP_TYPE`) with `cpu_pages`
/// (`D3D12_CPU_PAGE_PROPERTY`, for custom heaps) puts what is written:
/// `None` for title memory by address.
pub(crate) fn place_index(heap: Option<(u32, u32)>) -> usize {
    const DEFAULT: u32 = 1;
    const UPLOAD: u32 = 2;
    const READBACK: u32 = 3;
    const CUSTOM: u32 = 4;
    const WRITE_COMBINE: u32 = 2;
    const WRITE_BACK: u32 = 3;
    match heap {
        None => 3,
        Some((READBACK, _)) => 0,
        Some((CUSTOM, WRITE_BACK)) => 0,
        Some((CUSTOM, WRITE_COMBINE)) => 5,
        Some((DEFAULT, _)) | Some((CUSTOM, _)) => 1,
        Some((UPLOAD, _)) => 2,
        Some(_) => 4,
    }
}

static BEGUN: [AtomicU64; KINDS] = [const { AtomicU64::new(0) }; KINDS];
static ENDED: [AtomicU64; KINDS] = [const { AtomicU64::new(0) }; KINDS];
static RESOLVES: [AtomicU64; KINDS] = [const { AtomicU64::new(0) }; KINDS];
static RESOLVED: [AtomicU64; KINDS] = [const { AtomicU64::new(0) }; KINDS];
/// Resolves by query type and place.
static PLACED: [[AtomicU64; PLACES]; KINDS] = [const { [const { AtomicU64::new(0) }; PLACES] }; KINDS];
/// Indirect executions, and those whose arguments or count lie in memory a
/// resolve wrote.
static INDIRECT: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The ranges resolves wrote, most recent last, at most [`WRITTEN_MOST`].
static WRITTEN: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());
const WRITTEN_MOST: usize = 256;

pub(crate) fn begin(kind: u32) {
    BEGUN[kind_index(kind)].fetch_add(1, Relaxed);
    line();
}

pub(crate) fn end(kind: u32) {
    ENDED[kind_index(kind)].fetch_add(1, Relaxed);
}

/// A resolve of `count` queries of `kind` into `[at, at + bytes)`, in a heap
/// `heap` (see [`place_index`]).
pub(crate) fn resolve(kind: u32, count: u32, heap: Option<(u32, u32)>, at: u64, bytes: u64) {
    let k = kind_index(kind);
    RESOLVES[k].fetch_add(1, Relaxed);
    RESOLVED[k].fetch_add(u64::from(count), Relaxed);
    PLACED[k][place_index(heap)].fetch_add(1, Relaxed);
    if bytes > 0 {
        note_written(&mut WRITTEN.lock().unwrap_or_else(|e| e.into_inner()), at, bytes);
    }
    line();
}

/// Keeps `[at, at + bytes)` among the ranges resolves wrote (the same range
/// once; the oldest goes past [`WRITTEN_MOST`]).
fn note_written(written: &mut Vec<(u64, u64)>, at: u64, bytes: u64) {
    let range = (at, at.saturating_add(bytes));
    if let Some(i) = written.iter().position(|r| *r == range) {
        written.remove(i);
    } else if written.len() >= WRITTEN_MOST {
        written.remove(0);
    }
    written.push(range);
}

/// Whether `address` lies in a range a resolve wrote.
fn in_written(written: &[(u64, u64)], address: u64) -> bool {
    written.iter().any(|&(a, b)| a <= address && address < b)
}

/// An indirect execution whose arguments are at `arguments` and its count,
/// if any, at `counter`.
pub(crate) fn indirect(arguments: Option<u64>, counter: Option<u64>) {
    INDIRECT[0].fetch_add(1, Relaxed);
    let written = WRITTEN.lock().unwrap_or_else(|e| e.into_inner());
    if written.is_empty() {
        return;
    }
    if arguments.is_some_and(|a| in_written(&written, a)) || counter.is_some_and(|c| in_written(&written, c)) {
        INDIRECT[1].fetch_add(1, Relaxed);
    }
}

/// The line, every 5 s or more while queries come.
fn line() {
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = START.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64;
    let last = LAST.load(Relaxed);
    if now.saturating_sub(last) < 5000 || LAST.compare_exchange(last, now, Relaxed, Relaxed).is_err() {
        return;
    }
    let take = |a: &[AtomicU64; KINDS]| -> [u64; KINDS] { std::array::from_fn(|i| a[i].swap(0, Relaxed)) };
    let (begun, ended, resolves, resolved) = (take(&BEGUN), take(&ENDED), take(&RESOLVES), take(&RESOLVED));
    let placed: [[u64; PLACES]; KINDS] = std::array::from_fn(|k| std::array::from_fn(|p| PLACED[k][p].swap(0, Relaxed)));
    let indirect = [INDIRECT[0].swap(0, Relaxed), INDIRECT[1].swap(0, Relaxed)];
    let secs = (now - last).max(1) as f64 / 1000.0;
    let mut parts = Vec::new();
    for k in 0..KINDS {
        if begun[k] + ended[k] + resolves[k] == 0 {
            continue;
        }
        let places: Vec<String> = (0..PLACES).filter(|&p| placed[k][p] > 0).map(|p| format!("{} {}", placed[k][p], PLACE_NAMES[p])).collect();
        parts.push(format!(
            "{}: {} begun, {} ended, {} resolves of {} queries (into {})",
            KIND_NAMES[k],
            begun[k],
            ended[k],
            resolves[k],
            resolved[k],
            if places.is_empty() { "-".to_owned() } else { places.join(", ") }
        ));
    }
    if parts.is_empty() {
        return;
    }
    tracing::info!(
        "queries (VICTORY_QUERY_COUNT), last {secs:.1} s: {}; indirect executions {}, of them {} with arguments or count where a resolve wrote",
        parts.join("; "),
        indirect[0],
        indirect[1]
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_types_and_heaps_are_told_apart() {
        assert_eq!([0, 1, 2, 3, 7].map(kind_index), [0, 1, 2, 3, 4]);
        // Read-back and custom write-back: the processor reads them.
        assert_eq!(place_index(Some((3, 0))), 0);
        assert_eq!(place_index(Some((4, 3))), 0);
        // Default and custom without CPU pages: the card alone.
        assert_eq!(place_index(Some((1, 0))), 1);
        assert_eq!(place_index(Some((4, 1))), 1);
        // Custom write-combined: mapped by the processor, apart.
        assert_eq!(place_index(Some((4, 2))), 5);
        assert_eq!(place_index(Some((2, 0))), 2);
        assert_eq!(place_index(None), 3);
        assert_eq!(place_index(Some((9, 0))), 4);
    }

    #[test]
    fn resolved_ranges_are_kept_and_looked_up() {
        let mut w = Vec::new();
        note_written(&mut w, 0x1000, 0x40);
        note_written(&mut w, 0x2000, 0x10);
        assert!(in_written(&w, 0x1000));
        assert!(in_written(&w, 0x103f));
        assert!(!in_written(&w, 0x1040));
        assert!(in_written(&w, 0x2008));
        // The same range again moves to the end, not twice.
        note_written(&mut w, 0x1000, 0x40);
        assert_eq!(w, [(0x2000, 0x2010), (0x1000, 0x1040)]);
        // At most WRITTEN_MOST ranges: the oldest goes.
        for i in 0..WRITTEN_MOST as u64 {
            note_written(&mut w, 0x10_0000 + i * 0x100, 0x10);
        }
        assert_eq!(w.len(), WRITTEN_MOST);
        assert!(!in_written(&w, 0x2008));
    }
}
