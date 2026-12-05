//! The card's time by pass and the card's memory by holder, in any build
//! (`VICTORY_PROFILE=1`; off by default; `VICTORY_PROFILE=<from>,<to>,<ms>,<file>`
//! is the CPU sampler of diagnostics builds and does not turn this on).
//!
//! Card time: a timestamp goes into a title list in front of each command of
//! note (draw, indexed draw, mesh dispatch, indirect execution, dispatch, the
//! title's copies, resolves and clears, its full waits, and our own argument
//! clamps and copies at their place recorded among them) and one at the
//! list's end. The submissions stay as batched as without it (the
//! diagnostics builds' `VICTORY_GPU_TIMING` sends each list alone, about ten
//! times the real frame). A list recording takes chunks of one query heap,
//! resolves them into one read-back buffer when it is closed, and its
//! stretches are read when it is next reset: every submission of it has run
//! by then. The stretch from one stamp to the next counts for the first
//! stamp's command and its pipeline. Every 5 s (with the frame-time line):
//! the per-frame card time by kind of command, and the passes (by shader
//! set) that took the card longest.
//!
//! What it measures, and not: a timestamp is written when the card reaches
//! it, and work in front of it may still run (the card overlaps draws), so a
//! pass's time is "from its first command to the next command of note", not
//! its work alone; the parts add up to the title lists' time on the card.
//! Barriers, state and our transitions after a command count with it. Time
//! before a list's first stamp, between lists, and in lists of ours outside
//! title lists (preludes, compares) is not in the sum: compare it with the
//! card-clock line's busy time. A pipeline key is the title pipeline's
//! address: one freed and made again at the same address keeps the first
//! name until the next line.
//!
//! Memory by holder ([`memory_line`]): the card's memory in use as the system
//! counts it, and what our own counters say holds it; the rest is "not
//! counted by us" (driver, DLSS and frame generation, pipelines, swap chain,
//! our small buffers).
//!
//! Our own lists outside the title's (the sends up to copies in the card's
//! memory, the compares after a submission, the fetches of what shaders
//! wrote) get a stamp at their start and end, as kinds of their own
//! ([`own_begin`], [`own_end`]): what of the card's frame is ours.
//!
//! After SloppyBro/bigsplash f697ac93 (`VICTORY_PROFILE`), itself after
//! oberon_miranda `2b1bd2d` (chunked stamps in title lists, read at reset) and
//! trustno1-coder VIctory-NVIDIA PR #4202 (kinds of command, top pipelines;
//! card memory by holder).

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::*;

use super::{HostList, host};

/// The kinds of command a stamp fronts, in the order of [`NAMES`].
pub(crate) const END: u8 = 0;
pub(crate) const DRAW: u8 = 1;
pub(crate) const INDEXED: u8 = 2;
pub(crate) const MESH: u8 = 3;
pub(crate) const INDIRECT_DRAW: u8 = 4;
pub(crate) const INDIRECT_DISPATCH: u8 = 5;
pub(crate) const DISPATCH: u8 = 6;
pub(crate) const COPY: u8 = 7;
#[allow(dead_code)] // kinds of the profile's table not timed now (only the drawing queue's lists are)
pub(crate) const RESOLVE: u8 = 8;
#[allow(dead_code)]
pub(crate) const CLEAR: u8 = 9;
pub(crate) const WAIT: u8 = 10;
/// Ours: a pass that clamps indirect arguments.
pub(crate) const CLAMPS: u8 = 11;
/// Ours: a title buffer copy done at its place in the list.
pub(crate) const PLACED: u8 = 12;
/// Ours: the list of steps done on the card ahead of the title's.
pub(crate) const STEPS: u8 = 13;
/// Ours, lists of their own: what changed goes up to copies in the card's
/// memory, ahead of a submission.
pub(crate) const OWN_SEND: u8 = 14;
/// Ours, lists of their own: the compares after a submission.
pub(crate) const OWN_COMPARE: u8 = 15;
/// Ours, lists of their own: fetches of what shaders wrote.
pub(crate) const OWN_FETCH: u8 = 16;
/// Ours: host ray-tracing structures built or refitted in a title's list (`crate::hwrt`).
pub(crate) const HW_RT_BUILDS: u8 = 17;
const KINDS: usize = 18;
const NAMES: [&str; KINDS] = [
    "end",
    "draws",
    "indexed draws",
    "mesh",
    "indirect draws",
    "indirect dispatches",
    "dispatches",
    "copies",
    "resolves",
    "clears",
    "full waits",
    "ours: argument clamps",
    "ours: copies at their place",
    "ours: card steps",
    "ours: sends up (own lists)",
    "ours: compares (own lists)",
    "ours: fetches (own lists)",
    "ours: hardware ray-tracing builds",
];

/// Stamps per chunk, and chunks in the heap (8 MiB of heap and read-back).
const CHUNK: u32 = 256;
const CHUNKS: u32 = 4096;

/// Whether the profile is on (`VICTORY_PROFILE=1`).
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_PROFILE").is_ok_and(|v| v.trim() == "1"))
}

/// One list recording in how many frames is timed (`VICTORY_PROFILE_EVERY`,
/// 1: all of them).
fn every() -> u64 {
    static N: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("VICTORY_PROFILE_EVERY").ok().and_then(|v| v.trim().parse().ok()).filter(|&n| n > 0).unwrap_or(1)
    })
}

struct Pool {
    heap: ID3D12QueryHeap,
    back: ID3D12Resource,
    /// The read-back buffer's mapping: a tick count per stamp.
    data: usize,
    free: Vec<u32>,
    ticks_per_s: u64,
}

// SAFETY: free-threaded objects; the mapping is written by the CPU only for
// chunks no list holds, behind the lock.
unsafe impl Send for Pool {}

static POOL: Mutex<Option<Option<Pool>>> = Mutex::new(None);

fn with_pool<R>(f: impl FnOnce(&mut Pool) -> R) -> Option<R> {
    let mut made = POOL.lock().unwrap_or_else(|e| e.into_inner());
    let pool = made
        .get_or_insert_with(|| {
            make_pool().inspect_err(|e| tracing::warn!(error = %e, "VICTORY_PROFILE: no timestamps on the card")).ok()
        })
        .as_mut()?;
    Some(f(pool))
}

fn make_pool() -> windows::core::Result<Pool> {
    let host = host().ok_or_else(windows::core::Error::empty)?;
    let count = CHUNK * CHUNKS;
    // SAFETY: plain object creation; the mapping spans the buffer.
    unsafe {
        let mut heap: Option<ID3D12QueryHeap> = None;
        host.device.CreateQueryHeap(
            &D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: count, NodeMask: 0 },
            &mut heap,
        )?;
        let heap = heap.ok_or_else(windows::core::Error::empty)?;
        let back = host.read_back_buffer(8 * u64::from(count)).ok_or_else(windows::core::Error::empty)?;
        let mut data = std::ptr::null_mut();
        back.Map(0, None, Some(&mut data))?;
        let ticks_per_s = host.queue.GetTimestampFrequency()?;
        if data.is_null() || ticks_per_s == 0 {
            return Err(windows::core::Error::empty());
        }
        tracing::info!(
            stamps = count,
            every = every(),
            "VICTORY_PROFILE: the card's time by pass (a timestamp in front of each command of note in the title's lists)"
        );
        Ok(Pool { heap, back, data: data as usize, free: (0..CHUNKS).rev().collect(), ticks_per_s })
    }
}

/// One list recording's stamps: the heap, its chunks, how many of the last
/// one are used, each stamp's slot, kind and pipeline key, and the names of
/// the pipelines it was the first to see.
#[derive(Default)]
pub(crate) struct ListStamps {
    heap: Option<ID3D12QueryHeap>,
    chunks: Vec<u32>,
    used: u32,
    marks: Vec<(u32, u8, usize)>,
    /// Whether this recording was looked at for [`every`], and is timed.
    decided: bool,
    timed: bool,
    /// Pipeline keys this recording already made sure are named.
    named: Vec<usize>,
}

// SAFETY: a free-threaded heap, behind the list's lock.
unsafe impl Send for ListStamps {}

impl Drop for ListStamps {
    /// A list let go without a reset gives its chunks back. (If the card
    /// still had to resolve into them, the next holder reads the wrong
    /// ticks once; lists are let go after their submissions ran.)
    fn drop(&mut self) {
        if !self.chunks.is_empty() {
            let chunks = std::mem::take(&mut self.chunks);
            let _ = with_pool(|pool| pool.free.extend(chunks));
        }
    }
}

/// Since the last line: per kind ticks and stretches, per pipeline key ticks,
/// stretches and kind, ticks of title lists from first stamp to end, lists,
/// and stamps left out (no free chunk).
#[derive(Default)]
struct Sums {
    kinds: [(u64, u64); KINDS],
    by_key: HashMap<usize, (u64, u64, u8)>,
    lists: (u64, u64),
}

static SUMS: Mutex<Option<Sums>> = Mutex::new(None);
static DROPPED: AtomicU64 = AtomicU64::new(0);
static FRAMES: AtomicU64 = AtomicU64::new(0);
/// Pipeline names by key, made when a key is first seen in a line's time.
static NAMES_SEEN: Mutex<Option<HashMap<usize, String>>> = Mutex::new(None);

/// A stamp in `list` (open, about to record a command of `kind`, of title
/// pipeline `key`, 0 if none); `name` names the pipeline the first time the
/// key is seen.
pub(crate) fn mark(list: &HostList, kind: u8, key: usize, name: impl FnOnce() -> String) {
    if !on() {
        return;
    }
    let mut s = list.prof.lock().unwrap_or_else(|e| e.into_inner());
    if !s.decided {
        s.decided = true;
        // (Copy lists take timestamps of another heap type, and a compute
        // queue counts its ticks at its own frequency, which the line does
        // not know: only lists of the drawing queue are timed.)
        // SAFETY: a plain query of an open list.
        let kind_of_list = unsafe { list.list.GetType() };
        s.timed = crate::frame::current().is_multiple_of(every()) && kind_of_list == D3D12_COMMAND_LIST_TYPE_DIRECT;
    }
    if !s.timed {
        return;
    }
    if s.chunks.is_empty() || s.used == CHUNK {
        let got = with_pool(|pool| {
            let chunk = pool.free.pop()?;
            // Zeros: a stamp the card never resolves reads as none.
            // SAFETY: inside the mapping; no list holds the chunk, and the
            // resolves of its last holder have run (it was read at a reset).
            unsafe { std::ptr::write_bytes((pool.data as *mut u64).add((chunk * CHUNK) as usize), 0, CHUNK as usize) };
            Some((chunk, pool.heap.clone()))
        });
        let Some(Some((chunk, heap))) = got else {
            DROPPED.fetch_add(1, Relaxed);
            return;
        };
        s.heap.get_or_insert(heap);
        s.chunks.push(chunk);
        s.used = 0;
    }
    let slot = s.chunks[s.chunks.len() - 1] * CHUNK + s.used;
    s.used += 1;
    s.marks.push((slot, kind, key));
    if key != 0 && !s.named.contains(&key) {
        s.named.push(key);
        let mut names = NAMES_SEEN.lock().unwrap_or_else(|e| e.into_inner());
        names.get_or_insert_with(Default::default).entry(key).or_insert_with(name);
    }
    if let Some(heap) = &s.heap {
        // SAFETY: an open list, our heap, a slot of this recording.
        unsafe { list.list.EndQuery(heap, D3D12_QUERY_TYPE_TIMESTAMP, slot) };
    }
}

/// The list is being closed: the end stamp, and every stamp resolved into
/// the read-back buffer.
pub(crate) fn close(list: &HostList) {
    if !on() || list.prof.lock().unwrap_or_else(|e| e.into_inner()).marks.is_empty() {
        return;
    }
    mark(list, END, 0, String::new);
    let s = list.prof.lock().unwrap_or_else(|e| e.into_inner());
    let (Some(heap), Some(back)) = (&s.heap, with_pool(|pool| pool.back.clone())) else {
        return;
    };
    let last = s.chunks.len().saturating_sub(1);
    for (k, &chunk) in s.chunks.iter().enumerate() {
        let n = if k == last { s.used } else { CHUNK };
        let first = chunk * CHUNK;
        // SAFETY: an open list, our heap and read-back buffer, slots of this
        // recording.
        unsafe { list.list.ResolveQueryData(heap, D3D12_QUERY_TYPE_TIMESTAMP, first, n, &back, 8 * u64::from(first)) };
    }
}

/// The list is reset (every submission of its recording has run): its
/// stretches go to the sums, its chunks back to the pool.
pub(crate) fn harvest(list: &HostList) {
    if !on() {
        return;
    }
    let mut s = list.prof.lock().unwrap_or_else(|e| e.into_inner());
    let (marks, chunks) = (std::mem::take(&mut s.marks), std::mem::take(&mut s.chunks));
    (s.used, s.decided, s.timed) = (0, false, false);
    s.named.clear();
    drop(s);
    if chunks.is_empty() {
        return;
    }
    let _ = with_pool(|pool| {
        // SAFETY: every slot read is inside the mapping; the card has run the
        // resolve if the list was submitted (it is being reset).
        let at = |slot: u32| unsafe { (pool.data as *const u64).add(slot as usize).read_volatile() };
        let ticks: Vec<u64> = marks.iter().map(|&(slot, _, _)| at(slot)).collect();
        pool.free.extend(chunks.iter().copied());
        let limit = pool.ticks_per_s;
        let mut sums = SUMS.lock().unwrap_or_else(|e| e.into_inner());
        let sums = sums.get_or_insert_with(Default::default);
        let mut first = None;
        for (i, pair) in marks.windows(2).enumerate() {
            let ((_, kind, key), (start, end)) = (pair[0], (ticks[i], ticks[i + 1]));
            // Never run (zeros), out of order, or longer than a second: left out.
            if kind == END || start == 0 || end < start || end - start > limit {
                continue;
            }
            first.get_or_insert(start);
            let t = end - start;
            let k = &mut sums.kinds[kind as usize];
            *k = (k.0 + t, k.1 + 1);
            if key != 0 {
                let e = sums.by_key.entry(key).or_insert((0, 0, kind));
                *e = (e.0 + t, e.1 + 1, e.2);
            }
        }
        if let (Some(first), Some(&end)) = (first, ticks.last())
            && end > first
            && marks.last().is_some_and(|m| m.1 == END)
        {
            sums.lists = (sums.lists.0 + (end - first), sums.lists.1 + 1);
        }
    });
}

/// Our own lists' chunk each (one chunk a list, used again by every
/// recording of it), the kind of its recording now, and whether that
/// recording was ended, by the list.
static OWN: Mutex<Option<HashMap<usize, (u32, u8, bool)>>> = Mutex::new(None);

/// A list of our own of `kind` was reset: the stamps of its last recording
/// (which has run: the list is reset only then) go to the sums, and a stamp
/// goes in front of what it records now. Copy lists are not timed.
pub(crate) fn own_begin(list: &ID3D12GraphicsCommandList, kind: u8) {
    if !on() {
        return;
    }
    // SAFETY: a plain query of an open list.
    let type_ = unsafe { list.GetType() };
    // (Only lists of the drawing queue, whose tick frequency the line uses.)
    if type_ != D3D12_COMMAND_LIST_TYPE_DIRECT {
        return;
    }
    use windows::core::Interface;
    let key = list.as_raw() as usize;
    let mut own = OWN.lock().unwrap_or_else(|e| e.into_inner());
    let own = own.get_or_insert_with(Default::default);
    let chunk = match own.get(&key) {
        Some(&(chunk, last, ended)) => {
            if ended {
                let _ = with_pool(|pool| {
                    // SAFETY: inside the mapping; the last recording has run.
                    let at = |slot: u32| unsafe { (pool.data as *const u64).add(slot as usize).read_volatile() };
                    let (start, end) = (at(chunk * CHUNK), at(chunk * CHUNK + 1));
                    if start != 0 && end >= start && end - start <= pool.ticks_per_s {
                        let mut sums = SUMS.lock().unwrap_or_else(|e| e.into_inner());
                        let k = &mut sums.get_or_insert_with(Default::default).kinds[last as usize];
                        *k = (k.0 + (end - start), k.1 + 1);
                    }
                    // SAFETY: as above; no recording of this list holds them now.
                    unsafe { std::ptr::write_bytes((pool.data as *mut u64).add((chunk * CHUNK) as usize), 0, 2) };
                });
            }
            chunk
        }
        None => match with_pool(|pool| {
            let chunk = pool.free.pop()?;
            // SAFETY: inside the mapping, a chunk no list holds.
            unsafe { std::ptr::write_bytes((pool.data as *mut u64).add((chunk * CHUNK) as usize), 0, 2) };
            Some(chunk)
        })
        .flatten()
        {
            Some(chunk) => chunk,
            None => {
                DROPPED.fetch_add(1, Relaxed);
                return;
            }
        },
    };
    own.insert(key, (chunk, kind, false));
    if let Some(heap) = with_pool(|pool| pool.heap.clone()) {
        // SAFETY: an open list, our heap, this list's own chunk.
        unsafe { list.EndQuery(&heap, D3D12_QUERY_TYPE_TIMESTAMP, chunk * CHUNK) };
    }
}

/// A list of our own begun with [`own_begin`] is about to be closed: its end
/// stamp, and both resolved.
pub(crate) fn own_end(list: &ID3D12GraphicsCommandList) {
    if !on() {
        return;
    }
    use windows::core::Interface;
    let key = list.as_raw() as usize;
    let chunk = {
        let mut own = OWN.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = own.as_mut().and_then(|own| own.get_mut(&key)) else {
            return;
        };
        entry.2 = true;
        entry.0
    };
    let Some((heap, back)) = with_pool(|pool| (pool.heap.clone(), pool.back.clone())) else {
        return;
    };
    // SAFETY: an open list, our heap and read-back buffer, this list's chunk.
    unsafe {
        list.EndQuery(&heap, D3D12_QUERY_TYPE_TIMESTAMP, chunk * CHUNK + 1);
        list.ResolveQueryData(&heap, D3D12_QUERY_TYPE_TIMESTAMP, chunk * CHUNK, 2, &back, 8 * u64::from(chunk * CHUNK));
    }
}

/// A frame was presented (for the per-frame figures of the line).
pub(crate) fn presented() {
    if on() {
        FRAMES.fetch_add(1, Relaxed);
    }
}

/// Every 5 s, with the frame-time line: the card's time per frame by kind
/// and the passes that took it longest, then the memory by holder.
pub(crate) fn line() {
    if !on() {
        return;
    }
    memory_line();
    let frames = FRAMES.swap(0, Relaxed);
    let Some(ticks_per_ms) = with_pool(|pool| pool.ticks_per_s as f64 / 1000.0) else {
        return;
    };
    let sums = SUMS.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default();
    let dropped = DROPPED.swap(0, Relaxed);
    // Frames timed: one recording in `every` frames is (title lists). Our own
    // lists are stamped at every recording ([`own_begin`]), so theirs are
    // over all the frames: with VICTORY_PROFILE_EVERY=8 they read eight
    // times too long before (the w5 street drive's "37 ms ours" was 4.7).
    let timed = (frames as f64 / every() as f64).max(1.0);
    let all_frames = (frames as f64).max(1.0);
    let is_own = |i: usize| [OWN_SEND, OWN_COMPARE, OWN_FETCH].iter().any(|&k| k as usize == i);
    let ms = |t: u64| t as f64 / ticks_per_ms / timed;
    let ms_own = |t: u64| t as f64 / ticks_per_ms / all_frames;
    let ms_of = |i: usize, t: u64| if is_own(i) { ms_own(t) } else { ms(t) };
    let per_frame_of = |i: usize, n: u64| n as f64 / if is_own(i) { all_frames } else { timed };
    let all: u64 = sums.kinds.iter().map(|k| k.0).sum();
    // Ours inside the title's lists, and in lists of our own.
    let ours_in: u64 = [CLAMPS, PLACED, STEPS].iter().map(|&k| sums.kinds[k as usize].0).sum();
    let own: u64 = [OWN_SEND, OWN_COMPARE, OWN_FETCH].iter().map(|&k| sums.kinds[k as usize].0).sum();
    let mut order: Vec<usize> = (1..KINDS).filter(|&i| sums.kinds[i].1 > 0).collect();
    order.sort_by(|&a, &b| ms_of(b, sums.kinds[b].0).total_cmp(&ms_of(a, sums.kinds[a].0)));
    let kinds: Vec<String> = order
        .iter()
        .map(|&i| format!("{} {:.2} ms ({:.0})", NAMES[i], ms_of(i, sums.kinds[i].0), per_frame_of(i, sums.kinds[i].1)))
        .collect();
    tracing::info!(
        "card profile (VICTORY_PROFILE) per frame over {frames} frames ({timed:.0} timed): {:.2} ms in the stretches of {:.0} \
         title lists ({:.2} ms from their first stamp to their end), {:.2} ms of it ours; {:.2} ms in our own lists; {:.0} \
         stamps left out; by kind: {}",
        ms(all - own),
        sums.lists.1 as f64 / timed,
        ms(sums.lists.0),
        ms(ours_in),
        ms_own(own),
        dropped as f64 / timed,
        kinds.join(", ")
    );
    // By shader set, not pipeline object: one program set in several
    // pipelines (other states) is one entry.
    let names = NAMES_SEEN.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default();
    let mut by_name: HashMap<String, (u64, u64, u8)> = HashMap::new();
    for (key, (t, n, kind)) in sums.by_key {
        let name = names.get(&key).cloned().unwrap_or_else(|| format!("{key:#x}"));
        let e = by_name.entry(name).or_insert((0, 0, kind));
        *e = (e.0 + t, e.1 + n, e.2);
    }
    let mut top: Vec<(String, (u64, u64, u8))> = by_name.into_iter().collect();
    top.sort_unstable_by_key(|(_, (t, _, _))| std::cmp::Reverse(*t));
    let shown: Vec<String> = top
        .iter()
        .take(16)
        .map(|(name, (t, n, kind))| {
            let name: String = name.chars().filter(|&c| c != '|').take(160).collect();
            format!("{:.2} ms x{:.0} {} {name}", ms(*t), *n as f64 / timed, NAMES[*kind as usize])
        })
        .collect();
    tracing::info!(
        "card profile (VICTORY_PROFILE), the passes that took the card longest per frame ({} shader sets): {}",
        top.len(),
        shown.join(" | ")
    );
}

/// The card's memory by holder (every 5 s with the profile on).
fn memory_line() {
    let Some(host) = host() else {
        return;
    };
    let Some([own, shared]) = host.video_memory_groups() else {
        return;
    };
    let mb = |b: u64| b >> 20;
    let textures = [0, 1].map(|i| crate::resource::HOST_TEXTURES[i].load(Relaxed));
    let fills = crate::resource::KINDS[1].load(Relaxed);
    let tiles = crate::tiles::STATS[3].load(Relaxed);
    let [copies, twins, windows, mapped] = crate::shadow::card_parts();
    let room = crate::pool::texture_room();
    let [blocks, staging] = crate::pool::blocks_bytes();
    let profile = if POOL.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(Option::is_some) {
        16 * u64::from(CHUNK * CHUNKS)
    } else {
        0
    };
    let ours = textures[1] + tiles + copies + twins + windows + mapped + room + profile;
    tracing::info!(
        "card memory by holder (VICTORY_PROFILE): the card's {} MB in use of a budget of {} MB; ours {} MB: host textures {} \
         ({} MB; the title fills {} MB, targets and twins {} MB), tile heaps {} MB, copies of title memory {} MB (their hashes \
         {} MB), windows {} MB, windows the CPU maps {} MB, free in texture blocks {} MB (blocks {} MB), the profile {} MB; \
         not counted by us (driver, DLSS and frame generation, pipelines, swap chain, our small buffers) {} MB; the PC's memory \
         shared with the card {} MB in use (staging blocks {} MB)",
        mb(own[1]),
        mb(own[0]),
        mb(ours),
        textures[0],
        mb(textures[1]),
        mb(fills),
        mb(textures[1].saturating_sub(fills)),
        mb(tiles),
        mb(copies),
        mb(twins),
        mb(windows),
        mb(mapped),
        mb(room),
        mb(blocks),
        mb(profile),
        mb(own[1].saturating_sub(ours)),
        mb(shared[1]),
        mb(staging)
    );
}

#[cfg(test)]
mod tests {
    #[test]
    fn names_cover_every_kind() {
        assert_eq!(super::NAMES.len(), super::KINDS);
        assert_eq!(super::HW_RT_BUILDS as usize, super::KINDS - 1);
    }
}
