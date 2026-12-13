//! Command allocators and command lists.
//!
//! The title's inlined code writes packets into a list only while its put
//! pointer is below a limit, and calls the list's method otherwise. Our
//! lists keep the pointer and every limit at zero, so every command reaches
//! the table as a call.
//!
//! Each list records onto a host command list as its methods are called
//! (decision 0007); draw state lives in `crate::draw`. Methods not
//! written yet log once with their caller, so a run lists what to do next.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::mem::offset_of;

use crate::object::{
    self, ALLOCATOR, E_INVALIDARG, HRESULT, Iid, LIST, Object, S_OK, Table, This, guid,
};
use crate::queue::Written;
use crate::resource::PAGEABLE_IIDS;

#[cfg(windows)]
pub(crate) mod thin;

const ALLOCATOR_IIDS: [Iid; 4] = [
    guid(
        0x6102dee4,
        0xaf59,
        0x4b09,
        [0xb9, 0x99, 0xb4, 0x4d, 0x73, 0xf0, 0x9b, 0x24],
    ),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

/// The list interfaces up to `ID3D12GraphicsCommandList6` (the table has
/// all their slots): those whose ids are the same as on PC, the console's
/// own List5 and List6 (the title asks for List6), then the
/// device child's.
const LIST_IIDS: [Iid; 10] = [
    guid(
        0x7116d91c,
        0xe7e4,
        0x47ce,
        [0xb8, 0xc6, 0xec, 0x81, 0x68, 0xf4, 0x37, 0xe5],
    ),
    guid(
        0x5b160d0f,
        0xac1b,
        0x4185,
        [0x8b, 0xa8, 0xb3, 0xae, 0x42, 0xa5, 0xa4, 0x55],
    ),
    guid(
        0x553103fb,
        0x1fe7,
        0x4557,
        [0xbb, 0x38, 0x94, 0x6d, 0x7d, 0x0e, 0x7c, 0xa7],
    ),
    guid(
        0x38c3e585,
        0xff17,
        0x412c,
        [0x91, 0x50, 0x4f, 0xc6, 0xf9, 0xd7, 0x2a, 0x28],
    ),
    guid(
        0x6fda83a7,
        0xb84c,
        0x4e38,
        [0x9a, 0xc8, 0xc7, 0xbd, 0x22, 0x01, 0x6b, 0x3d],
    ),
    guid(
        0x8754318e,
        0xd3a9,
        0x4541,
        [0x98, 0xcf, 0x64, 0x5b, 0x50, 0xdc, 0x48, 0x74],
    ),
    guid(
        0x55050859,
        0x4024,
        0x474c,
        [0x98, 0xcf, 0x64, 0x5b, 0x51, 0xdc, 0x48, 0x74],
    ),
    guid(
        0xc3827890,
        0x4024,
        0x474c,
        [0x98, 0xcf, 0x64, 0x5b, 0x51, 0xdc, 0x48, 0x74],
    ),
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

#[repr(C)]
struct Allocator {
    object: Object,
    kind: u32,
}

/// The layout the title's inlined code reads.
#[repr(C)]
struct List {
    object: Object,
    kind: u32,
    /// The put pointer, then the plain, draw, API and unbiased API limits:
    /// all zero, so every inline check fails.
    put: [u64; 5],
    reserved: [u32; 64],
    /// State the inline code keeps for building packets; unused by us.
    graphics_root_headers: [u32; 128],
    compute_root_headers: [u32; 128],
    pipeline_shadow: [u32; 8],
    /// Newer titles' lists are larger: the title's state flush
    /// (title+0x32786) copies a pipeline's 32 bytes to +0x544..+0x564 and
    /// tests +0x548, so its layout runs past 0x560. Its size is unknown;
    /// this keeps our fields clear of whatever the title writes there.
    newer: [u32; 256],
    /// Ours, after the console layout: memory handed out by
    /// [`allocate_upload`], kept until the list is reset; whether the list is
    /// closed; the host list the calls record into (decision 0007), and the
    /// draw state the title set.
    uploads: std::sync::Mutex<Vec<Upload>>,
    closed: std::sync::atomic::AtomicBool,
    #[cfg(windows)]
    host: Option<crate::host::HostList>,
    #[cfg(windows)]
    state: std::sync::Mutex<crate::draw::State>,
    /// The parts of the recording before `host`, in order, each closed: the
    /// list is cut at its waits for memory values ([`cut`]).
    #[cfg(windows)]
    earlier: Vec<Part>,
    /// The waits recorded before the first work of `host`: the queue stands
    /// at them before it runs `host`.
    #[cfg(windows)]
    gate: Vec<ValueWait>,
    /// With `VICTORY_THIN=1`, of a list the title has: what it wrote down
    /// ([`thin`]; then there is no `host`).
    #[cfg(windows)]
    thin: thin::Front,
}

/// One part of a title list cut at its waits: the waits the queue stands
/// at, then the host list that runs once they are met.
#[cfg(windows)]
struct Part {
    waits: Vec<ValueWait>,
    host: crate::host::HostList,
}
const _: () = assert!(offset_of!(List, put) == 0x18);
const _: () = assert!(offset_of!(List, pipeline_shadow) + 32 == 0x560);

/// Runs `f` with the host list and draw state of a title list, if there
/// is a host GPU: counted as a title call ([`crate::host::HostList::title_call`]).
#[cfg(windows)]
fn with_state(this: This, f: impl FnOnce(&crate::host::HostList, &mut crate::draw::State)) {
    with_state_on(host_list(this), this, f);
}

/// As [`with_state`], for a call that only changes what the next draw or
/// dispatch binds, which records nothing until then: not counted as a title
/// call ([`crate::host::HostList::title_call`]); an indirect execution held
/// back may still be joined if the binding stays as it was
/// ([`crate::indirect::merge`]).
#[cfg(windows)]
fn with_binding(this: This, f: impl FnOnce(&mut crate::draw::State)) {
    with_state_on(host_list_held(this), this, |_, s| f(s));
}

/// As [`with_state`], with `list`, the host list of `this` as it was taken.
#[cfg(windows)]
fn with_state_on(
    list: Option<&crate::host::HostList>,
    this: This,
    f: impl FnOnce(&crate::host::HostList, &mut crate::draw::State),
) {
    let Some(list) = list else { return };
    #[cfg(feature = "diagnostics")]
    let started = std::time::Instant::now();
    // SAFETY: the title passes one of our lists.
    let state = unsafe { &(*this.cast::<List>()).state };
    f(list, &mut state.lock().unwrap_or_else(|e| e.into_inner()));
    #[cfg(feature = "diagnostics")]
    crate::copystat::recorded(started);
}

/// The submission of `lists` has run: each gives its descriptor tables'
/// slots back ([`crate::draw::State::tables_done`]). A list cut at waits
/// keeps them: its state goes with its last part.
#[cfg(windows)]
pub(crate) fn tables_done(lists: &[This]) {
    for &this in lists {
        if this.is_null() {
            continue;
        }
        // SAFETY: the title passes our lists.
        let list = unsafe { &*this.cast::<List>() };
        if list.earlier.is_empty() {
            list.state.lock().unwrap_or_else(|e| e.into_inner()).tables_done();
        }
    }
}

/// The host list behind a title list, if there is a host GPU, for a call
/// that records into it: counted as a title call, which records an indirect
/// execution held back first ([`crate::host::HostList::title_call`]).
#[cfg(windows)]
pub(crate) fn host_list<'a>(this: This) -> Option<&'a crate::host::HostList> {
    let list = host_list_held(this)?;
    list.title_call();
    Some(list)
}

/// As [`host_list`], not counted as a title call and recording nothing:
/// for an indirect execution, which may join the one held back
/// ([`crate::indirect::merge`]), and for calls that only change the binding
/// ([`with_binding`]).
#[cfg(windows)]
fn host_list_held<'a>(this: This) -> Option<&'a crate::host::HostList> {
    if this.is_null() {
        return None;
    }
    // SAFETY: the title passes one of our lists.
    unsafe { (*this.cast::<List>()).host.as_ref() }
}

/// Host work recorded into a title list by a host library (DLSS upscaling,
/// `crate::streamline`): runs with the host list as it stands at that point
/// there and says whether it recorded into it; if it did, what the title set
/// is set again before the title's next draw or dispatch.
#[cfg(windows)]
pub(crate) type External = Box<dyn FnOnce(&crate::host::HostList) -> bool + Send>;

/// Runs `work` at this place of title list `this`: now, or, with
/// `VICTORY_THIN=1`, when the list's calls are translated (in their order).
/// False if the list records nowhere.
#[cfg(windows)]
pub(crate) fn external(this: This, work: External) -> bool {
    if this.is_null() {
        return false;
    }
    let work = match thin::put_external(this, work) {
        Ok(()) => return true,
        Err(work) => work,
    };
    if host_list(this).is_none() {
        return false;
    }
    run_external(this, work);
    true
}

/// [`external`]'s work on the list that records `this`'s calls.
#[cfg(windows)]
fn run_external(this: This, work: External) {
    with_state(this, |host, state| {
        if work(host) {
            state.replay(host);
        }
    });
}

/// The host side of a submitted list, taken from it: a queue that waits
/// for a fence runs it later, and the title may reset the list meanwhile.
/// With it go the upload memory and the dynamic descriptor slots its
/// commands name, kept until it has run.
#[cfg(windows)]
pub(crate) struct Detached {
    host: crate::host::HostList,
    _uploads: Vec<Upload>,
    _state: crate::draw::State,
}

#[cfg(windows)]
impl Detached {
    pub(crate) fn host(&self) -> &crate::host::HostList {
        &self.host
    }

    /// Releases this list's dynamic descriptor slots once its GPU submission
    /// has completed, without waiting for the full `bury_lag` allocator delay.
    pub(crate) fn release_tables(&mut self) {
        self._state.tables_done();
    }
}

/// A host list that has run and waits to be used again, and the bytes of
/// upload memory it keeps.
#[cfg(windows)]
struct Idle(crate::host::HostList, u64);

// SAFETY: D3D12 objects are free-threaded, and an idle list is touched by
// nobody until it is taken out again.
#[cfg(windows)]
unsafe impl Send for Idle {}

/// Host lists that have run, reset and ready to record: the host side of
/// a list a queue held, or of a part of a list cut at a wait, is taken
/// from the title's list at its submission, and the title's list needs
/// another. Each was made new and thrown away after its run: a hundred a
/// frame in gameplay, each two command allocators and two lists, and for
/// four in ten a budget and an argument buffer (run 61: "104 host lists
/// made 21.2 ms" a frame, and the graphics kernel's time to free them).
#[cfg(windows)]
static IDLE: std::sync::Mutex<Pool> = std::sync::Mutex::new(Pool {
    lists: Vec::new(),
    bytes: 0,
    low: 0,
    since_ms: 0,
});

/// The idle host lists, the upload memory they keep between them, and the
/// fewest there were since `since_ms`: as many as none took in that time,
/// which [`recycle`] may let go.
#[cfg(windows)]
struct Pool {
    lists: Vec<Idle>,
    bytes: u64,
    low: usize,
    since_ms: u64,
}

/// The most host lists kept idle (128 were too few: flights land several at
/// a time, so lists were thrown away and others made in the same frame, with
/// their preludes and buffers, 12 % of the submitting thread in the opening,
/// profile cpu-1). `VICTORY_LIST_IDLE_MOST=N`: N instead of 512, from 16 to
/// 4096.
#[cfg(windows)]
fn idle_most() -> usize {
    static MOST: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *MOST.get_or_init(|| {
        let set = std::env::var("VICTORY_LIST_IDLE_MOST")
            .ok()
            .and_then(|v| v.trim().parse().ok());
        set.map_or(512, |n: usize| n.clamp(16, 4096))
    })
}

/// The most upload memory idle host lists may keep between them (a list
/// keeps scratch chunks over a reset only while lists do not share them,
/// `VICTORY_SCRATCH_POOL=0`).
#[cfg(windows)]
const IDLE_BYTES: u64 = 256 << 20;

/// How long idle host lists none took may stay before some are let go, in
/// milliseconds (0, by default: they stay, as before;
/// `VICTORY_LIST_IDLE_TRIM_S=N`, N seconds, 10 to try). A D3D12 allocator
/// keeps its memory over a reset, so an idle list keeps the most its
/// commands ever took.
#[cfg(windows)]
fn trim_ms() -> u64 {
    static MS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MS.get_or_init(|| {
        let set = std::env::var("VICTORY_LIST_IDLE_TRIM_S")
            .ok()
            .and_then(|v| v.trim().parse().ok());
        set.map_or(0, |s: u64| s.saturating_mul(1000))
    })
}

/// Idle host lists a trim always leaves.
#[cfg(any(windows, test))]
const TRIM_FLOOR: usize = 16;
/// The most idle host lists one trim lets go.
#[cfg(any(windows, test))]
const TRIM_PER_TICK: usize = 32;

/// How many idle host lists a trim lets go when `low` of them were never
/// taken in its window: those above `floor`, `per_tick` at most.
#[cfg(any(windows, test))]
fn trim_count(low: usize, floor: usize, per_tick: usize) -> usize {
    low.saturating_sub(floor).min(per_tick)
}

/// Whether host lists that have run are used again (on by default;
/// `VICTORY_LIST_POOL=0`: each is made new and thrown away, as before).
#[cfg(windows)]
fn pools() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LIST_POOL").is_none_or(|v| v != "0"))
}

/// Whether cleared draw states are kept for reuse (on by default;
/// `VICTORY_STATE_POOL=0`: each is made new and dropped, as before). The same
/// switch batches the `IDLE` locks in [`recycle`].
#[cfg(windows)]
fn state_pool() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| state_pool_set(std::env::var_os("VICTORY_STATE_POOL")))
}

/// The `VICTORY_STATE_POOL` decision: unset, or anything but `0`, keeps
/// cleared draw states for reuse.
#[cfg(any(windows, test))]
fn state_pool_set(set: Option<std::ffi::OsString>) -> bool {
    set.is_none_or(|v| v != "0")
}

/// Draw states of lists that have run, cleared
/// ([`crate::draw::State::recycle_clear`]), for the state a submission leaves
/// a title's list ([`detach`], [`detach_parts`]): a state taken new there grew
/// its vectors and maps again in every recording. At most [`idle_most`] of
/// them, as the idle host lists.
#[cfg(windows)]
static SPARE_STATES: std::sync::Mutex<Vec<crate::draw::State>> = std::sync::Mutex::new(Vec::new());

/// A cleared draw state ([`SPARE_STATES`]), or a new one. With
/// `VICTORY_STATE_POOL=0` always a new one, as before.
#[cfg(windows)]
fn spare_state() -> crate::draw::State {
    if !state_pool() {
        return crate::draw::State::default();
    }
    SPARE_STATES.lock().unwrap_or_else(|e| e.into_inner()).pop().unwrap_or_default()
}

/// Pushes cleared states into the spare pool up to `most`; the rest are
/// dropped (a cleared state holds nothing left to release). Done under the
/// caller's one `SPARE_STATES` lock.
#[cfg(any(windows, test))]
fn spare_push(spare: &mut Vec<crate::draw::State>, states: Vec<crate::draw::State>, most: usize) {
    for state in states {
        if spare.len() >= most {
            break;
        }
        spare.push(state);
    }
}

/// Pushes a batch of idle items into a pool under one lock, keeping the count
/// cap `most` and the byte budget `budget` the per-element path kept: an item
/// that does not fit is dropped. `total` is the pool's running byte total.
#[cfg(any(windows, test))]
fn batch_push<T>(
    pool: &mut Vec<T>,
    total: &mut u64,
    batch: Vec<T>,
    bytes_of: impl Fn(&T) -> u64,
    most: usize,
    budget: u64,
) {
    for item in batch {
        let bytes = bytes_of(&item);
        if pool.len() < most && total.saturating_add(bytes) <= budget {
            *total += bytes;
            pool.push(item);
        }
    }
}

/// A host list open for recording: one that has run, as a title's list is
/// after its reset, or a new one.
#[cfg(windows)]
fn fresh_list() -> Option<crate::host::HostList> {
    let idle = {
        let mut idle = IDLE.lock().unwrap_or_else(|e| e.into_inner());
        let taken = idle.lists.pop();
        if let Some(Idle(_, bytes)) = &taken {
            idle.bytes -= bytes;
        }
        idle.low = idle.low.min(idle.lists.len());
        taken
    };
    match idle {
        Some(Idle(list, _)) => Some(list),
        None => crate::host::host().and_then(|h| h.new_list().ok()),
    }
}

/// The host sides of lists whose submission has run (submissions are
/// waited for; `ran` names the ones it ran, by their place in `lists`):
/// what they held is let go, as before, and the host lists are reset and
/// kept for [`fresh_list`].
#[cfg(windows)]
pub(crate) fn recycle(lists: Vec<Detached>, ran: &[usize]) {
    if !pools() {
        return;
    }
    let most = idle_most();
    if state_pool() {
        // Cleared states and idle hosts are collected, then pushed under one
        // lock each (`SPARE_STATES`, `IDLE`) instead of two `IDLE` locks per
        // element. The count cap is projected from one snapshot so a full pool
        // still skips the reset, as the per-element path did.
        let mut states = Vec::with_capacity(lists.len());
        let mut to_idle: Vec<Idle> = Vec::with_capacity(lists.len());
        let mut projected = IDLE.lock().unwrap_or_else(|e| e.into_inner()).lists.len();
        for (i, Detached { host, _uploads, _state }) in lists.into_iter().enumerate() {
            // The descriptor slots its commands named were given back at
            // `release_tables`; clear the rest, keeping capacity, and keep it
            // for the next recording instead of dropping it.
            let mut state = _state;
            state.recycle_clear();
            states.push(state);
            drop(_uploads);
            if !ran.contains(&i) || projected >= most {
                continue;
            }
            // As the title's reset does: what the list kept for its commands
            // goes, its allocators stay, and its prelude returns to the pool.
            host.give_prelude();
            host.reset();
            let bytes = host.scratch_kept();
            to_idle.push(Idle(host, bytes));
            projected += 1;
        }
        if !states.is_empty() {
            let mut spare = SPARE_STATES.lock().unwrap_or_else(|e| e.into_inner());
            spare_push(&mut spare, states, most);
        }
        if !to_idle.is_empty() {
            let mut idle = IDLE.lock().unwrap_or_else(|e| e.into_inner());
            let pool = &mut *idle;
            batch_push(&mut pool.lists, &mut pool.bytes, to_idle, |Idle(_, b)| *b, most, IDLE_BYTES);
        }
    } else {
        for (i, Detached { host, _uploads, _state }) in lists.into_iter().enumerate() {
            // The descriptor slots and the upload memory its commands named.
            drop(_state);
            drop(_uploads);
            if !ran.contains(&i) || IDLE.lock().unwrap_or_else(|e| e.into_inner()).lists.len() >= most {
                continue;
            }
            // As the title's reset does: what the list kept for its commands
            // goes, its allocators stay, and its prelude returns to the pool.
            host.give_prelude();
            host.reset();
            let bytes = host.scratch_kept();
            let mut idle = IDLE.lock().unwrap_or_else(|e| e.into_inner());
            if idle.lists.len() < most && idle.bytes + bytes <= IDLE_BYTES {
                idle.lists.push(Idle(host, bytes));
                idle.bytes += bytes;
            }
        }
    }
    let window = trim_ms();
    if window == 0 {
        return;
    }
    // What none took in the window goes, the longest idle first (the bottom
    // of the stack), dropped out of the lock as a full pool drops a list.
    let gone: Vec<Idle> = {
        let mut idle = IDLE.lock().unwrap_or_else(|e| e.into_inner());
        let now = crate::host::now_ms();
        if now.saturating_sub(idle.since_ms) < window {
            return;
        }
        let n = trim_count(idle.low, TRIM_FLOOR, TRIM_PER_TICK);
        let gone: Vec<Idle> = idle.lists.drain(..n).collect();
        idle.bytes -= gone.iter().map(|Idle(_, b)| b).sum::<u64>();
        idle.low = idle.lists.len();
        idle.since_ms = now;
        gone
    };
    drop(gone);
}

/// A wait for a memory value recorded into list `this`, with waits cut
/// into lists (`crate::queue::cuts`). On the console the queue runs the
/// list up to the wait, stands there until the value is in memory, and
/// runs on; the list's bottom-of-pipe writes before the wait are done by
/// then, and other queues may be waiting for exactly those. So the
/// recording is cut here: the host list so far is closed and kept as a
/// part of its own ([`Part`]), the title's calls record into a new host
/// list from here on, and the wait stands before that one. A submission
/// then gives the queue the parts in order ([`detach_parts`]).
///
/// A wait before any work (the first call after a reset, or a wait right
/// after another) cuts nothing: it joins the waits before the current
/// host list.
/// shortcut: a bottom-of-pipe write is done when its part has run, not at
/// its place in the part: a queue waiting for it starts later than on the
/// console, never earlier, and nothing can wait for itself that way (a
/// part has no wait after its first work).
#[cfg(windows)]
fn cut(this: This, wait: ValueWait) {
    if this.is_null() {
        return;
    }
    // SAFETY: the title passes one of our lists; a list is recorded by one
    // thread at a time and is not submitted while it records.
    let list = unsafe { &mut *this.cast_mut().cast::<List>() };
    let Some(current) = list.host.as_ref() else {
        return;
    };
    if current.untouched() {
        list.gate.push(wait);
        return;
    }
    let Some(fresh) = fresh_list() else {
        // shortcut: without a new host list the wait stands before the part
        // it was recorded in.
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!("no host list for the part after a wait: the wait moves to the part's start"));
        list.gate.push(wait);
        return;
    };
    current.close();
    static CUTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if CUTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 4 {
        tracing::info!(parts = list.earlier.len() + 2, "a list is cut at a wait for a memory value");
    }
    if let Some(done) = list.host.replace(fresh) {
        let waits = std::mem::replace(&mut list.gate, vec![wait]);
        list.earlier.push(Part { waits, host: done });
    }
    // What the title set so far, on the new host list.
    if let Some(host) = list.host.as_ref() {
        list.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replay(host);
    }
}

/// Whether list `this` recorded a wait for a memory value (with waits cut
/// into lists).
#[cfg(windows)]
pub(crate) fn cut_list(this: This) -> bool {
    if this.is_null() {
        return false;
    }
    // SAFETY: one of our lists, closed and submitted: nothing records
    // into it.
    let list = unsafe { &*this.cast::<List>() };
    !list.earlier.is_empty() || !list.gate.is_empty()
}

/// What a queue is given for submitted lists that were cut at their waits:
/// the waits it stands at, the host lists it runs once they are met, and
/// the order those run in.
#[cfg(windows)]
pub(crate) type Parts = Vec<(Vec<ValueWait>, Vec<Detached>, Vec<usize>)>;

/// Takes the host sides of the submitted `lists`, part by part ([`cut`]),
/// and leaves each list a new, closed host list for its next reset, as
/// [`detach`] does. What comes back is in the order the queue runs it: a
/// new entry starts at every part that has waits; host lists without
/// waits join the entry before them. The list's upload memory and draw
/// state (its dynamic descriptor slots) go with its last part, which runs
/// last.
/// shortcut: a list the submission names a second time runs again only if
/// it has one part and that part is in the entry being filled; otherwise
/// the second naming is dropped (logged once).
#[cfg(windows)]
pub(crate) fn detach_parts(lists: &[This]) -> Parts {
    let mut parts: Parts = vec![(Vec::new(), Vec::new(), Vec::new())];
    // The lists taken: where its one host list is (entry, place), or none
    // for a list of several parts.
    let mut seen: Vec<(This, Option<(usize, usize)>)> = Vec::new();
    for &this in lists {
        if this.is_null() {
            continue;
        }
        if let Some(&(_, at)) = seen.iter().find(|(t, _)| *t == this) {
            match at {
                Some((entry, place)) if entry + 1 == parts.len() => parts[entry].2.push(place),
                _ => {
                    static ONCE: std::sync::Once = std::sync::Once::new();
                    ONCE.call_once(|| {
                        tracing::warn!("a list named twice by a submission that waits for memory values runs once")
                    });
                }
            }
            continue;
        }
        let Some(fresh) = fresh_list() else {
            continue;
        };
        // A new host list is open; leave it open for the title's next reset
        // (`VICTORY_FRESH_OPEN`) instead of closing and resetting it again.
        fresh.leave_open();
        // SAFETY: one of our lists, closed and submitted: nothing records
        // into it until the title resets it.
        let list = unsafe { &mut *this.cast_mut().cast::<List>() };
        let Some(host) = list.host.replace(fresh) else {
            continue;
        };
        host.close_if_left_open();
        let earlier = std::mem::take(&mut list.earlier);
        let gate = std::mem::take(&mut list.gate);
        let uploads = std::mem::take(&mut *list.uploads.lock().unwrap_or_else(|e| e.into_inner()));
        // The state left for the next recording comes from the spare pool
        // (`VICTORY_STATE_POOL`), keeping its capacity; a new one when empty
        // or with the pool off.
        let state = std::mem::replace(
            &mut *list.state.lock().unwrap_or_else(|e| e.into_inner()),
            spare_state(),
        );
        let single = earlier.is_empty() && gate.is_empty();
        let mut pieces: Vec<(Vec<ValueWait>, Detached)> = earlier
            .into_iter()
            .map(|part| {
                (
                    part.waits,
                    Detached {
                        host: part.host,
                        _uploads: Vec::new(),
                        _state: Default::default(),
                    },
                )
            })
            .collect();
        pieces.push((
            gate,
            Detached {
                host,
                _uploads: uploads,
                _state: state,
            },
        ));
        let mut last = None;
        for (waits, detached) in pieces {
            if !waits.is_empty() {
                parts.push((waits, Vec::new(), Vec::new()));
            }
            let entry = parts.len() - 1;
            let (_, taken, order) = &mut parts[entry];
            let place = taken.len();
            order.push(place);
            taken.push(detached);
            last = Some((entry, place));
        }
        seen.push((this, if single { last } else { None }));
    }
    // (The first entry is empty if the first list begins with a wait.)
    parts.retain(|(_, taken, _)| !taken.is_empty());
    parts
}

/// Takes the host sides of submitted lists (each once, however often the
/// submission names it) and leaves each list a new, closed host list for
/// its next reset: what was taken, and which of them run in what order.
#[cfg(windows)]
pub(crate) fn detach(lists: &[This]) -> (Vec<Detached>, Vec<usize>) {
    let mut taken: Vec<(This, Detached)> = Vec::new();
    let mut order = Vec::new();
    for &this in lists {
        if this.is_null() {
            continue;
        }
        if let Some(i) = taken.iter().position(|(t, _)| *t == this) {
            order.push(i);
            continue;
        }
        let Some(fresh) = fresh_list() else {
            continue;
        };
        // A new host list is open; leave it open for the title's next reset
        // (`VICTORY_FRESH_OPEN`) instead of closing and resetting it again.
        fresh.leave_open();
        let list = this.cast_mut().cast::<List>();
        // SAFETY: one of our lists, closed and submitted: nothing records
        // into it until the title resets it.
        let (host, uploads, state) = unsafe {
            let Some(host) = (*list).host.replace(fresh) else {
                continue;
            };
            host.close_if_left_open();
            let uploads =
                std::mem::take(&mut *(*list).uploads.lock().unwrap_or_else(|e| e.into_inner()));
            // The state left for the next recording comes from the spare pool
            // (`VICTORY_STATE_POOL`), keeping its capacity; a new one when
            // empty or with the pool off.
            let state = std::mem::replace(
                &mut *(*list).state.lock().unwrap_or_else(|e| e.into_inner()),
                spare_state(),
            );
            (host, uploads, state)
        };
        order.push(taken.len());
        taken.push((
            this,
            Detached {
                host,
                _uploads: uploads,
                _state: state,
            },
        ));
    }
    (taken.into_iter().map(|(_, d)| d).collect(), order)
}

pub(crate) extern "system" fn create_allocator(
    _: This,
    kind: u32,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    let allocator = Box::new(Allocator {
        object: Object::new(&ALLOCATOR_FUNCTIONS),
        kind,
    });
    object::hand_out(ALLOCATOR, allocator, iid, &ALLOCATOR_IIDS, out)
}

/// Lists start open, as in D3D12.
pub(crate) extern "system" fn create_list(
    _: This,
    _nodes: u32,
    kind: u32,
    allocator: This,
    pipeline: This,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    new_list(kind, allocator, pipeline, iid, out)
}

/// The console's list creation: type, flags, node mask and barrier batch
/// size in a description.
#[repr(C)]
#[derive(Debug)]
pub(crate) struct ListDesc {
    kind: u32,
    flags: u32,
    nodes: u32,
    barrier_batch: u32,
}

pub(crate) extern "system" fn create_list_x(
    _: This,
    desc: *const ListDesc,
    allocator: This,
    pipeline: This,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    tracing::debug!(?desc, "console command list");
    new_list(desc.kind, allocator, pipeline, iid, out)
}

/// `pipeline` is the list's initial pipeline (null: none), bound until the
/// title sets another, as after a reset.
fn new_list(
    kind: u32,
    allocator: This,
    pipeline: This,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    if allocator.is_null() {
        return E_INVALIDARG;
    }
    tracing::debug!(kind, "command list");
    #[cfg(windows)]
    if thin::on() {
        let mut list = boxed(kind, pipeline, true);
        list.thin.begin(kind, pipeline);
        return object::hand_out(LIST, list, iid, &LIST_IIDS, out);
    }
    object::hand_out(LIST, boxed(kind, pipeline, false), iid, &LIST_IIDS, out)
}

/// A list; with `thin` one whose calls are written down (it has no host list).
fn boxed(kind: u32, pipeline: This, thin: bool) -> Box<List> {
    #[cfg(not(windows))]
    let _ = thin;
    let list = Box::new(List {
        object: match (crate::device::newer(), thin) {
            (true, false) => Object::new(&NEWER_LIST_FUNCTIONS),
            (false, false) => Object::new(&LIST_FUNCTIONS),
            #[cfg(windows)]
            (true, true) => Object::new(&NEWER_THIN_FUNCTIONS),
            #[cfg(windows)]
            (false, true) => Object::new(&THIN_FUNCTIONS),
            #[cfg(not(windows))]
            _ => Object::new(&LIST_FUNCTIONS),
        },
        kind,
        put: [0; 5],
        reserved: [0; 64],
        graphics_root_headers: [0; 128],
        compute_root_headers: [0; 128],
        pipeline_shadow: [0; 8],
        newer: [0; 256],
        uploads: Default::default(),
        closed: std::sync::atomic::AtomicBool::new(false),
        #[cfg(windows)]
        host: crate::host::host().filter(|_| !thin).and_then(|h| match h.new_list() {
            Ok(list) => Some(list),
            Err(e) => {
                tracing::warn!(error = %e, "no host command list");
                None
            }
        }),
        #[cfg(windows)]
        state: {
            let mut state = crate::draw::State::default();
            state.set_pipeline(pipeline);
            std::sync::Mutex::new(state)
        },
        #[cfg(windows)]
        earlier: Vec::new(),
        #[cfg(windows)]
        gate: Vec::new(),
        #[cfg(windows)]
        thin: Default::default(),
    });
    #[cfg(not(windows))]
    let _ = pipeline;
    list
}

extern "system" fn allocator_query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    let found = object::is(iid, &ALLOCATOR_IIDS).then_some(this);
    object::answer(ALLOCATOR, iid, found, out)
}
extern "system" fn allocator_release(this: This) -> u32 {
    object::release_boxed::<Allocator>(this)
}
/// Nothing is recorded, so there is nothing to free.
extern "system" fn allocator_reset(_: This) -> HRESULT {
    S_OK
}

extern "system" fn list_query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    object::answer(LIST, iid, object::is(iid, &LIST_IIDS).then_some(this), out)
}
extern "system" fn list_release(this: This) -> u32 {
    object::release_boxed::<List>(this)
}
extern "system" fn list_type(this: This) -> u32 {
    // SAFETY: `this` is one of our lists.
    unsafe { (*this.cast::<List>()).kind }
}
extern "system" fn close(this: This) -> HRESULT {
    let _called = crate::timeline::span("the title's Close");
    #[cfg(windows)]
    with_state(this, |host, state| {
        state.trim_slab();
        host.close();
    });
    if !this.is_null() {
        // SAFETY: the title passes one of our lists.
        unsafe { &*this.cast::<List>() }
            .closed
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
    S_OK
}
extern "system" fn reset(this: This, allocator: This, pipeline: This) -> HRESULT {
    if allocator.is_null() {
        return E_INVALIDARG;
    }
    recording_priority();
    let _called = crate::timeline::span("the title's list Reset");
    // A wait recorded and never submitted goes with the recording.
    if VALUE_WAITS_NONEMPTY.load(std::sync::atomic::Ordering::Acquire) {
        let mut waits = VALUE_WAITS.lock().unwrap_or_else(|e| e.into_inner());
        waits.retain(|&(list, _)| list != this as usize);
        VALUE_WAITS_NONEMPTY.store(!waits.is_empty(), std::sync::atomic::Ordering::Release);
    }
    // Every submission of the list has run (submissions are waited for).
    // SAFETY: the title passes one of our lists.
    let uploads = unsafe { &(*this.cast::<List>()).uploads };
    uploads.lock().unwrap_or_else(|e| e.into_inner()).clear();
    // The parts of a recording that was cut and never submitted go with it
    // (a submission takes the parts it runs).
    #[cfg(windows)]
    {
        // SAFETY: the title passes one of our lists, and neither records
        // into it nor submits it during its reset.
        let list = unsafe { &mut *this.cast_mut().cast::<List>() };
        list.earlier.clear();
        list.gate.clear();
    }
    #[cfg(windows)]
    with_state(this, |host, state| {
        host.reset();
        if state_pool() {
            // Keep the containers' capacity for the next recording (the pooled
            // state a submission left here, `VICTORY_STATE_POOL`), then bind
            // the reset pipeline. `State::reset` would throw the capacity away.
            state.recycle_clear();
            state.set_pipeline(pipeline);
        } else {
            state.reset(pipeline);
        }
    });
    // SAFETY: the title passes one of our lists.
    unsafe { &*this.cast::<List>() }
        .closed
        .store(false, std::sync::atomic::Ordering::Relaxed);
    crate::pipeline::bound(pipeline);
    S_OK
}

/// `VICTORY_OPT_RECORD_PRIORITY` (opt-in; default `0`/off):
/// - `1` / `on`: raises `NORMAL`-or-below title recording threads to
///   `THREAD_PRIORITY_HIGHEST` on list `Reset` (never lowering threads already
///   `>= HIGHEST`).
/// - `ab`: toggles raised vs title-default every periodic FPS report line.
/// - `0` / `off` / unset: leaves thread priorities untouched.
///
/// Ported from `larp-main/crates/larp-gpu/src/{perf_flags.rs, list.rs}` (GPL-3.0-or-later).
#[cfg(windows)]
static RECORD_PRIORITY_MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();

#[cfg(any(windows, test))]
fn parse_record_priority_mode(value: Option<&std::ffi::OsStr>) -> u8 {
    let Some(raw) = value else {
        return 0;
    };
    let Some(s) = raw.to_str() else {
        tracing::warn!(value = ?raw, "VICTORY_OPT_RECORD_PRIORITY: non-UTF-8 value ignored (expected 0|off|1|on|ab)");
        return 0;
    };
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return 0;
    }
    if trimmed.eq_ignore_ascii_case("1") || trimmed.eq_ignore_ascii_case("on") {
        1
    } else if trimmed.eq_ignore_ascii_case("ab") {
        2
    } else if trimmed.eq_ignore_ascii_case("0") || trimmed.eq_ignore_ascii_case("off") {
        0
    } else {
        tracing::warn!(value = trimmed, "VICTORY_OPT_RECORD_PRIORITY: unrecognized value (expected 0|off|1|on|ab); leaving off");
        0
    }
}

fn opt_record_priority() -> u8 {
    #[cfg(windows)]
    {
        *RECORD_PRIORITY_MODE.get_or_init(|| {
            let mode = parse_record_priority_mode(std::env::var_os("VICTORY_OPT_RECORD_PRIORITY").as_deref());
            if mode != 0 {
                tracing::info!(mode, "perf: title recording threads at HIGHEST priority (VICTORY_OPT_RECORD_PRIORITY)");
            }
            mode
        })
    }
    #[cfg(not(windows))]
    {
        0
    }
}

fn record_priority_if_read() -> u8 {
    #[cfg(windows)]
    {
        RECORD_PRIORITY_MODE.get().copied().unwrap_or(0)
    }
    #[cfg(not(windows))]
    {
        0
    }
}

/// `VICTORY_OPT_RECORD_PRIORITY=ab`: whether recording threads run raised until
/// the next periodic FPS line.
static RECORD_PRIORITY_PHASE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

fn record_priority_wanted(mode: u8, phase: bool) -> bool {
    match mode {
        0 => false,
        1 => true,
        _ => phase,
    }
}

pub(super) fn recording_priority() {
    let mode = opt_record_priority();
    if mode == 0 {
        return;
    }
    #[cfg(windows)]
    if thin::is_translator() {
        return;
    }
    let want = record_priority_wanted(mode, RECORD_PRIORITY_PHASE.load(std::sync::atomic::Ordering::Relaxed));
    #[cfg(not(windows))]
    let _ = want;
    #[cfg(windows)]
    {
        use std::cell::Cell;
        use windows::Win32::System::Threading::{
            GetCurrentThread, GetCurrentThreadId, GetThreadPriority, SetThreadPriority, THREAD_PRIORITY,
            THREAD_PRIORITY_HIGHEST,
        };
        const UNSEEN: i32 = i32::MIN;
        const LEFT: i32 = i32::MAX;
        thread_local! {
            static RAISED_FROM: Cell<i32> = const { Cell::new(UNSEEN) };
            static NAMED: Cell<bool> = const { Cell::new(false) };
        }
        RAISED_FROM.with(|from| {
            let was = from.get();
            if was == LEFT || (!want && was == UNSEEN) {
                return;
            }
            // SAFETY: pseudo-handle of the current thread.
            unsafe {
                let thread = GetCurrentThread();
                if want && was == UNSEEN {
                    let now = GetThreadPriority(thread);
                    let raised = now < THREAD_PRIORITY_HIGHEST.0
                        && SetThreadPriority(thread, THREAD_PRIORITY_HIGHEST).is_ok();
                    from.set(if raised { now } else { LEFT });
                    if !NAMED.with(|n| n.replace(true)) {
                        tracing::info!(
                            thread = GetCurrentThreadId(),
                            priority = now,
                            "recording threads: a thread that records the title's lists {}",
                            if raised { "raised to HIGHEST" } else { "left as it is" },
                        );
                    }
                } else if !want && was != UNSEEN && SetThreadPriority(thread, THREAD_PRIORITY(was)).is_ok() {
                    from.set(UNSEEN);
                }
            }
        });
    }
}

/// Called from the periodic FPS report (`host.rs`): when
/// `VICTORY_OPT_RECORD_PRIORITY=ab` is active, logs which phase just ran and
/// toggles for the next window.
pub(crate) fn record_priority_line() {
    if record_priority_if_read() != 2 {
        return;
    }
    let was = RECORD_PRIORITY_PHASE.fetch_xor(true, std::sync::atomic::Ordering::Relaxed);
    tracing::info!(
        "recording threads (VICTORY_OPT_RECORD_PRIORITY=ab): {} over the frames of the line above, {} from now",
        if was { "raised" } else { "as the title made them" },
        if was { "as the title made them" } else { "raised" },
    );
}

/// `ClearState(pipeline)`: resets all recording state on `this` to initial
/// values and binds `pipeline` (no-op on closed or non-DIRECT/COMPUTE lists).
extern "system" fn clear_state(this: This, pipeline: This) {
    const DIRECT: u32 = 0;
    const COMPUTE: u32 = 2;
    if this.is_null() {
        return;
    }
    // SAFETY: the title passes one of our lists.
    let list = unsafe { &*this.cast::<List>() };
    if !matches!(list.kind, DIRECT | COMPUTE)
        || list.closed.load(std::sync::atomic::Ordering::Relaxed)
    {
        return;
    }
    #[cfg(windows)]
    with_state(this, |host, state| {
        host.clear_indirect();
        // SAFETY: the current host segment is open. Draws and dispatches
        // bind the translated pipeline on demand.
        unsafe { host.list.ClearState(None) };
        state.clear_state(pipeline);
    });
    crate::pipeline::bound(pipeline);
}

/// A resource barrier as titles pass it: type, flags, then a resource and
/// either a subresource and two states (transition) or a second resource
/// (aliasing). The same layout as the host's.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct Barrier {
    kind: u32,
    flags: u32,
    first: This,
    second: u64,
    last: u64,
}

/// The barrier on host resources, or `None` if it names a resource the host
/// GPU does not have (buffers so far).
#[cfg(windows)]
fn host_barrier(list: &crate::host::HostList, b: &Barrier) -> Option<Barrier> {
    use windows::core::Interface;
    let host = |r: This| crate::resource::host_resource(r).map(|h| h.as_raw().cast_const().cast());
    match b.kind {
        0 => {
            // A split barrier's first half: its second half transitions.
            const BEGIN_ONLY: u32 = 1;
            if b.flags & BEGIN_ONLY != 0 {
                return None;
            }
            // shortcut: whole resources, from the state the list tracked
            // (`HostList::transition`); subresources are not told apart.
            let wanted = crate::host::texture_state(b.last as u32);
            let (texture, before) = list.transition(b.first, wanted)?;
            Some(Barrier {
                kind: 0,
                flags: 0,
                first: texture.as_raw().cast_const().cast(),
                second: 0xffff_ffff | (u64::from(before) << 32),
                last: u64::from(crate::host::legal_state(texture, wanted)),
            })
        }
        1 => Some(Barrier {
            first: if b.first.is_null() {
                b.first
            } else {
                host(b.first)?
            },
            second: if b.second == 0 {
                0
            } else {
                host(b.second as This)? as u64
            },
            ..*b
        }),
        2 => Some(Barrier {
            first: if b.first.is_null() {
                b.first
            } else {
                // A depth texture's unordered access is its colour twin's
                // (the host gives the depth texture none): the barrier is
                // on the texture shaders write.
                match crate::resource::twin_resource(b.first) {
                    Some(twin) => twin.as_raw().cast_const().cast(),
                    None => host(b.first)?,
                }
            },
            ..*b
        }),
        _ => None,
    }
}

/// An unordered access barrier on every resource: earlier shader writes
/// finish before later work reads or writes.
const UAV_BARRIER: Barrier = Barrier {
    kind: 2,
    flags: 0,
    first: std::ptr::null(),
    second: 0,
    last: 0,
};

/// Whether a full wait on `this`'s host list has anything written since the
/// last one (`crate::draw::State::wait_needed`).
#[cfg(windows)]
fn wait_needed(this: This) -> bool {
    let mut needed = true;
    with_state(this, |list, state| needed = state.wait_needed(list));
    needed
}

/// Returns the console's barrier "actions" (none).
extern "system" fn barrier(this: This, count: u32, barriers: *const Barrier) -> u32 {
    #[cfg(windows)]
    if let Some(list) = host_list(this)
        && !barriers.is_null()
    {
        if count > 0 {
            with_state(this, |_, state| state.synced());
        }
        // SAFETY: the title passes `count` barriers.
        let barriers = unsafe { std::slice::from_raw_parts(barriers, count as usize) };
        let submit = |slice: &[Barrier]| {
            if slice.is_empty() {
                return;
            }
            use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_BARRIER;
            const _: () = assert!(size_of::<Barrier>() == size_of::<D3D12_RESOURCE_BARRIER>());
            // SAFETY: the same layout; borrowed resource pointers, never
            // released through this slice.
            let host = unsafe {
                std::slice::from_raw_parts(
                    slice.as_ptr().cast::<D3D12_RESOURCE_BARRIER>(),
                    slice.len(),
                )
            };
            // SAFETY: an open list and live resources.
            unsafe { list.list.ResourceBarrier(host) };
        };
        // With `VICTORY_NARROW_BARRIERS` (`legacy`), skip read-only buffer
        // transitions and split-barrier begins, and scope write-involving
        // buffer barriers to all overlapping host buffer copies.
        if crate::host::place::narrow_legacy() {
            let mut host: Vec<Barrier> = barriers
                .iter()
                .filter_map(|b| host_barrier(list, b))
                .collect();
            use std::sync::atomic::Ordering::Relaxed;
            use windows::Win32::Graphics::Direct3D12::*;
            use windows::core::Interface;
            const BEGIN_ONLY: u32 = 1;
            let enhanced = crate::host::host().is_some_and(crate::host::place::enhanced_barriers);
            let (mut skipped, mut narrowed, mut need_global) = (0u64, 0u64, false);
            let mut enhanced_bufs: Vec<D3D12_BUFFER_BARRIER> = Vec::new();
            let mut seen_bufs: Vec<This> = Vec::new();
            for b in barriers {
                if b.kind == 1 || b.first.is_null() {
                    continue;
                }
                let Some((data, size)) = crate::resource::buffer_bytes(b.first) else {
                    continue;
                };
                if b.kind == 0
                    && (b.flags & BEGIN_ONLY != 0
                        || !buffer_transition_needs_uav((b.second >> 32) as u32, b.last as u32))
                {
                    skipped += 1;
                    continue;
                }
                let shadows = crate::shadow::peek_overlapping(data as u64, size);
                if !shadows.is_empty() {
                    for shadow in shadows {
                        let raw = shadow.buffer.as_raw().cast_const().cast();
                        if enhanced {
                            if !seen_bufs.contains(&raw) {
                                seen_bufs.push(raw);
                                list.keep(&shadow.buffer);
                                enhanced_bufs.push(D3D12_BUFFER_BARRIER {
                                    SyncBefore: D3D12_BARRIER_SYNC_ALL,
                                    SyncAfter: D3D12_BARRIER_SYNC_ALL,
                                    AccessBefore: D3D12_BARRIER_ACCESS_COMMON,
                                    AccessAfter: D3D12_BARRIER_ACCESS_COMMON,
                                    pResource: std::mem::ManuallyDrop::new(Some(shadow.buffer.clone())),
                                    Offset: 0,
                                    Size: u64::MAX,
                                });
                            }
                        } else if !host.iter().any(|h| h.kind == 2 && h.first == raw) {
                            list.keep(&shadow.buffer);
                            host.push(Barrier {
                                kind: 2,
                                flags: 0,
                                first: raw,
                                second: 0,
                                last: 0,
                            });
                        }
                    }
                    narrowed += 1;
                } else {
                    need_global = true;
                }
            }
            if skipped > 0 {
                crate::host::place::NARROW_STATS[4].fetch_add(skipped, Relaxed);
            }
            if narrowed > 0 {
                crate::host::place::NARROW_STATS[5].fetch_add(narrowed, Relaxed);
            }
            if !enhanced_bufs.is_empty() {
                let emitted = if let Ok(list7) = list.list.cast::<ID3D12GraphicsCommandList7>() {
                    let group = [D3D12_BARRIER_GROUP {
                        Type: D3D12_BARRIER_TYPE_BUFFER,
                        NumBarriers: enhanced_bufs.len() as u32,
                        Anonymous: D3D12_BARRIER_GROUP_0 {
                            pBufferBarriers: enhanced_bufs.as_ptr(),
                        },
                    }];
                    // SAFETY: open list; buffer resources are kept alive on `list` and in `enhanced_bufs`.
                    unsafe { list7.Barrier(&group) };
                    true
                } else {
                    false
                };
                for b in &mut enhanced_bufs {
                    // SAFETY: each entry was created with `ManuallyDrop::new(Some(clone))` once.
                    unsafe { std::mem::ManuallyDrop::drop(&mut b.pResource) };
                }
                if !emitted {
                    need_global = true;
                }
            }
            if need_global && wait_needed(this) {
                host.push(UAV_BARRIER);
                crate::host::place::NARROW_STATS[6].fetch_add(1, Relaxed);
                #[cfg(feature = "diagnostics")]
                crate::copystat::add(crate::copystat::C::WaitsForBuffers, 1);
            }
            submit(&host);
        } else {
            let mut host: Vec<Barrier> = barriers
                .iter()
                .filter_map(|b| host_barrier(list, b))
                .collect();
            // Buffers have host copies, not resources the barrier can name:
            // a barrier on one waits for every shader write before it.
            let needs_uav = barriers.iter().any(|b| {
                b.kind != 1 && !b.first.is_null() && crate::resource::buffer_bytes(b.first).is_some()
            }) && wait_needed(this);
            if needs_uav {
                host.push(UAV_BARRIER);
                #[cfg(feature = "diagnostics")]
                crate::copystat::add(crate::copystat::C::WaitsForBuffers, 1);
            }
            submit(&host);
        }
    }
    0
}

/// Moves a title texture's host copy to `state` in the list, if needed.
#[cfg(windows)]
pub(crate) fn ensure_state(list: &crate::host::HostList, resource: This, state: u32) {
    use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_STATES as State;
    if let Some((texture, before)) = list.transition(resource, state) {
        let state = crate::host::legal_state(texture, state);
        let barrier = crate::host::transition(texture, State(before as i32), State(state as i32));
        // SAFETY: an open list and a live texture.
        unsafe { list.list.ResourceBarrier(&[barrier]) };
    }
}

#[cfg(windows)]
const COPY_DEST: u32 = 0x400;
#[cfg(windows)]
const COPY_SOURCE: u32 = 0x800;

/// `len` bytes at `offset` of a title buffer, if they are inside it.
#[cfg(windows)]
fn buffer_range(buffer: This, offset: u64, len: u64) -> Option<*mut u8> {
    let (data, size) = crate::resource::buffer_bytes(buffer)?;
    let end = offset.checked_add(len)?;
    if end > size {
        tracing::warn!(offset, len, size, "copy outside its buffer");
        return None;
    }
    // SAFETY: inside the buffer, checked above.
    Some(unsafe { data.add(offset as usize) })
}

/// A copy of title memory that `list` records: on the card at its place in
/// the list ([`crate::host::HostList::place_copy`]), or at submission.
#[cfg(windows)]
fn buffer_copy(this: This, list: &crate::host::HostList, to: *mut u8, from: *const u8, len: usize) {
    if len == 0 {
        return;
    }
    if crate::rt::size_copied(list, to as usize, from as usize, len as u64) {
        return;
    }
    if list.place_copy(to as usize, from as usize, len) {
        with_state(this, |_, state| state.copied());
    } else {
        list.defer_copy(to, from, len);
    }
}

/// Buffer to buffer: both are host memory, copied at submission.
extern "system" fn copy_buffer_region(
    this: This,
    dst: This,
    dst_offset: u64,
    src: This,
    src_offset: u64,
    len: u64,
) {
    #[cfg(windows)]
    if let Some(list) = host_list(this)
        && let Some(to) = buffer_range(dst, dst_offset, len)
        && let Some(from) = buffer_range(src, src_offset, len)
    {
        buffer_copy(this, list, to, from, len as usize);
    }
    #[cfg(not(windows))]
    let _ = (this, dst, dst_offset, src, src_offset, len);
}

/// Whether one of two resources is a target in a stand-in format and the
/// other is not ([`crate::resource::target_format`]): their texels differ
/// in size, so the host cannot copy between them (logged once).
#[cfg(windows)]
fn unlike(dst: This, src: This) -> bool {
    let unlike = crate::resource::stands_in(dst) != crate::resource::stands_in(src);
    if unlike {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            tracing::warn!(?dst, ?src, "copy between a stand-in target and title-format texels skipped")
        });
    }
    unlike
}

/// Copies left out because both sides were one host texture
/// ([`copy_resource`], [`copy_texture_region`]), since the start.
#[cfg(windows)]
pub(crate) static SELF_COPIES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

extern "system" fn copy_resource(this: This, dst: This, src: This) {
    #[cfg(windows)]
    with_state(this, |_, state| state.wrote());
    #[cfg(windows)]
    {
        let Some(list) = host_list(this) else {
            return;
        };
        if let (Some(to), Some(from)) = (
            crate::resource::host_resource(dst),
            crate::resource::host_resource(src),
        ) {
            if unlike(dst, src) {
                return;
            }
            // Two title textures over the same memory have one host
            // texture between them: the copy would be of that texture onto
            // itself, which the host does not allow, and it would change
            // nothing. It was recorded all the same, with the texture left
            // in the source state as the copy's destination (run 205's
            // debug layer: "CopyResource with its destination in the
            // COPY_SOURCE state", 37 times, a 2560x1440 depth texture).
            // Only the two state changes and the copy are left out: what
            // is noted of the textures stays as it was. After
            // triippywhale 6e502b3b.
            let same = windows::core::Interface::as_raw(to) == windows::core::Interface::as_raw(from);
            // A source the title fills itself is uploaded first (upstream
            // PR #671): a copy read whatever the host texture held.
            if crate::texture::title_written(from) {
                crate::texture::upload(list, src, from);
            }
            // Depth textures shaders also write: what they wrote, first.
            list.twin_use(dst, false, true);
            list.twin_use(src, false, false);
            // A destination made level by level gets its levels' memory
            // ahead of this list (`crate::tiles`).
            crate::texture::card_writes(list, dst, to, None);
            crate::texture::host_written(dst);
            if same {
                SELF_COPIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                static ONCE: std::sync::Once = std::sync::Once::new();
                ONCE.call_once(|| {
                    tracing::info!(
                        ?dst,
                        ?src,
                        "a copy between two title textures that share one host texture is left out: the first one"
                    );
                });
                return;
            }
            ensure_state(list, dst, COPY_DEST);
            ensure_state(list, src, COPY_SOURCE);
            #[cfg(feature = "diagnostics")]
            list.note_op(|| format!("copy resource {src:?} to {dst:?}"));
            // SAFETY: an open list and live textures.
            unsafe { list.list.CopyResource(to, from) };
        } else if let (Some((to, a)), Some((from, b))) = (
            crate::resource::buffer_bytes(dst),
            crate::resource::buffer_bytes(src),
        ) {
            buffer_copy(this, list, to, from, a.min(b) as usize);
        }
    }
    #[cfg(not(windows))]
    let _ = (this, dst, src);
}

extern "system" fn copy_resource_x(this: This, dst: This, src: This, _flags: u32) {
    copy_resource(this, dst, src);
}

/// A copy location as titles pass it, laid out as the host's: a resource,
/// then a subresource index (type 0) or a placed footprint (type 1).
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct CopyLocation {
    resource: This,
    kind: u32,
    footprint: crate::resource::PlacedFootprint,
}

/// Texture to texture on the GPU; buffer to texture through an upload
/// buffer filled at submission. Texture to buffer (read back) is not done
/// yet.
extern "system" fn copy_texture_region(
    this: This,
    dst: *const CopyLocation,
    x: u32,
    y: u32,
    z: u32,
    src: *const CopyLocation,
    source_box: *const [u32; 6],
) {
    #[cfg(windows)]
    with_state(this, |_, state| state.wrote());
    #[cfg(windows)]
    {
        use windows::Win32::Graphics::Direct3D12::{D3D12_BOX, D3D12_TEXTURE_COPY_LOCATION};
        use windows::core::Interface;
        const FOOTPRINT: u32 = 1;
        // SAFETY: the title passes both locations (null is tolerated).
        let (Some(list), Some(&dst), Some(&src)) =
            (host_list(this), unsafe { dst.as_ref() }, unsafe {
                src.as_ref()
            })
        else {
            return;
        };
        let Some(to) = crate::resource::host_resource(dst.resource) else {
            // Texture to buffer: a read back. The list copies the texels
            // into a host buffer of ours; once it has run they go to the
            // title's buffer (`HostList::defer_read_back`).
            // The title reads two tiny float targets back every frame (5x1
            // and 1x1 RGBA32F, 80 and 16 bytes: run 90), and read a buffer
            // nobody wrote. `VICTORY_READ_BACK=0` leaves them unmade, as
            // before.
            static COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            let made = read_back(list, dst, x, y, z, src, source_box);
            if n <= 16 || n.is_multiple_of(4096) || made.is_err() {
                static REFUSED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                if made.is_err() && REFUSED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 16 {
                    return;
                }
                let source = crate::resource::host_resource(src.resource).map(|r| {
                    // SAFETY: a live resource.
                    let d = unsafe { r.GetDesc() };
                    format!("{}x{} f{} mips {}", d.Width, d.Height, d.Format.0, d.MipLevels)
                });
                tracing::info!(
                    copies = n,
                    made = ?made,
                    source = ?source,
                    source_kind = src.kind,
                    destination_kind = dst.kind,
                    destination_offset = dst.footprint.offset,
                    destination_bytes = ?dst.footprint.bytes(),
                    "a texture to buffer copy (a read back)"
                );
            }
            return;
        };
        if unlike(dst.resource, src.resource) {
            return;
        }
        let mut from = src;
        // Both sides are the same subresource of one host texture (set below).
        let mut same = false;
        let _upload; // keeps the source alive while this call records it
        #[cfg(feature = "diagnostics")]
        let mut read = None;
        if src.kind == FOOTPRINT {
            let (Some(host), Some(bytes)) = (crate::host::host(), src.footprint.bytes()) else {
                return;
            };
            let Some(data) = buffer_range(src.resource, src.footprint.offset, bytes) else {
                return;
            };
            let buffer = match list.place_source(data as usize, bytes as usize) {
                // What shaders wrote to it, at this place of the list.
                Some(buffer) => buffer,
                None => {
                    let Some((buffer, staging)) = list.upload(host, bytes) else {
                        return;
                    };
                    // The list owns this mapped D3D12 upload buffer. Wine can
                    // report its address as MEM_FREE, so use the host-upload
                    // path.
                    list.defer_fill_buffer(&buffer, staging, data, bytes as usize);
                    buffer
                }
            };
            from.resource = buffer.as_raw().cast_const().cast();
            from.footprint.offset = 0;
            #[cfg(feature = "diagnostics")]
            {
                // SAFETY: a live buffer.
                read = Some((unsafe { buffer.GetGPUVirtualAddress() }, bytes));
            }
            _upload = buffer;
        } else {
            let Some(texture) = crate::resource::host_resource(src.resource) else {
                return;
            };
            // The same subresource of one host texture on both sides (two
            // title textures over one memory): not a copy the host allows.
            // The states and the copy are left out below; the rest is
            // noted as before.
            same = texture.as_raw() == to.as_raw()
                && src.kind != FOOTPRINT
                && dst.kind != FOOTPRINT
                && src.footprint.offset as u32 == dst.footprint.offset as u32;
            list.twin_use(src.resource, false, false);
            if crate::texture::title_written(texture) {
                crate::texture::upload(list, src.resource, texture);
            }
            if !same {
                ensure_state(list, src.resource, COPY_SOURCE);
            }
            from.resource = texture.as_raw().cast_const().cast();
        }
        // A depth texture shaders also write: what they wrote, first (the
        // source above too).
        list.twin_use(dst.resource, false, true);
        // The first copy into a texture of the title's: what it does not
        // write is zeros, as in a texture that was an allocation of its own
        // (`VICTORY_COPY_OVER_TITLE=title`: what title memory holds, which
        // may be another texture's: specks on the waitress's forehead were
        // left in run n04). (The host
        // copy is cut from a block and held whatever lay there, and no
        // upload is made once a copy wrote it: the atlas the title copies
        // its baked decorations into, a 2048x2048 BC3 texture of which a
        // bake writes 256x256 at most, was drawn over a character's face
        // with other textures' bytes wherever nothing was baked, runs n01 and
        // textures-1.)
        static OVER: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
        let over = *OVER.get_or_init(|| match std::env::var("VICTORY_COPY_OVER_TITLE").as_deref() {
            Ok("0") => 0,
            Ok("title") => 1,
            _ => 2,
        });
        if over != 0 && crate::texture::title_written(to) && !crate::texture::host_wrote(dst.resource as usize) {
            // One a list uploaded, or a draw sampled, holds the title's.
            if over == 2 && !list.used(dst.resource as usize) && !crate::texture::is_staged(dst.resource) {
                if let Some(host) = crate::host::host() {
                    ensure_state(list, dst.resource, COPY_DEST);
                    let _ = list.first_use(dst.resource as usize);
                    crate::texture::zeros(list, host, to);
                }
            } else {
                crate::texture::upload(list, dst.resource, to);
            }
            // (Done before the title's copy writes over it.)
            if list.used(dst.resource as usize) {
                ensure_state(list, dst.resource, COPY_SOURCE);
            }
        }
        // A destination made level by level gets the level's memory ahead
        // of this list (`crate::tiles`): the title's bake copies each level
        // of its result into a block-compressed texture of that kind, and
        // a copy into a level without memory is dropped.
        crate::texture::card_writes(list, dst.resource, to, Some(dst.footprint.offset as u32));
        crate::texture::host_written(dst.resource);
        if same {
            SELF_COPIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return;
        }
        ensure_state(list, dst.resource, COPY_DEST);
        let mut to_location = dst;
        to_location.resource = to.as_raw().cast_const().cast();
        let host_box = (!source_box.is_null()).then(|| source_box.cast::<D3D12_BOX>());
        #[cfg(feature = "diagnostics")]
        {
            let text = || {
                // SAFETY: a live texture; the box is the title's or null.
                let (d, b) = unsafe { (to.GetDesc(), host_box.map(|b| *b)) };
                format!(
                    "copy to {:?} {}x{} f{} sub/kind {} at {x},{y},{z} from {:?} kind {} footprint {:?} box {b:?}",
                    dst.resource,
                    d.Width,
                    d.Height,
                    d.Format.0,
                    dst.kind,
                    src.resource,
                    src.kind,
                    (src.kind == FOOTPRINT).then_some(src.footprint)
                )
            };
            match read {
                Some(range) => list.note_read(text, range),
                None => list.note_op(text),
            }
        }
        const _: () =
            assert!(size_of::<CopyLocation>() == size_of::<D3D12_TEXTURE_COPY_LOCATION>());
        // SAFETY: an open list; both locations in the host's layout, naming
        // live resources; the box is the title's (same layout).
        unsafe {
            list.list.CopyTextureRegion(
                (&raw const to_location).cast(),
                x,
                y,
                z,
                (&raw const from).cast(),
                host_box,
            )
        };
    }
    #[cfg(not(windows))]
    let _ = (this, dst, x, y, z, src, source_box);
}

/// Records a texture to buffer copy (a read back) of [`copy_texture_region`]
/// into `list`, or says why not.
#[cfg(windows)]
#[allow(clippy::too_many_arguments)] // the method's own arguments
fn read_back(
    list: &crate::host::HostList,
    dst: CopyLocation,
    x: u32,
    y: u32,
    z: u32,
    src: CopyLocation,
    source_box: *const [u32; 6],
) -> Result<(), &'static str> {
    use windows::Win32::Graphics::Direct3D12::D3D12_BOX;
    use windows::core::Interface;
    const FOOTPRINT: u32 = 1;
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_READ_BACK").is_none_or(|v| v != "0")) {
        return Err("switched off");
    }
    if dst.kind != FOOTPRINT || src.kind == FOOTPRINT {
        return Err("not a texture subresource into a placed footprint");
    }
    let host = crate::host::host().ok_or("no host")?;
    let texture = crate::resource::host_resource(src.resource).ok_or("no host texture")?;
    let (footprint, size, offset, shape) = if readback_regions() {
        // Only the rows and slices of the box land in the title's buffer, at
        // the destination corner; its padding and the texels around the box
        // stay as they were.
        // SAFETY: the title passes no box or six coordinates in the host's layout.
        let extent = if let Some(&[left, top, front, right, bottom, back]) =
            unsafe { source_box.as_ref() }
        {
            if right <= left || bottom <= top || back <= front {
                return Ok(());
            }
            [right - left, bottom - top, back - front]
        } else {
            // No box: the source subresource, which may be smaller than the
            // destination's footprint.
            let mut layout =
                windows::Win32::Graphics::Direct3D12::D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
            let mut total = 0;
            let sub = src.footprint.offset as u32;
            // SAFETY: a live texture; room for one footprint.
            let desc = unsafe { texture.GetDesc() };
            // SAFETY: valid device, resource desc, and single-element output buffers.
            unsafe {
                host.device.GetCopyableFootprints(
                    &desc,
                    sub,
                    1,
                    0,
                    Some(&mut layout),
                    None,
                    None,
                    Some(&mut total),
                )
            };
            if total == u64::MAX || desc.MipLevels == 0 {
                return Err("an unknown source subresource");
            }
            let level = sub % u32::from(desc.MipLevels);
            let width =
                u32::try_from((desc.Width >> level).max(1)).map_err(|_| "a source too wide")?;
            let height = (desc.Height >> level).max(1);
            [
                layout.Footprint.Width.min(width),
                layout.Footprint.Height.min(height),
                layout.Footprint.Depth,
            ]
        };
        dst.footprint
            .readback_region([x, y, z], extent)
            .ok_or("a box that does not fit the destination")?
    } else {
        if (x, y, z) != (0, 0, 0) {
            return Err("a destination corner other than the footprint's");
        }
        let (footprint, [size, row, rows, pitch]) =
            dst.footprint.host_rows().ok_or("an unknown format")?;
        let shape = crate::resource::ReadbackRows {
            row: row as usize,
            rows: rows as usize,
            depth: 1,
            pitch: pitch as usize,
            slice_pitch: (rows * pitch) as usize,
        };
        (footprint, size, dst.footprint.offset, shape)
    };
    let data = buffer_range(dst.resource, offset, shape.guest_bytes() as u64)
        .ok_or("a destination outside its buffer")?;
    let buffer = host.read_back_buffer(size).ok_or("no read-back buffer")?;
    // As a texture source of any copy: what shaders wrote to a depth twin
    // and what the title wrote itself first, then the state.
    list.twin_use(src.resource, false, false);
    if crate::texture::title_written(texture) {
        crate::texture::upload(list, src.resource, texture);
    }
    ensure_state(list, src.resource, COPY_SOURCE);
    let mut from = src;
    from.resource = texture.as_raw().cast_const().cast();
    let mut to = dst;
    to.resource = buffer.as_raw().cast_const().cast();
    to.footprint = footprint;
    let host_box = (!source_box.is_null()).then(|| source_box.cast::<D3D12_BOX>());
    #[cfg(feature = "diagnostics")]
    list.note_op(|| {
        format!(
            "read back of {:?} sub {} into buffer {:?}+{:#x}: {} slices of {} rows of {} bytes",
            src.resource, src.footprint.offset as u32, dst.resource, offset, shape.depth, shape.rows, shape.row
        )
    });
    // SAFETY: an open list; both locations in the host's layout (asserted
    // in `copy_texture_region`), naming a live texture and our buffer, which
    // the list keeps until it is reset; the box is the title's.
    unsafe {
        list.list
            .CopyTextureRegion((&raw const to).cast(), 0, 0, 0, (&raw const from).cast(), host_box)
    };
    list.defer_read_back(buffer, data, shape);
    Ok(())
}

/// Whether a read back lands only the box it copies, at the destination's
/// corner (`VICTORY_READBACK_REGION`, on unless `=0`).
#[cfg(windows)]
fn readback_regions() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_READBACK_REGION").is_none_or(|v| v != "0"))
}

#[allow(clippy::too_many_arguments)] // the method's own arguments
extern "system" fn copy_texture_region_x(
    this: This,
    dst: *const CopyLocation,
    x: u32,
    y: u32,
    z: u32,
    src: *const CopyLocation,
    source_box: *const [u32; 6],
    _flags: u32,
) {
    copy_texture_region(this, dst, x, y, z, src, source_box);
}

extern "system" fn resolve(
    this: This,
    dst: This,
    dst_sub: u32,
    src: This,
    src_sub: u32,
    format: u32,
) {
    #[cfg(windows)]
    with_state(this, |_, state| state.wrote());
    #[cfg(windows)]
    if let Some(list) = host_list(this)
        && let (Some(to), Some(from)) = (
            crate::resource::host_resource(dst),
            crate::resource::host_resource(src),
        )
    {
        use windows::Win32::Foundation::RECT;
        use windows::Win32::Graphics::Direct3D12::{
            D3D12_RESOLVE_MODE_AVERAGE, ID3D12GraphicsCommandList1,
        };
        use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
        use windows::core::Interface;
        const RESOLVE_DEST: u32 = 0x1000;
        const RESOLVE_SOURCE: u32 = 0x2000;
        if unlike(dst, src) {
            return;
        }
        // Depth textures shaders also write: what they wrote, first.
        list.twin_use(dst, false, true);
        list.twin_use(src, false, false);
        // As for a copy (`crate::tiles`).
        crate::texture::card_writes(list, dst, to, Some(dst_sub));
        ensure_state(list, dst, RESOLVE_DEST);
        ensure_state(list, src, RESOLVE_SOURCE);
        crate::texture::host_written(dst);
        #[cfg(feature = "diagnostics")]
        list.note_op(|| format!("resolve {src:?} to {dst:?} format {format}"));
        // SAFETY: an open list and live textures; the region is inside both.
        unsafe {
            let (a, b) = (to.GetDesc(), from.GetDesc());
            let format = if crate::resource::stands_in(dst) { a.Format } else { DXGI_FORMAT(format as i32) };
            if (a.Width, a.Height) == (b.Width, b.Height) {
                list.list
                    .ResolveSubresource(to, dst_sub, from, src_sub, format);
            } else if let Ok(list1) = list.list.cast::<ID3D12GraphicsCommandList1>() {
                // The console clips a larger source to the destination.
                let rect = RECT {
                    left: 0,
                    top: 0,
                    right: a.Width.min(b.Width) as i32,
                    bottom: a.Height.min(b.Height) as i32,
                };
                list1.ResolveSubresourceRegion(
                    to,
                    dst_sub,
                    0,
                    0,
                    from,
                    src_sub,
                    Some(&rect),
                    format,
                    D3D12_RESOLVE_MODE_AVERAGE,
                );
            }
        }
    }
    #[cfg(not(windows))]
    let _ = (this, dst, dst_sub, src, src_sub, format);
}

#[repr(C)]
pub(crate) struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

extern "system" fn clear_rtv(
    this: This,
    handle: u64,
    color: *const [f32; 4],
    count: u32,
    rects: *const Rect,
) {
    #[cfg(windows)]
    with_state(this, |_, state| state.wrote());
    #[cfg(windows)]
    {
        let (Some(list), Some(record)) = (host_list(this), crate::descriptor::rtv_record(handle))
        else {
            return;
        };
        let (Some(texture), Some(host)) = (
            crate::resource::host_resource(record.resource),
            crate::host::host(),
        ) else {
            return;
        };
        // SAFETY: the title passes four floats (null is tolerated).
        let Some(color) = (unsafe { color.as_ref() }) else {
            return;
        };
        let rects = (count > 0 && !rects.is_null()).then(|| {
            // SAFETY: the title passes `count` rectangles, laid out as the host's.
            unsafe { std::slice::from_raw_parts(rects.cast(), count as usize) }
        });
        const RENDER_TARGET: u32 = 0x4;
        let rtv = host.rtv(Some(texture), record.desc().as_ref());
        // SAFETY: an open list, a fresh view of a live texture.
        unsafe {
            if let Some((_, before)) = list.transition(record.resource, RENDER_TARGET) {
                use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_STATES as State;
                list.list.ResourceBarrier(&[crate::host::transition(
                    texture,
                    State(before as i32),
                    State(RENDER_TARGET as i32),
                )]);
            }
            list.list.ClearRenderTargetView(rtv, color, rects);
        }
    }
    #[cfg(not(windows))]
    let _ = (this, handle, color, count, rects);
}

/// `ClearDepthStencilView(handle, flags, depth, stencil, count, rects)`;
/// flags: 1 depth, 2 stencil.
extern "system" fn clear_dsv(
    this: This,
    handle: u64,
    flags: u32,
    depth: f32,
    stencil: u8,
    count: u32,
    rects: *const Rect,
) {
    #[cfg(windows)]
    with_state(this, |_, state| state.wrote());
    #[cfg(windows)]
    {
        use windows::Win32::Graphics::Direct3D12::D3D12_CLEAR_FLAGS;
        let (Some(list), Some(record)) = (host_list(this), crate::descriptor::dsv_record(handle))
        else {
            return;
        };
        let (Some(texture), Some(host)) = (
            crate::resource::host_resource(record.resource),
            crate::host::host(),
        ) else {
            return;
        };
        let rects = (count > 0 && !rects.is_null()).then(|| {
            // SAFETY: the title passes `count` rectangles, laid out as the host's.
            unsafe { std::slice::from_raw_parts(rects.cast(), count as usize) }
        });
        const DEPTH_WRITE: u32 = 0x10;
        // A depth texture shaders also write: what they wrote, first (the
        // clear may be of one slice or of some rectangles).
        list.twin_use(record.resource, false, true);
        ensure_state(list, record.resource, DEPTH_WRITE);
        if crate::resource::depth_and_unordered(record.resource) {
            crate::resource::DEPTH_UNORDERED[2].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let dsv = host.dsv(texture, record.depth_desc().as_ref());
        // SAFETY: an open list, a fresh view of a live texture.
        unsafe {
            list.list
                .ClearDepthStencilView(dsv, D3D12_CLEAR_FLAGS(flags as i32 & 3), depth, stencil, rects)
        };
    }
    #[cfg(not(windows))]
    let _ = (this, handle, flags, depth, stencil, count, rects);
}

/// `CopyMemoryToMemoryX(destination, source, size, flags)`: GPU addresses
/// are title memory, copied at submission like buffer copies (if mapped).
extern "system" fn copy_memory(this: This, dst: u64, src: u64, len: u64, _flags: u32) {
    #[cfg(windows)]
    if let Some(list) = host_list(this)
        && dst != 0
        && src != 0
    {
        let len = len as usize;
        if list.place_copy(dst as usize, src as usize, len) {
            with_state(this, |_, state| state.copied());
            return;
        }
        list.defer(move || {
            if crate::texture::committed(src as *const u8, len)
                && crate::texture::committed(dst as *const u8, len)
            {
                // SAFETY: both ranges are committed title memory.
                unsafe { std::ptr::copy(src as *const u8, dst as *mut u8, len) };
            }
        });
    }
    #[cfg(not(windows))]
    let _ = (this, dst, src, len);
}

/// `DriverHintX(feature, value)`: no hints for the host.
extern "system" fn driver_hint(_: This, _feature: u64, _value: u64) -> u64 {
    0
}

/// `DispatchX(x, y, z, flags)`: a dispatch with console flags, of which the
/// host follows one: the counts are threads, not groups (`draw.rs`
/// `THREAD_DIMENSIONS`; the ray-tracing structure builder dispatches this way).
extern "system" fn dispatch_x(this: This, x: u32, y: u32, z: u32, flags: u32) {
    count_dispatch();
    #[cfg(windows)]
    with_state(this, |list, s| s.dispatch(list, x, y, z, flags));
    #[cfg(not(windows))]
    let _ = (this, x, y, z, flags);
}

/// `BeginQuery(heap, type, index)`: queries are answered when resolved.
/// With `VICTORY_QUERIES=1` an occlusion query (types 0 and 1) runs on the
/// card (`crate::query::occlusion`).
extern "system" fn query_begin(this: This, heap: This, kind: u32, index: u32) {
    #[cfg(windows)]
    if kind <= 1
        && crate::query::occlusion::enabled()
        && let Some(list) = host_list(this)
    {
        // (A title list is a direct host list, which occlusion queries need.)
        // SAFETY: a type query on an open list.
        debug_assert!(
            unsafe { list.list.GetType() }
                == windows::Win32::Graphics::Direct3D12::D3D12_COMMAND_LIST_TYPE_DIRECT
        );
        let native = list
            .queries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .begin(&list.list, heap, kind, index);
        if let Some(native) = native {
            list.keep(&native);
        }
    }
    #[cfg(not(windows))]
    let _ = (this, heap, kind, index);
}

/// `EndQuery(heap, type, index)`: as [`query_begin`].
extern "system" fn query_end(this: This, heap: This, kind: u32, index: u32) {
    #[cfg(windows)]
    if kind <= 1
        && crate::query::occlusion::enabled()
        && let Some(list) = host_list(this)
    {
        let native = list
            .queries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .end(&list.list, heap, kind, index);
        if let Some(native) = native {
            list.keep(&native);
        }
    }
    #[cfg(not(windows))]
    let _ = (this, heap, kind, index);
}

/// `ResolveQueryData(heap, type, first, count, buffer, offset)`: writes
/// each query's result into the buffer once the list has run. Timestamps
/// (type 2) are the GPU clock then; occlusion counts (0) say a million
/// samples passed and binary occlusion (1) visible, so nothing is culled
/// by a query unless `VICTORY_QUERIES=1` measures them on the card.
extern "system" fn resolve_queries(
    this: This,
    heap: This,
    kind: u32,
    first: u32,
    count: u32,
    buffer: This,
    offset: u64,
) {
    const OCCLUSION: u32 = 0;
    const BINARY: u32 = 1;
    const TIMESTAMP: u32 = 2;
    const PIPELINE_STATISTICS: u32 = 3;
    let Some((data, size)) = crate::resource::buffer_bytes(buffer) else {
        return;
    };
    let (what, bytes) = match kind {
        OCCLUSION => (Written::Value(1 << 20), 8),
        BINARY => (Written::Value(1), 8),
        TIMESTAMP => (Written::GpuTimestamp, 8),
        PIPELINE_STATISTICS => (Written::Value(0), 88),
        _ => (Written::Value(0), 16),
    };
    let Some(end) = offset.checked_add(u64::from(count) * bytes) else {
        return;
    };
    if end > size {
        return;
    }
    // With `VICTORY_QUERIES=1`: occlusion results measured in this host list after their end,
    // else "visible" as before (`crate::query::occlusion`).
    #[cfg(windows)]
    let measured = (kind == OCCLUSION || kind == BINARY) && crate::query::occlusion::enabled();
    #[cfg(windows)]
    let list = if measured { host_list(this) } else { None };
    #[cfg(not(windows))]
    let _ = (heap, first);
    for i in 0..u64::from(count) {
        #[cfg(windows)]
        let what = match (&list, what) {
            (Some(list), Written::Value(fallback)) => {
                use crate::query::occlusion;
                let answer = list
                    .queries
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .answer(heap, kind, first + i as u32);
                match answer {
                    Ok(address) => Written::Measured { address, fallback },
                    Err(why) => {
                        occlusion::late(why);
                        what
                    }
                }
            }
            (None, _) if measured => {
                crate::query::occlusion::late(crate::query::occlusion::Late::NotHere);
                what
            }
            _ => what,
        };
        // Wider results are written as 8-byte pieces.
        for piece in 0..bytes / 8 {
            // SAFETY: inside the buffer, checked above.
            let at = unsafe { data.add((offset + i * bytes + piece * 8) as usize) };
            let what = if piece == 0 { what } else { Written::Value(0) };
            defer_write(this, at as u64, what, 8);
        }
    }
    #[cfg(windows)]
    if measured {
        crate::query::occlusion::line();
    }
}

/// IUnknown 3, object 4, device child 1, allocator 2.
static ALLOCATOR_FUNCTIONS: Table<24> = {
    let mut f = object::d3d12_object(object::missing_table::<ALLOCATOR, 24>());
    f[0] = allocator_query as *const ();
    f[2] = allocator_release as *const ();
    f[7] = object::parent_device as *const (); // 0x38
    f[8] = allocator_reset as *const (); // 0x40
    f[9] = object::ignore as *const (); // 0x48 allocation callback
    Table(f)
};

extern "system" fn set_pipeline(this: This, pipeline: This) {
    crate::pipeline::bound(pipeline);
    #[cfg(windows)]
    with_binding(this, |state| state.set_pipeline(pipeline));
    #[cfg(not(windows))]
    let _ = this;
}

/// Pipeline syncs: waits for earlier work and cache flushes, at the top or
/// bottom of the pipe `(flags, control, address, size)`. The host orders
/// nothing between dispatches by itself: what shaders wrote is waited for
/// here as at the title's barriers (the ray-tracing structure builder has
/// no other wait between its stages).
/// (Arguments may be what earlier shaders wrote from here on:
/// `State::synced`.)
extern "system" fn sync(this: This, flags: u32, control: u32, address: u64, size: u64) {
    #[cfg(windows)]
    {
        with_state(this, |_, state| state.synced());
        if let Some(list) = host_list(this) {
            use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_BARRIER;
            #[cfg(feature = "diagnostics")]
            {
                // The shapes of the title's calls, each once.
                static SEEN: std::sync::Mutex<Vec<(u32, u32, bool)>> = std::sync::Mutex::new(Vec::new());
                let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
                let shape = (flags, control, address == 0);
                if seen.len() < 64 && !seen.contains(&shape) {
                    seen.push(shape);
                    tracing::info!(
                        flags = format_args!("{flags:#x}"),
                        control = format_args!("{control:#x}"),
                        address = format_args!("{address:#x}"),
                        size = format_args!("{size:#x}"),
                        "a pipeline sync"
                    );
                }
                crate::copystat::add(crate::copystat::C::WaitsForGroups, 1);
            }
            if crate::host::place::narrow_sync() {
                use std::sync::atomic::Ordering::Relaxed;
                if !sync_flags_need_uav(flags) {
                    crate::host::place::NARROW_STATS[7].fetch_add(1, Relaxed);
                    return;
                }
                crate::host::place::NARROW_STATS[8].fetch_add(1, Relaxed);
            }
            if wait_needed(this) {
                // SAFETY: the same layout; no resource named.
                let barrier = unsafe { std::mem::transmute::<Barrier, D3D12_RESOURCE_BARRIER>(UAV_BARRIER) };
                // SAFETY: an open list.
                unsafe { list.list.ResourceBarrier(&[barrier]) };
            }
        }
    }
    let _ = (this, flags, control, address, size);
}

/// Reset with console flags `(allocator, pipeline, flags)`; the flags only
/// tune the console's command memory.
extern "system" fn reset_x(this: This, allocator: This, pipeline: This, _flags: u32) -> HRESULT {
    reset(this, allocator, pipeline)
}

#[cfg(windows)]
use crate::upload::Upload;

/// The memory of [`allocate_upload`] where no host GPU reads it by address.
#[cfg(not(windows))]
struct Upload(Vec<u8>);

#[cfg(not(windows))]
impl Upload {
    fn new(len: usize) -> Option<Upload> {
        Some(Upload(vec![0; len]))
    }
    fn start(&mut self) -> *mut u8 {
        self.0.as_mut_ptr()
    }
}

/// Newer lists' 0x4a0 `(size, alignment) -> pointer`: memory the list
/// owns until it is reset, which the CPU writes and the GPU reads at the
/// same address; null on failure. The title's BVH builder puts
/// its instance descriptions there (and wrote through our old
/// `E_NOTIMPL` as a pointer).
extern "system" fn allocate_upload(this: This, size: u64, alignment: u64) -> *mut u8 {
    let align = usize::try_from(alignment).unwrap_or(0).max(16);
    let Some(len) = usize::try_from(size).ok().and_then(|s| s.checked_add(align)) else {
        return std::ptr::null_mut();
    };
    if this.is_null() || !align.is_power_of_two() {
        return std::ptr::null_mut();
    }
    let Some(mut block) = Upload::new(len) else {
        return std::ptr::null_mut();
    };
    let start = block.start();
    // SAFETY: the offset is below `align`, so `size` bytes fit after it.
    let at = unsafe { start.add(start.align_offset(align)) };
    // SAFETY: the title passes one of our lists.
    let uploads = unsafe { &(*this.cast::<List>()).uploads };
    uploads.lock().unwrap_or_else(|e| e.into_inner()).push(block);
    at
}

/// Draw state the host has no use for (root signatures: ours come with
/// the pipeline; depth order and shading rate hints): any arguments,
/// nothing returned.
extern "system" fn ignored_state(_: This) {}

/// The title's draw state (decision 0007, step 3), kept for its draws or
/// set on the host list at once. Without a host GPU these do nothing.
#[cfg(windows)]
mod state {
    use super::{This, with_binding, with_state};
    use crate::draw::{IndexView, VertexView};
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Direct3D12::D3D12_VIEWPORT;

    /// `count` items at `items`, or none.
    fn items<'a, T>(items: *const T, count: u32) -> &'a [T] {
        if items.is_null() || count == 0 {
            return &[];
        }
        // SAFETY: the title passes `count` items.
        unsafe { std::slice::from_raw_parts(items, count as usize) }
    }

    pub(super) extern "system" fn topology(this: This, topology: u32) {
        with_state(this, |list, s| s.set_topology(list, topology));
    }
    pub(super) extern "system" fn viewports(
        this: This,
        count: u32,
        viewports: *const D3D12_VIEWPORT,
    ) {
        // (Through the draw state, which keeps them for the host list
        // that continues this one after a cut: `State::replay`.)
        with_state(this, |list, s| s.set_viewports(list, items(viewports, count)));
    }
    pub(super) extern "system" fn scissors(this: This, count: u32, rects: *const RECT) {
        with_state(this, |list, s| s.set_scissors(list, items(rects, count)));
    }
    pub(super) extern "system" fn blend_factor(this: This, factor: *const [f32; 4]) {
        with_state(this, |list, s| {
            // SAFETY: the title passes four floats or null.
            s.set_blend_factor(list, unsafe { factor.as_ref() })
        });
    }
    pub(super) extern "system" fn stencil_ref(this: This, reference: u32) {
        with_state(this, |list, s| s.set_stencil_ref(list, reference));
    }
    pub(super) extern "system" fn depth_bounds(this: This, min: f32, max: f32) {
        with_state(this, |list, s| s.set_depth_bounds(list, min, max));
    }
    pub(super) extern "system" fn heaps(this: This, count: u32, heaps: *const This) {
        with_binding(this, |s| s.set_heaps(items(heaps, count)));
    }
    pub(super) extern "system" fn compute_table(this: This, slot: u32, handle: u64) {
        with_binding(this, |s| s.set_table(true, slot, handle));
    }
    pub(super) extern "system" fn graphics_table(this: This, slot: u32, handle: u64) {
        with_binding(this, |s| s.set_table(false, slot, handle));
    }
    pub(super) extern "system" fn compute_constant(this: This, slot: u32, value: u32, offset: u32) {
        with_binding(this, |s| s.set_constants(true, slot, &[value], offset));
    }
    pub(super) extern "system" fn graphics_constant(
        this: This,
        slot: u32,
        value: u32,
        offset: u32,
    ) {
        with_binding(this, |s| s.set_constants(false, slot, &[value], offset));
    }
    pub(super) extern "system" fn compute_constants(
        this: This,
        slot: u32,
        count: u32,
        values: *const u32,
        offset: u32,
    ) {
        with_binding(this, |s| {
            s.set_constants(true, slot, items(values, count), offset)
        });
    }
    pub(super) extern "system" fn graphics_constants(
        this: This,
        slot: u32,
        count: u32,
        values: *const u32,
        offset: u32,
    ) {
        with_binding(this, |s| {
            s.set_constants(false, slot, items(values, count), offset)
        });
    }
    /// Root constant buffer, shader resource and unordered access views.
    pub(super) extern "system" fn compute_view(this: This, slot: u32, address: u64) {
        with_binding(this, |s| s.set_view(true, slot, address));
    }
    pub(super) extern "system" fn graphics_view(this: This, slot: u32, address: u64) {
        with_binding(this, |s| s.set_view(false, slot, address));
    }
    pub(super) extern "system" fn index_buffer(this: This, view: *const IndexView) {
        // SAFETY: the title passes a view or null.
        with_binding(this, |s| s.set_index_buffer(unsafe { view.as_ref() }));
    }
    pub(super) extern "system" fn vertex_buffers(
        this: This,
        start: u32,
        count: u32,
        views: *const VertexView,
    ) {
        with_binding(this, |s| {
            if views.is_null() {
                s.clear_vertex_buffers(start, count);
            } else {
                s.set_vertex_buffers(start, items(views, count));
            }
        });
    }
    /// `(count, handles, one range, depth)`: with one range, the handles
    /// follow the first at the render target view size (128 bytes).
    pub(super) extern "system" fn targets(
        this: This,
        count: u32,
        handles: *const u64,
        one_range: i32,
        depth: *const u64,
    ) {
        let mut range = [0u64; 8];
        let handles: &[u64] = if one_range != 0 && !handles.is_null() {
            let n = (count as usize).min(range.len());
            // SAFETY: the title passes the first handle.
            let first = unsafe { *handles };
            for (i, slot) in range[..n].iter_mut().enumerate() {
                *slot = first + 128 * i as u64;
            }
            &range[..n]
        } else {
            items(handles, count)
        };
        // SAFETY: the title passes a handle or null.
        let depth = unsafe { depth.as_ref() }.copied().unwrap_or(0);
        with_state(this, |list, s| s.set_targets(list, handles, depth));
    }
    pub(super) extern "system" fn draw(
        this: This,
        vertices: u32,
        instances: u32,
        first: u32,
        first_instance: u32,
    ) {
        super::count_draw();
        with_state(this, |list, s| {
            s.draw(list, vertices, instances, first, first_instance)
        });
    }
    pub(super) extern "system" fn dispatch(this: This, x: u32, y: u32, z: u32) {
        super::count_dispatch();
        with_state(this, |list, s| s.dispatch(list, x, y, z, 0));
    }
    /// `DispatchMesh(x, y, z)` (the PC method of List6); the title's mesh
    /// programs take `x` groups only.
    pub(super) extern "system" fn dispatch_mesh(this: This, x: u32, y: u32, z: u32) {
        super::count_draw();
        if y * z != 1 {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| tracing::warn!(x, y, z, "a mesh dispatch with y or z groups"));
        }
        with_state(this, |list, s| s.dispatch_mesh(list, x));
    }
    /// `DispatchMeshX(x, flags, indirect arguments, payload)`.
    /// shortcut: dispatches whose group count is in GPU memory (indirect)
    /// are dropped; make them ExecuteIndirect when the title uses them.
    pub(super) extern "system" fn dispatch_mesh_x(
        this: This,
        x: u32,
        _flags: u64,
        indirect: u64,
        _payload: u64,
    ) {
        super::count_draw();
        if indirect != 0 {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| tracing::warn!("indirect mesh dispatches dropped"));
            if let Some(list) = super::host_list(this) {
                list.taint_queries();
            }
            return;
        }
        with_state(this, |list, s| s.dispatch_mesh(list, x));
    }
    pub(super) extern "system" fn draw_indexed(
        this: This,
        indices: u32,
        instances: u32,
        first: u32,
        base: i32,
        first_instance: u32,
    ) {
        super::count_draw();
        with_state(this, |list, s| {
            s.draw_indexed(list, indices, instances, first, base, first_instance)
        });
    }
}

/// Without a host GPU every draw state call is ignored.
#[cfg(not(windows))]
mod state {
    pub(super) use super::dispatch;
    pub(super) use super::draw;
    pub(super) use super::draw as draw_indexed;
    pub(super) use super::draw as dispatch_mesh;
    pub(super) use super::draw as dispatch_mesh_x;
    pub(super) use super::ignored_state as blend_factor;
    pub(super) use super::ignored_state as compute_constant;
    pub(super) use super::ignored_state as compute_constants;
    pub(super) use super::ignored_state as compute_table;
    pub(super) use super::ignored_state as compute_view;
    pub(super) use super::ignored_state as graphics_constant;
    pub(super) use super::ignored_state as graphics_constants;
    pub(super) use super::ignored_state as graphics_table;
    pub(super) use super::ignored_state as graphics_view;
    pub(super) use super::ignored_state as heaps;
    pub(super) use super::ignored_state as index_buffer;
    pub(super) use super::ignored_state as scissors;
    pub(super) use super::ignored_state as stencil_ref;
    pub(super) use super::ignored_state as depth_bounds;
    pub(super) use super::ignored_state as targets;
    pub(super) use super::ignored_state as topology;
    pub(super) use super::ignored_state as vertex_buffers;
    pub(super) use super::ignored_state as viewports;
}

fn count_draw() {
    DRAWS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// Draws of the kinds the host does not run yet (indirect, mesh), and
/// dispatches, counted per frame for the log.
/// shortcut: dropped until their shaders translate (decision 0007).
#[cfg(not(windows))]
extern "system" fn draw(_: This) {
    count_draw();
}

/// `ExecuteIndirect(signature, max count, arguments, offset, count buffer,
/// offset)`. The title's signatures (title+0x2479466, 2026-11-24)
/// hold one argument each: draw (stride 16), indexed draw (20), dispatch
/// (12), mesh dispatch (12), and the console's single-pass dispatch, type
/// 105 (stride 12: the three group counts; its flags live in the
/// signature, the title passes none), run as a plain dispatch. They run
/// through the host's indirect execution (`State::execute_indirect`).
/// shortcut: signatures that change root arguments are dropped (logged
/// once per signature).
extern "system" fn execute_indirect(
    this: This,
    signature: This,
    max: u32,
    arguments: This,
    offset: u64,
    count: This,
    count_offset: u64,
) {
    count_draw();
    let Some((stride, args)) = crate::signature::layout(signature) else {
        #[cfg(windows)]
        if let Some(list) = host_list(this) {
            list.taint_queries();
        }
        return;
    };
    let address = crate::resource::buffer_bytes(arguments).map(|(p, _)| p as u64 + offset);
    let counter = crate::resource::buffer_bytes(count).map(|(p, _)| p as u64 + count_offset);
    let mut ran = false;
    #[cfg(windows)]
    if let ([[kind, ..]], Some(address)) = (args, address)
        && (count.is_null() || counter.is_some())
    {
        const DISPATCH: u32 = 2;
        const DISPATCH_SINGLE: u32 = 105;
        let kind = if *kind == DISPATCH_SINGLE { DISPATCH } else { *kind };
        with_state_on(host_list_held(this), this, |list, s| {
            ran = s.execute_indirect(list, (kind, stride, max), address, counter);
        });
    } else {
        #[cfg(all(windows, feature = "diagnostics"))]
        crate::pipeline::note_why(format!(
            "indirect signature {args:?}: arguments in a buffer {}, count in a buffer {}",
            address.is_some(),
            count.is_null() || counter.is_some()
        ));
    }
    if ran {
        return;
    }
    #[cfg(windows)]
    if let Some(list) = host_list(this) {
        list.taint_queries();
    }
    INDIRECT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    static SEEN: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if !seen.contains(&(signature as usize)) {
        seen.push(signature as usize);
        tracing::info!(
            stride,
            ?args,
            max,
            address = ?address.map(|a| format!("{a:#x}")),
            counted = !count.is_null(),
            "indirect execution dropped (first time for this signature)"
        );
    }
}

/// Indirect executions dropped since the last call.
pub(crate) fn take_indirect() -> u64 {
    INDIRECT.swap(0, std::sync::atomic::Ordering::Relaxed)
}
static INDIRECT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
fn count_dispatch() {
    DISPATCHES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}
#[cfg(not(windows))]
extern "system" fn dispatch(_: This) {
    count_dispatch();
}
static DRAWS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DISPATCHES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Draws (any kind, mesh and indirect included) and compute dispatches
/// recorded since the last call.
pub(crate) fn take_counts() -> (u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    (DRAWS.swap(0, Relaxed), DISPATCHES.swap(0, Relaxed))
}

/// A GPU wait for a memory value: the list's commands after it run when
/// the 32 or 64 bits at `address` compare as asked with `reference`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ValueWait {
    address: u64,
    comparison: u32,
    reference: u64,
    wide: bool,
}

impl ValueWait {
    /// Whether the memory holds what is waited for now.
    /// shortcut: the comparison codes are taken to be the comparison
    /// functions' (1 never .. 8 always, value against reference); one not
    /// known counts as met, and so does memory that is not mapped.
    ///
    /// The value is read through the kernel, which reports memory that is
    /// not there instead of faulting (as the copies of title memory are
    /// read, `crate::host::copy_mapped`). Asking Windows first whether the
    /// memory is committed (`VirtualQuery`) walks the page tables to the
    /// end of the region: the title keeps these values in a 1.1 GB
    /// allocation (0xd00000000), where one question took about 8 ms, and a
    /// queue asks at every submission and every signal, for each queue that
    /// stands at a wait (the title has five queues). That was
    /// 1.0-2.2 s of every cutscene frame on the thread that submits (runs
    /// 36-49: "between its submissions ... kernel"; 47 of 110 looks at
    /// that thread in run 49 found it in this question).
    /// `VICTORY_WAIT_ASK=1` asks first, as before.
    pub(crate) fn met(&self) -> bool {
        #[cfg(all(windows, feature = "diagnostics"))]
        let started = std::time::Instant::now();
        let met = self.holds();
        #[cfg(all(windows, feature = "diagnostics"))]
        {
            use crate::copystat::{C, add};
            add(C::WaitChecks, 1);
            add(C::WaitCheckNs, started.elapsed().as_nanos() as u64);
        }
        met
    }

    fn holds(&self) -> bool {
        let bytes = if self.wide { 8 } else { 4 };
        if self.address == 0 {
            return true;
        }
        static ASK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *ASK.get_or_init(|| std::env::var_os("VICTORY_WAIT_ASK").is_some_and(|v| v == "1"))
            && !crate::texture::committed(self.address as *const u8, bytes)
        {
            return true;
        }
        // The low `bytes` bytes; the rest stays zero.
        let mut raw = [0u8; 8];
        if !crate::host::read_into(self.address as *const u8, &mut raw[..bytes]) {
            return true;
        }
        self.holds_for(u64::from_le_bytes(raw))
    }

    /// Where the value waited for is: address and bytes.
    #[cfg(windows)]
    pub(crate) fn place(&self) -> (usize, usize) {
        (self.address as usize, if self.wide { 8 } else { 4 })
    }

    /// Whether the wait is met with `value` at its address (its low half
    /// for a 32-bit wait).
    pub(crate) fn holds_for(&self, value: u64) -> bool {
        let (value, reference) = if self.wide {
            (value, self.reference)
        } else {
            (value & 0xFFFF_FFFF, self.reference & 0xFFFF_FFFF)
        };
        match self.comparison {
            1 => false,
            2 => value < reference,
            3 => value == reference,
            4 => value <= reference,
            5 => value > reference,
            6 => value != reference,
            7 => value >= reference,
            _ => true,
        }
    }
}

/// The waits lists recorded since their last reset, by list.
static VALUE_WAITS: std::sync::Mutex<Vec<(usize, ValueWait)>> = std::sync::Mutex::new(Vec::new());
/// Lock-free fast-path flag so `reset`/`unmet_waits`/`waits_by_list` skip
/// locking `VALUE_WAITS` when `VICTORY_QUEUE_CUTS=1` keeps it empty.
static VALUE_WAITS_NONEMPTY: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// The waits of the submitted `lists` that are not met yet (taken from
/// them): what the console's GPU would stop at. The title orders work
/// between its queues this way (the title: the compute queue's
/// lighting passes wait for a value the graphics queue's depth pass writes
/// at the bottom of the pipe; run at once, they read a cleared depth
/// buffer and nothing was lit).
/// shortcut: a wait holds its whole list (and submission) back, not only
/// the commands after it.
pub(crate) fn unmet_waits(lists: &[This]) -> Vec<ValueWait> {
    if !VALUE_WAITS_NONEMPTY.load(std::sync::atomic::Ordering::Acquire) {
        return Vec::new();
    }
    let mut waits = VALUE_WAITS.lock().unwrap_or_else(|e| e.into_inner());
    let mut unmet = Vec::new();
    waits.retain(|&(list, wait)| {
        if !lists.iter().any(|&l| l as usize == list) {
            return true;
        }
        if !wait.met() {
            unmet.push(wait);
        }
        false
    });
    VALUE_WAITS_NONEMPTY.store(!waits.is_empty(), std::sync::atomic::Ordering::Release);
    unmet
}

/// The waits each of the submitted `lists` recorded (taken from them),
/// met or not, at the list's first place in the submission.
#[cfg(windows)]
pub(crate) fn waits_by_list(lists: &[This]) -> Vec<Vec<ValueWait>> {
    if !VALUE_WAITS_NONEMPTY.load(std::sync::atomic::Ordering::Acquire) {
        return vec![Vec::new(); lists.len()];
    }
    let mut waits = VALUE_WAITS.lock().unwrap_or_else(|e| e.into_inner());
    let mut by = vec![Vec::new(); lists.len()];
    waits.retain(|&(list, wait)| {
        match lists.iter().position(|&l| l as usize == list) {
            Some(i) => {
                by[i].push(wait);
                false
            }
            None => true,
        }
    });
    VALUE_WAITS_NONEMPTY.store(!waits.is_empty(), std::sync::atomic::Ordering::Release);
    by
}

fn wait_for(this: This, address: u64, comparison: u32, reference: u64, wide: bool) {
    let wait = ValueWait {
        address,
        comparison,
        reference,
        wide,
    };
    static SEEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if SEEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 12 {
        tracing::info!(
            address = format_args!("{address:#x}"),
            comparison,
            reference,
            wide,
            met = wait.met(),
            "a list waits for a memory value"
        );
    }
    #[cfg(all(windows, feature = "diagnostics"))]
    if let Some(host) = host_list(this) {
        crate::capture::op(std::ptr::from_ref(host) as usize, || {
            format!(
                "WAIT VALUE at {address:#x} comparison {comparison} reference {reference:#x} wide {wide} met {}",
                wait.met()
            )
        });
    }
    // The list is cut here, and the wait stands before what follows.
    #[cfg(windows)]
    if crate::queue::cuts() {
        cut(this, wait);
        return;
    }
    let mut waits = VALUE_WAITS.lock().unwrap_or_else(|e| e.into_inner());
    waits.push((this as usize, wait));
    VALUE_WAITS_NONEMPTY.store(true, std::sync::atomic::Ordering::Release);
}
extern "system" fn wait_value(this: This, address: u64, comparison: u32, reference: u64) {
    wait_for(this, address, comparison, reference, false);
}
extern "system" fn wait_value64(this: This, address: u64, comparison: u32, reference: u64) {
    wait_for(this, address, comparison, reference, true);
}

/// Standard D3D12 Enhanced Barriers group descriptor as passed by the title.
#[repr(C)]
#[derive(Clone, Copy)]
struct TitleBarrierGroup {
    kind: u32,
    num: u32,
    ptr: *const u8,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct TitleGlobalBarrier {
    sync_before: u32,
    sync_after: u32,
    access_before: u32,
    access_after: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct TitleBufferBarrier {
    sync_before: u32,
    sync_after: u32,
    access_before: u32,
    access_after: u32,
    resource: This,
    offset: u64,
    size: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct TitleTextureBarrier {
    sync_before: u32,
    sync_after: u32,
    access_before: u32,
    access_after: u32,
    layout_before: u32,
    layout_after: u32,
    resource: This,
    subresources: [u32; 6],
    flags: u32,
}

#[cfg(windows)]
const _: () = {
    use windows::Win32::Graphics::Direct3D12::*;
    assert!(size_of::<TitleBarrierGroup>() == size_of::<D3D12_BARRIER_GROUP>());
    assert!(size_of::<TitleGlobalBarrier>() == size_of::<D3D12_GLOBAL_BARRIER>());
    assert!(size_of::<TitleBufferBarrier>() == size_of::<D3D12_BUFFER_BARRIER>());
    assert!(size_of::<TitleTextureBarrier>() == size_of::<D3D12_TEXTURE_BARRIER>());
};

/// Compact narrowed barrier record carried across the thin recording tape.
/// `kind`: 0 = global, 1 = texture UAV, 2 = buffer.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct CompactBarrier {
    kind: u32,
    sync_before: u32,
    sync_after: u32,
    access_before: u32,
    access_after: u32,
    _pad: u32,
    resource: This,
}

pub(crate) enum PackedGroups {
    Skip,
    Global,
    Narrow(Vec<CompactBarrier>),
}

const BARRIER_ACCESS_COMMON: u32 = 0;
const BARRIER_ACCESS_NO_ACCESS: u32 = 0x8000_0000;
const BARRIER_ACCESS_SHADER_RESOURCE: u32 = 0x80;
const BARRIER_ACCESS_INDIRECT_ARGUMENT: u32 = 0x200;
const BARRIER_ACCESS_CONSTANT_BUFFER: u32 = 0x2;
const BARRIER_SYNC_COMPUTE_SHADING: u32 = 0x80;
const BARRIER_SYNC_EXECUTE_INDIRECT: u32 = 0x800;

/// Whether narrowed Enhanced Barriers preserve exact D3D12 `AccessBefore`/`AccessAfter`
/// masks instead of `COMMON -> COMMON` (opt-in via `VICTORY_NARROW_ACCESS=1`; off by
/// default because host-injected `CopyResource` / `VICTORY_AMBIENT` / legacy texture
/// transitions require `COMMON -> COMMON` cache coherence across domains).
fn narrow_access() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_NARROW_ACCESS").is_some_and(|v| v == "1"))
}

/// Bitmask of standard PC `D3D12_BARRIER_ACCESS` bits compatible with `sync`
/// according to `d3d12core.dll` Enhanced Barrier validation rules.
fn allowed_access_for_sync(sync: u32) -> u32 {
    const ALL_KNOWN: u32 = 0x0001_FFFF;
    if sync & 0x1 != 0 {
        return ALL_KNOWN; // SYNC_ALL
    }
    let mut allowed = 0u32;
    if sync & 0x2 != 0 {
        // SYNC_DRAW: VB|CBV|IB|RTV|UAV|DSV_W|DSV_R|SRV|SO|SHADING_RATE
        allowed |= 0x0001_01FF;
    }
    if sync & 0x4 != 0 {
        allowed |= 0x4; // SYNC_INDEX_INPUT -> IB
    }
    if sync & 0x8 != 0 {
        // SYNC_VERTEX_SHADING: VB|CBV|UAV|SRV|SO
        allowed |= 0x0193;
    }
    if sync & 0x10 != 0 {
        // SYNC_PIXEL_SHADING: CBV|UAV|SRV|SHADING_RATE
        allowed |= 0x0001_0092;
    }
    if sync & 0x20 != 0 {
        // SYNC_DEPTH_STENCIL: DSV_W|DSV_R
        allowed |= 0x60;
    }
    if sync & 0x40 != 0 {
        // SYNC_RENDER_TARGET: RTV
        allowed |= 0x8;
    }
    if sync & (0x80 | 0x100) != 0 {
        // SYNC_COMPUTE_SHADING | SYNC_RAYTRACING: CBV|UAV|SRV|RT_AS_R
        allowed |= 0x4092;
    }
    if sync & 0x200 != 0 {
        // SYNC_COPY: COPY_DEST|COPY_SOURCE
        allowed |= 0xC00;
    }
    if sync & 0x400 != 0 {
        // SYNC_RESOLVE: RESOLVE_DEST|RESOLVE_SOURCE
        allowed |= 0x3000;
    }
    if sync & 0x800 != 0 {
        // SYNC_EXECUTE_INDIRECT: INDIRECT_ARGUMENT
        allowed |= 0x200;
    }
    if sync & 0x1000 != 0 {
        // SYNC_ALL_SHADING: VB|CBV|UAV|SRV|SO|RT_AS_R|SHADING_RATE
        allowed |= 0x0001_4193;
    }
    if sync & 0x2000 != 0 {
        // SYNC_NON_PIXEL_SHADING: VB|CBV|UAV|SRV|SO|RT_AS_R
        allowed |= 0x4193;
    }
    if sync & (0x4000 | 0x8000) != 0 {
        // SYNC_EMIT_RT_POSTBUILD | SYNC_CLEAR_UAV: UAV
        allowed |= 0x10;
    }
    if sync & 0x0080_0000 != 0 {
        // SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE (0x0080_0000): UAV|SRV|RT_AS_R|RT_AS_W
        allowed |= 0xC090;
    }
    if sync & 0x0100_0000 != 0 {
        // SYNC_COPY_RAYTRACING_ACCELERATION_STRUCTURE (0x0100_0000): RT_AS_R|RT_AS_W
        allowed |= 0xC000;
    }
    allowed
}

/// Sanitizes `(sync_before, sync_after, access_before, access_after)` into valid
/// host Enhanced Barrier sync and access masks verified against `d3d12core.dll`:
/// - Pure WAR (`read -> write`) and `NO_ACCESS -> *` become zero-cache-flush
///   execution barriers (`NO_ACCESS -> NO_ACCESS`).
/// - Indirect-argument reads also include `SYNC_COMPUTE_SHADING` + `SHADER_RESOURCE`
///   because host indirect clamping reads title argument buffers in compute.
/// - `D3D12_GLOBAL_BARRIER` forbids `DEPTH_STENCIL_WRITE` in `AccessBefore` and
///   requires `AccessAfter == COMMON` whenever `AccessBefore == COMMON`.
/// - `D3D12_BUFFER_BARRIER` on ordinary UAV shadow buffers excludes `RT_AS_*` bits.
/// - `SYNC_CLEAR_UNORDERED_ACCESS_VIEW (0x8000)` forbids `COMMON` and `NO_ACCESS`,
///   so non-UAV barriers with `0x8000` widen that sync to `SYNC_ALL (1)`.
/// - Any unknown or sync-incompatible access mask safely falls back to `COMMON (0)`.
fn sanitize_barrier(
    sync_before: u32,
    sync_after: u32,
    access_before: u32,
    access_after: u32,
    is_buffer: bool,
) -> (u32, u32, u32, u32) {
    const KNOWN_GLOBAL: u32 = 0x0001_FFFF;
    // Ordinary UAV buffer-valid PC accesses: VB|CBV|IB|UAV|SRV|SO|INDIRECT|COPY_D|COPY_S
    // (excludes RT_AS_READ/RT_AS_WRITE which d3d12core rejects on non-AS buffers).
    const KNOWN_BUFFER: u32 = 0x0000_0F97;
    const WRITE_GLOBAL: u32 = 0x8 | 0x10 | 0x20 | 0x100 | 0x400 | 0x1000 | 0x8000;
    const WRITE_BUFFER: u32 = 0x10 | 0x100 | 0x400;
    // Strictly write-only (never read-modify-write) accesses safe for zero-flush
    // execution-only WAR (`NO_ACCESS -> NO_ACCESS`): excludes RTV (alpha blend
    // reads), DSV_WRITE (Z-test reads), and UAV (shader reads/atomics/histograms).
    const PURE_WRITE_GLOBAL: u32 = 0x100 | 0x400 | 0x1000;
    const PURE_WRITE_BUFFER: u32 = 0x100 | 0x400;
    const SHADING_SYNC: u32 = 0x1 | 0x2 | 0x8 | 0x10 | 0x80 | 0x100 | 0x1000 | 0x2000;
    const ACCESS_UAV: u32 = 0x10;
    const ACCESS_DSV_WRITE: u32 = 0x20;
    const SYNC_CLEAR_UAV: u32 = 0x8000;

    let mut sb = safe_sync(sync_before);
    let mut sa = safe_sync(sync_after);
    let known = if is_buffer { KNOWN_BUFFER } else { KNOWN_GLOBAL };
    let write_mask = if is_buffer { WRITE_BUFFER } else { WRITE_GLOBAL };
    let pure_write_mask = if is_buffer { PURE_WRITE_BUFFER } else { PURE_WRITE_GLOBAL };

    // Pure WAR execution-only barrier: prior stage ONLY read (concrete non-empty
    // read-only access mask, NEVER `COMMON` and NEVER `NO_ACCESS` which may be
    // a split/layout transition needing cache flush/invalidation) and next stage
    // ONLY performs write-only transfers (COPY_DEST / RESOLVE_DEST / STREAM_OUT;
    // never RTV/DSV_WRITE/UAV which can read-modify-write).
    if access_before != BARRIER_ACCESS_COMMON
        && access_before != BARRIER_ACCESS_NO_ACCESS
        && (access_before & !known) == 0
        && (access_before & write_mask) == 0
        && access_after != BARRIER_ACCESS_COMMON
        && access_after != BARRIER_ACCESS_NO_ACCESS
        && (access_after & !known) == 0
        && (access_after & pure_write_mask) != 0
        && (access_after & !pure_write_mask) == 0
    {
        if (sb & SYNC_CLEAR_UAV) != 0 || (sb & 1) != 0 {
            sb = 1;
        }
        if (sa & SYNC_CLEAR_UAV) != 0 || (sa & 1) != 0 {
            sa = 1;
        }
        return (sb, sa, BARRIER_ACCESS_NO_ACCESS, BARRIER_ACCESS_NO_ACCESS);
    }

    // `AccessBefore == NO_ACCESS` (layout transition, discard, or split-barrier
    // second half) must NOT drop `AccessAfter` cache invalidation; widen safely
    // to `COMMON -> COMMON` (valid on every sync combination on d3d12core).
    if access_before == BARRIER_ACCESS_NO_ACCESS {
        if (sb & SYNC_CLEAR_UAV) != 0 || (sb & 1) != 0 {
            sb = 1;
        }
        if (sa & SYNC_CLEAR_UAV) != 0 || (sa & 1) != 0 {
            sa = 1;
        }
        return (sb, sa, BARRIER_ACCESS_COMMON, BARRIER_ACCESS_COMMON);
    }

    let clean = |sync: u32, access: u32| -> u32 {
        if access == BARRIER_ACCESS_COMMON || access == BARRIER_ACCESS_NO_ACCESS {
            return access;
        }
        if (access & !known) != 0 {
            return BARRIER_ACCESS_COMMON;
        }
        if (access & !allowed_access_for_sync(sync)) != 0 {
            return BARRIER_ACCESS_COMMON;
        }
        access
    };

    let mut ab = clean(sb, access_before);
    let mut aa = clean(sa, access_after);

    if aa != BARRIER_ACCESS_NO_ACCESS && aa != BARRIER_ACCESS_COMMON {
        // Host indirect clamping reads title argument buffers via compute SRV.
        // Never OR another sync bit into `SYNC_ALL (1)`.
        if (sa & BARRIER_SYNC_EXECUTE_INDIRECT) != 0 || (aa & BARRIER_ACCESS_INDIRECT_ARGUMENT) != 0 {
            if (sa & 1) == 0 {
                sa |= BARRIER_SYNC_COMPUTE_SHADING;
            }
            aa |= BARRIER_ACCESS_SHADER_RESOURCE;
        }
        // Translated shaders may read root constant buffers as raw SRVs when a shading sync is present.
        if (aa & BARRIER_ACCESS_CONSTANT_BUFFER) != 0 && (sa & SHADING_SYNC) != 0 {
            aa |= BARRIER_ACCESS_SHADER_RESOURCE;
        }
        if (aa & !allowed_access_for_sync(sa)) != 0 {
            aa = BARRIER_ACCESS_COMMON;
        }
    }

    if !is_buffer {
        // Debug Layer ID 1331: a `D3D12_GLOBAL_BARRIER` changes no texture's
        // layout, so its access pair must fit a single direct-queue texture
        // layout (`global_takes`) and must not use asymmetric `NO_ACCESS`.
        // Also keep `DEPTH_STENCIL_WRITE` out of `AccessBefore` when paired
        // with incompatible accesses.
        if (ab != BARRIER_ACCESS_NO_ACCESS && (ab & ACCESS_DSV_WRITE) != 0 && aa != ACCESS_DSV_WRITE && aa != 0x40)
            || !global_takes(ab, aa)
        {
            ab = BARRIER_ACCESS_COMMON;
            aa = BARRIER_ACCESS_COMMON;
        }
    }

    // `SYNC_CLEAR_UNORDERED_ACCESS_VIEW` only accepts `ACCESS_UNORDERED_ACCESS`.
    if (sb & SYNC_CLEAR_UAV) != 0 && (ab == BARRIER_ACCESS_COMMON || ab == BARRIER_ACCESS_NO_ACCESS || (ab & !ACCESS_UAV) != 0) {
        sb = 1;
    }
    if (sa & SYNC_CLEAR_UAV) != 0 && (aa == BARRIER_ACCESS_COMMON || aa == BARRIER_ACCESS_NO_ACCESS || (aa & !ACCESS_UAV) != 0) {
        sa = 1;
    }
    // Enhanced Barrier spec: `SYNC_ALL (1)` must stand alone, never OR'd with other bits.
    if (sb & 1) != 0 {
        sb = 1;
    }
    if (sa & 1) != 0 {
        sa = 1;
    }

    (sb, sa, ab, aa)
}

/// Maximal direct-queue texture layout access masks (DirectX-Specs
/// `D3D12EnhancedBarriers.md`, "Layout Access Compatibility"):
/// `COMMON` (SRV|COPY_DEST|COPY_SOURCE|UAV), `GENERIC_READ`
/// (SRV|COPY_SOURCE|DSV_READ|RESOLVE_SOURCE|SHADING_RATE_SOURCE),
/// `RENDER_TARGET`, `DEPTH_STENCIL_WRITE` (DSV_WRITE|DSV_READ), `RESOLVE_DEST`.
///
/// Ported from `larp-main/crates/larp-gpu/src/barriers.rs` (GPL-3.0-or-later).
const GLOBAL_LAYOUTS: [u32; 5] = [
    0x80 | 0x400 | 0x800 | 0x10,
    0x80 | 0x800 | 0x40 | 0x2000 | 0x10000,
    0x8,
    0x20 | 0x40,
    0x1000,
];

/// Whether D3D12 accepts `(before, after)` as `D3D12_GLOBAL_BARRIER` accesses
/// (Debug Layer ID 1331 layout-compatibility + `NO_ACCESS` rules).
fn global_takes(before: u32, after: u32) -> bool {
    if before == BARRIER_ACCESS_NO_ACCESS || after == BARRIER_ACCESS_NO_ACCESS {
        return false;
    }
    if before == BARRIER_ACCESS_COMMON {
        return after == BARRIER_ACCESS_COMMON;
    }
    let all_textures = GLOBAL_LAYOUTS.iter().fold(0, |all, &l| all | l);
    if after == BARRIER_ACCESS_COMMON {
        return (before & all_textures) & !GLOBAL_LAYOUTS[0] == 0;
    }
    let textures = (before | after) & all_textures;
    GLOBAL_LAYOUTS.iter().any(|&layout| textures & !layout == 0)
}

/// Whether global barrier `a` enforces every sync and cache-visibility edge of
/// global barrier `b` (`larp-main/crates/larp-gpu/src/barriers.rs` `Global::subsumes`).
fn global_subsumes(a: (u32, u32, u32, u32), b: (u32, u32, u32, u32)) -> bool {
    let sync_cov = |x: u32, y: u32| (x & 1 != 0) || (y & !x) == 0;
    let access_cov = |x: u32, y: u32| {
        if x == BARRIER_ACCESS_COMMON {
            true
        } else if y == BARRIER_ACCESS_COMMON {
            false
        } else if y == BARRIER_ACCESS_NO_ACCESS {
            true
        } else if x == BARRIER_ACCESS_NO_ACCESS {
            false
        } else {
            (y & !x) == 0
        }
    };
    sync_cov(a.0, b.0) && sync_cov(a.1, b.1) && access_cov(a.2, b.2) && access_cov(a.3, b.3)
}

/// Combines two sanitized access masks sharing the same sync scope.
/// `COMMON (0)` subsumes everything; any concrete access mask subsumes `NO_ACCESS`.
fn merge_access(a: u32, b: u32) -> u32 {
    if a == BARRIER_ACCESS_COMMON || b == BARRIER_ACCESS_COMMON {
        BARRIER_ACCESS_COMMON
    } else if a == BARRIER_ACCESS_NO_ACCESS {
        b
    } else if b == BARRIER_ACCESS_NO_ACCESS {
        a
    } else {
        a | b
    }
}

/// Whether a legacy buffer state transition involves a write state or `COMMON`
/// and therefore needs an ordering barrier on the host.
fn buffer_transition_needs_uav(before: u32, after: u32) -> bool {
    // COMMON (0), UNORDERED_ACCESS (0x8), STREAM_OUT (0x100), COPY_DEST (0x400).
    const WRITE_STATES: u32 = 0x8 | 0x100 | 0x400;
    before == 0 || after == 0 || ((before | after) & WRITE_STATES) != 0
}

/// Whether console pipeline-sync flush flags include color/depth block flushes,
/// shader execution waits, full-GPU idle, or shader cache writeback/invalidation
/// that require a host barrier. Pure front-end/PFP/KCache flushes do not.
fn sync_flags_need_uav(flags: u32) -> bool {
    // Color/depth block & metadata flushes (0x3F), shader partial flushes
    // (CS/VS/PS), full idle, and L1/L2 texture/shader cache writeback/invalidate bits.
    const SYNC_MASK: u32 = 0x0000_003F
        | 0x0002_0000
        | 0x0010_0000
        | 0x0100_0000
        | 0x0020_0000
        | 0x0000_0800
        | 0x0000_1000
        | 0x0000_2000
        | 0x0004_0000
        | 0x0040_0000
        | 0x0080_0000;
    flags == 0 || (flags & SYNC_MASK) != 0
}

/// Masks a title `D3D12_BARRIER_SYNC` bitfield to valid non-split PC sync bits,
/// falling back to `SYNC_ALL (1)` if unknown bits remain or the result is empty.
fn safe_sync(bits: u32) -> u32 {
    const KNOWN: u32 = 0x0180_FFFF;
    let masked = bits & KNOWN;
    if masked == 0 || (masked & 1) != 0 || (bits & !KNOWN & !0x8000_0000) != 0 {
        1
    } else {
        masked
    }
}

fn global_barrier_needs_host(sync_before: u32, sync_after: u32, access_before: u32, access_after: u32) -> bool {
    const NO_ACCESS: u32 = 0x8000_0000;
    // Any write access: RTV, UAV, DSV_WRITE, STREAM_OUT, COPY_DEST, RESOLVE_DEST, RT_AS_WRITE.
    const WRITE_ACCESS: u32 = 0x8 | 0x10 | 0x20 | 0x100 | 0x400 | 0x1000 | 0x8000;
    if sync_before == 0 || sync_after == 0 {
        return false;
    }
    // Keep COMMON (0), NO_ACCESS execution/flush barriers, and any RAW/WAR/WAW write access.
    access_before == 0
        || access_after == 0
        || access_before == NO_ACCESS
        || access_after == NO_ACCESS
        || ((access_before | access_after) & WRITE_ACCESS) != 0
}

fn buffer_barrier_needs_host(sync_before: u32, sync_after: u32, access_before: u32, access_after: u32) -> bool {
    const NO_ACCESS: u32 = 0x8000_0000;
    // Buffer write accesses: UAV, STREAM_OUT, COPY_DEST, RT_AS_WRITE.
    const WRITE_ACCESS: u32 = 0x10 | 0x100 | 0x400 | 0x8000;
    if sync_before == 0 || sync_after == 0 {
        return false;
    }
    // Keep COMMON (0), NO_ACCESS execution/flush barriers, and any RAW/WAR/WAW write access.
    access_before == 0
        || access_after == 0
        || access_before == NO_ACCESS
        || access_after == NO_ACCESS
        || ((access_before | access_after) & WRITE_ACCESS) != 0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TextureBarrierKind {
    Skip,
    UavOnly,
    ScopedGlobal,
}

fn classify_texture_barrier(
    sync_before: u32,
    sync_after: u32,
    access_before: u32,
    access_after: u32,
) -> TextureBarrierKind {
    const NO_ACCESS: u32 = 0x8000_0000;
    const UAV_ACCESS: u32 = 0x10;
    // Non-UAV texture writes: RTV, DSV_WRITE, COPY_DEST, RESOLVE_DEST.
    const NON_UAV_WRITE: u32 = 0x8 | 0x20 | 0x400 | 0x1000;
    if sync_before == 0 || sync_after == 0 {
        return TextureBarrierKind::Skip;
    }
    if access_before == NO_ACCESS
        || access_after == NO_ACCESS
        || access_before == 0
        || access_after == 0
        || ((access_before | access_after) & NON_UAV_WRITE) != 0
    {
        return TextureBarrierKind::ScopedGlobal;
    }
    if access_before == UAV_ACCESS && access_after == UAV_ACCESS {
        return TextureBarrierKind::UavOnly;
    }
    if ((access_before | access_after) & UAV_ACCESS) != 0 {
        // UAV <-> SRV / other read accesses need a full stage/cache barrier,
        // not a legacy UAV-only barrier (especially for bindless SRV reads).
        return TextureBarrierKind::ScopedGlobal;
    }
    TextureBarrierKind::Skip
}

fn push_scoped_global(
    out: &mut Vec<CompactBarrier>,
    sync_before: u32,
    sync_after: u32,
    access_before: u32,
    access_after: u32,
) {
    let cand = sanitize_barrier(sync_before, sync_after, access_before, access_after, false);
    if out.iter().any(|c| {
        c.kind == 0
            && global_subsumes(
                (c.sync_before, c.sync_after, c.access_before, c.access_after),
                cand,
            )
    }) {
        return;
    }
    out.retain(|c| {
        c.kind != 0
            || !global_subsumes(
                cand,
                (c.sync_before, c.sync_after, c.access_before, c.access_after),
            )
    });
    out.push(CompactBarrier {
        kind: 0,
        sync_before: cand.0,
        sync_after: cand.1,
        access_before: cand.2,
        access_after: cand.3,
        _pad: 0,
        resource: std::ptr::null(),
    });
}

/// Whether strictly write-only pure-WAR (`COPY_DEST`/`RESOLVE_DEST`/`STREAM_OUT`)
/// execution-only Enhanced Barriers keep `NO_ACCESS -> NO_ACCESS` instead of
/// widening to `COMMON -> COMMON` (opt-in via `VICTORY_NARROW_WAR=1`; off by default).
pub(crate) fn narrow_war() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_NARROW_WAR").is_some_and(|v| v == "1"))
}

/// Whether Enhanced `D3D12_TEXTURE_BARRIER` transitions narrow onto `HostList`'s
/// per-texture legacy state tracker instead of `D3D12_GLOBAL_BARRIER`
/// (on by default; `VICTORY_NARROW_TEX=0` forces global fallback).
fn narrow_tex() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_NARROW_TEX").is_none_or(|v| v != "0"))
}

/// Maps a concrete Enhanced Barrier access mask on a texture to the
/// equivalent legacy `D3D12_RESOURCE_STATES` bitmask, or `None` for `COMMON`,
/// `NO_ACCESS`, or unmapped combinations.
fn enhanced_access_to_legacy_tex_state(access: u32) -> Option<u32> {
    match access {
        0x8 => Some(0x4),                  // RENDER_TARGET
        0x10 => Some(0x8),                 // UNORDERED_ACCESS
        0x20 => Some(0x10),                // DEPTH_STENCIL_WRITE
        0x40 => Some(0x20),                // DEPTH_STENCIL_READ
        0x80 => Some(0x40 | 0x80),         // SHADER_RESOURCE (NON_PIXEL | PIXEL)
        0xC0 => Some(0x20 | 0x40 | 0x80),  // DEPTH_STENCIL_READ | SHADER_RESOURCE
        0x400 => Some(0x400),              // COPY_DEST
        0x800 => Some(0x800),              // COPY_SOURCE
        0x1000 => Some(0x1000),            // RESOLVE_DEST
        0x2000 => Some(0x2000),            // RESOLVE_SOURCE
        _ => None,
    }
}

/// Classifies an enhanced `Barrier()` call while the title's `groups` pointer
/// is live on the calling thread, returning compact records for replay or
/// indicating that the call can be skipped or needs a global fallback.
pub(crate) fn pack_barrier_groups(count: u32, groups: *const u8) -> PackedGroups {
    pack_barrier_groups_with(count, groups, narrow_tex())
}

fn pack_barrier_groups_with(count: u32, groups: *const u8, use_narrow_tex: bool) -> PackedGroups {
    if count == 0 {
        return PackedGroups::Skip;
    }
    if groups.is_null() || count > 256 {
        return PackedGroups::Global;
    }
    let mut out = Vec::new();
    let group_ptr = groups.cast::<TitleBarrierGroup>();
    for g in 0..count as usize {
        // SAFETY: title passed `count` barrier groups (`count <= 256`, non-null).
        let group = unsafe { group_ptr.add(g).read_unaligned() };
        if group.num == 0 {
            continue;
        }
        if group.ptr.is_null() || group.num > 4096 {
            return PackedGroups::Global;
        }
        match group.kind {
            0 => {
                let p = group.ptr.cast::<TitleGlobalBarrier>();
                for i in 0..group.num as usize {
                    // SAFETY: title passed `group.num` global barriers (`<= 4096`, non-null).
                    let b = unsafe { p.add(i).read_unaligned() };
                    if global_barrier_needs_host(b.sync_before, b.sync_after, b.access_before, b.access_after) {
                        push_scoped_global(
                            &mut out,
                            b.sync_before,
                            b.sync_after,
                            b.access_before,
                            b.access_after,
                        );
                    }
                }
            }
            1 => {
                let p = group.ptr.cast::<TitleTextureBarrier>();
                for i in 0..group.num as usize {
                    // SAFETY: title passed `group.num` texture barriers (`<= 4096`, non-null).
                    let b = unsafe { p.add(i).read_unaligned() };
                    match classify_texture_barrier(b.sync_before, b.sync_after, b.access_before, b.access_after) {
                        TextureBarrierKind::Skip => {}
                        TextureBarrierKind::ScopedGlobal => {
                            if use_narrow_tex
                                && !b.resource.is_null()
                                && b.flags <= 1
                                && enhanced_access_to_legacy_tex_state(b.access_before).is_some()
                                && enhanced_access_to_legacy_tex_state(b.access_after).is_some()
                            {
                                let whole = b.subresources[0] == u32::MAX && b.subresources[1] == 0;
                                out.push(CompactBarrier {
                                    kind: 3,
                                    sync_before: b.sync_before,
                                    sync_after: b.sync_after,
                                    access_before: b.access_before,
                                    access_after: b.access_after,
                                    _pad: u32::from(whole),
                                    resource: b.resource,
                                });
                            } else {
                                push_scoped_global(
                                    &mut out,
                                    b.sync_before,
                                    b.sync_after,
                                    b.access_before,
                                    b.access_after,
                                );
                            }
                        }
                        TextureBarrierKind::UavOnly => {
                            if b.resource.is_null() {
                                push_scoped_global(
                                    &mut out,
                                    b.sync_before,
                                    b.sync_after,
                                    b.access_before,
                                    b.access_after,
                                );
                            } else {
                                out.push(CompactBarrier {
                                    kind: 1,
                                    sync_before: safe_sync(b.sync_before),
                                    sync_after: safe_sync(b.sync_after),
                                    access_before: 0x10,
                                    access_after: 0x10,
                                    _pad: 0,
                                    resource: b.resource,
                                });
                            }
                        }
                    }
                }
            }
            2 => {
                let p = group.ptr.cast::<TitleBufferBarrier>();
                for i in 0..group.num as usize {
                    // SAFETY: title passed `group.num` buffer barriers (`<= 4096`, non-null).
                    let b = unsafe { p.add(i).read_unaligned() };
                    if buffer_barrier_needs_host(b.sync_before, b.sync_after, b.access_before, b.access_after) {
                        if b.resource.is_null() {
                            return PackedGroups::Global;
                        }
                        let (sb, sa, ab, aa) = sanitize_barrier(
                            b.sync_before,
                            b.sync_after,
                            b.access_before,
                            b.access_after,
                            true,
                        );
                        out.push(CompactBarrier {
                            kind: 2,
                            sync_before: sb,
                            sync_after: sa,
                            access_before: ab,
                            access_after: aa,
                            _pad: 0,
                            resource: b.resource,
                        });
                    }
                }
            }
            _ => return PackedGroups::Global,
        }
    }
    if out.is_empty() {
        PackedGroups::Skip
    } else {
        PackedGroups::Narrow(out)
    }
}

/// Mode for narrowing `kind == 2` (`D3D12_BUFFER_BARRIER`) access masks in
/// [`replay_narrow_barrier_groups`] (`VICTORY_NARROW_UAV_BUF`):
/// - `UavOnly` (default / `1` / `uav`): narrows pure `UAV -> UAV (0x10 -> 0x10)`
///   and pure-WAR execution-only `NO_ACCESS -> NO_ACCESS` buffer barriers
///   (widening write-to-read buffer transitions to `COMMON` so bindless
///   CBV/SRV/exposure reads always see coherent cache).
/// - `AllSafe` (`all`, opt-in experimental): keeps all concrete sanitized
///   non-`COMMON` buffer access masks and `NO_ACCESS -> NO_ACCESS` WAR barriers.
/// - `Off` (`0`): widens all non-`VICTORY_NARROW_ACCESS` buffer barriers to `COMMON`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NarrowBufMode {
    Off,
    UavOnly,
    AllSafe,
}

fn parse_narrow_buf_mode(val: Option<&str>) -> NarrowBufMode {
    match val {
        Some("0") => NarrowBufMode::Off,
        Some("all") => NarrowBufMode::AllSafe,
        _ => NarrowBufMode::UavOnly,
    }
}

fn narrow_buf_mode() -> NarrowBufMode {
    static MODE: std::sync::OnceLock<NarrowBufMode> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| parse_narrow_buf_mode(std::env::var("VICTORY_NARROW_UAV_BUF").ok().as_deref()))
}

/// Computes `(sync_before, sync_after, access_before, access_after)` for a
/// `kind == 2` (`D3D12_BUFFER_BARRIER`) entry in [`replay_narrow_barrier_groups`].
fn resolve_buffer_barrier(
    b: CompactBarrier,
    exact_access: bool,
    mode: NarrowBufMode,
) -> (u32, u32, u32, u32) {
    resolve_buffer_barrier_with(b, exact_access, mode, narrow_war())
}

fn resolve_buffer_barrier_with(
    b: CompactBarrier,
    exact_access: bool,
    mode: NarrowBufMode,
    keep_war: bool,
) -> (u32, u32, u32, u32) {
    const ACCESS_UAV: u32 = 0x10;
    const ACCESS_VB_IB_IND: u32 = 0x1 | 0x4 | 0x200; // VB | IB | INDIRECT_ARGUMENT
    const ACCESS_BUF_READ: u32 = 0x1 | 0x2 | 0x4 | 0x80 | 0x200; // VB|CBV|IB|SRV|INDIRECT
    const SYNC_NON_PIXEL_SHADING: u32 = 0x2000;
    let safe_common_sync = |sync: u32| -> u32 {
        if (sync & 0x8000) != 0 { 1 } else { sync }
    };
    if exact_access {
        return (b.sync_before, b.sync_after, b.access_before, b.access_after);
    }
    match mode {
        NarrowBufMode::Off => (
            safe_common_sync(b.sync_before),
            safe_common_sync(b.sync_after),
            BARRIER_ACCESS_COMMON,
            BARRIER_ACCESS_COMMON,
        ),
        NarrowBufMode::UavOnly => {
            if b.access_before == ACCESS_UAV && b.access_after == ACCESS_UAV {
                (b.sync_before, b.sync_after, ACCESS_UAV, ACCESS_UAV)
            } else if keep_war
                && b.access_before == BARRIER_ACCESS_NO_ACCESS
                && b.access_after == BARRIER_ACCESS_NO_ACCESS
            {
                (
                    b.sync_before,
                    b.sync_after,
                    BARRIER_ACCESS_NO_ACCESS,
                    BARRIER_ACCESS_NO_ACCESS,
                )
            } else {
                (
                    safe_common_sync(b.sync_before),
                    safe_common_sync(b.sync_after),
                    BARRIER_ACCESS_COMMON,
                    BARRIER_ACCESS_COMMON,
                )
            }
        }
        NarrowBufMode::AllSafe => {
            if b.access_before == BARRIER_ACCESS_NO_ACCESS
                && b.access_after == BARRIER_ACCESS_NO_ACCESS
            {
                (
                    b.sync_before,
                    b.sync_after,
                    BARRIER_ACCESS_NO_ACCESS,
                    BARRIER_ACCESS_NO_ACCESS,
                )
            } else if b.access_before != BARRIER_ACCESS_COMMON
                && b.access_before != BARRIER_ACCESS_NO_ACCESS
                && b.access_after != BARRIER_ACCESS_COMMON
                && b.access_after != BARRIER_ACCESS_NO_ACCESS
            {
                let mut sa = b.sync_after;
                let mut aa = b.access_after;
                if (aa & ACCESS_BUF_READ) != 0 {
                    // Translated mesh/compute shaders may read VB/IB/CBV buffers
                    // through bindless `ByteAddressBuffer` SRVs, and our batched
                    // indirect clamp compute shader reads `INDIRECT_ARGUMENT`
                    // buffers via SRV: ensure non-pixel sync & SRV L1 invalidation.
                    if (aa & ACCESS_VB_IB_IND) != 0
                        && (allowed_access_for_sync(sa) & BARRIER_ACCESS_SHADER_RESOURCE) == 0
                    {
                        sa |= SYNC_NON_PIXEL_SHADING;
                    }
                    if (allowed_access_for_sync(sa) & BARRIER_ACCESS_SHADER_RESOURCE) != 0 {
                        aa |= BARRIER_ACCESS_SHADER_RESOURCE;
                    }
                }
                (b.sync_before, sa, b.access_before, aa)
            } else {
                (
                    safe_common_sync(b.sync_before),
                    safe_common_sync(b.sync_after),
                    BARRIER_ACCESS_COMMON,
                    BARRIER_ACCESS_COMMON,
                )
            }
        }
    }
}

/// Whether D3D12 Enhanced Barrier sync mask `superset` covers every pipeline
/// stage named in `subset`.
fn sync_covers(superset: u32, subset: u32) -> bool {
    const ALL: u32 = 0x1;
    const DRAW: u32 = 0x2;
    const ALL_SHADING: u32 = 0x1000;
    const NON_PIXEL: u32 = 0x2000;
    // DRAW covers INDEX_INPUT | VERTEX_SHADING | PIXEL_SHADING | DEPTH_STENCIL | RENDER_TARGET.
    const DRAW_BITS: u32 = 0x2 | 0x4 | 0x8 | 0x10 | 0x20 | 0x40;
    // ALL_SHADING covers VS | PS | CS | RT | ALL_SHADING | NON_PIXEL (NOT DRAW/RT/DS/II).
    const SHADING_BITS: u32 = 0x8 | 0x10 | 0x80 | 0x100 | 0x1000 | 0x2000;
    // NON_PIXEL covers VS | CS | RT | NON_PIXEL (NOT DRAW, NOT PIXEL_SHADING).
    const NON_PIXEL_BITS: u32 = 0x8 | 0x80 | 0x100 | 0x2000;
    if superset & ALL != 0 {
        return true;
    }
    let mut expanded = superset;
    if expanded & DRAW != 0 {
        expanded |= DRAW_BITS;
    }
    if expanded & ALL_SHADING != 0 {
        expanded |= SHADING_BITS;
    }
    if expanded & NON_PIXEL != 0 {
        expanded |= NON_PIXEL_BITS;
    }
    (expanded & subset) == subset
}

/// Scratch vectors reused by [`replay_narrow_barrier_groups`] on each
/// translating thread so barrier replay does zero per-call heap allocations.
///
/// `D3D12_BUFFER_BARRIER::pResource` is a `ManuallyDrop` required by the D3D12
/// union/struct layout, so `Vec::clear` alone would leak the COM reference it
/// holds: [`BarScratch::clear`] drops every `pResource` once and keeps all
/// vector capacities.
#[cfg(windows)]
mod bar_scratch {
    use windows::Win32::Graphics::Direct3D12::*;

    use super::{Barrier, This};

    #[derive(Default)]
    pub(super) struct BarScratch {
        pub(super) globals: Vec<D3D12_GLOBAL_BARRIER>,
        pub(super) buffers: Vec<D3D12_BUFFER_BARRIER>,
        pub(super) seen_bufs: Vec<((This, u32, u32), usize)>,
        pub(super) legacy_transitions: Vec<Barrier>,
        pub(super) legacy_uavs: Vec<(Barrier, u32, u32)>,
        pub(super) groups: Vec<D3D12_BARRIER_GROUP>,
    }

    impl Drop for BarScratch {
        fn drop(&mut self) {
            self.clear();
        }
    }

    impl BarScratch {
        /// Empties every vector, dropping what `pResource` holds, and keeps the
        /// capacity.
        pub(super) fn clear(&mut self) {
            for b in &mut self.buffers {
                // SAFETY: each entry was made with `ManuallyDrop::new(Some(clone))` once.
                unsafe { std::mem::ManuallyDrop::drop(&mut b.pResource) };
            }
            self.buffers.clear();
            self.globals.clear();
            self.seen_bufs.clear();
            self.legacy_transitions.clear();
            self.legacy_uavs.clear();
            self.groups.clear();
        }
    }

    thread_local! {
        static SCRATCH: std::cell::RefCell<BarScratch> =
            std::cell::RefCell::new(BarScratch::default());
    }

    /// This thread's scratch, empty: taken out of the thread-local and put
    /// back, emptied, when dropped (including on panic).
    pub(super) struct Guard {
        scratch: BarScratch,
    }

    impl std::ops::Deref for Guard {
        type Target = BarScratch;
        fn deref(&self) -> &BarScratch {
            &self.scratch
        }
    }

    impl std::ops::DerefMut for Guard {
        fn deref_mut(&mut self) -> &mut BarScratch {
            &mut self.scratch
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            self.scratch.clear();
            let scratch = std::mem::take(&mut self.scratch);
            let _ = SCRATCH.try_with(|cell| {
                if let Ok(mut cell) = cell.try_borrow_mut() {
                    *cell = scratch;
                }
            });
        }
    }

    /// This thread's scratch, empty.
    pub(super) fn take() -> Guard {
        Guard {
            scratch: SCRATCH.with(|cell| cell.replace(BarScratch::default())),
        }
    }
}

/// Replays compact narrowed enhanced barriers on `this`.
#[cfg(windows)]
pub(crate) fn replay_narrow_barrier_groups(this: This, count: usize, items: *const CompactBarrier) {
    use std::sync::atomic::Ordering::Relaxed;
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::core::Interface;
    with_state(this, |_, state| state.synced());
    if count == 0 || items.is_null() {
        return;
    }
    let Some(list) = host_list(this) else {
        return;
    };
    #[cfg(feature = "diagnostics")]
    if crate::copystat::barrier_test() & 1 != 0 {
        return;
    }
    // SAFETY: caller passes `count` valid `CompactBarrier` records from the thin tape or pack.
    let slice = unsafe { std::slice::from_raw_parts(items, count) };
    let enhanced = crate::host::host().is_some_and(crate::host::place::enhanced_barriers);
    let exact_access = narrow_access();
    let keep_war = narrow_war();
    let buf_mode = narrow_buf_mode();
    let mut scratch = bar_scratch::take();
    let s = &mut *scratch;
    let mut need_global_uav = false;
    let safe_common_sync = |sync: u32| -> u32 {
        if (sync & 0x8000) != 0 { 1 } else { sync }
    };
    let push_global = |globals: &mut Vec<D3D12_GLOBAL_BARRIER>,
                       sb_in: u32,
                       sa_in: u32,
                       ab_in: u32,
                       aa_in: u32| {
        let (sb, sa, ab, aa) = if exact_access {
            (
                sb_in,
                sa_in,
                D3D12_BARRIER_ACCESS(ab_in as i32),
                D3D12_BARRIER_ACCESS(aa_in as i32),
            )
        } else if keep_war
            && ab_in == BARRIER_ACCESS_NO_ACCESS
            && aa_in == BARRIER_ACCESS_NO_ACCESS
        {
            (
                sb_in,
                sa_in,
                D3D12_BARRIER_ACCESS_NO_ACCESS,
                D3D12_BARRIER_ACCESS_NO_ACCESS,
            )
        } else {
            (
                safe_common_sync(sb_in),
                safe_common_sync(sa_in),
                D3D12_BARRIER_ACCESS_COMMON,
                D3D12_BARRIER_ACCESS_COMMON,
            )
        };
        let entry = D3D12_GLOBAL_BARRIER {
            SyncBefore: D3D12_BARRIER_SYNC(sb as i32),
            SyncAfter: D3D12_BARRIER_SYNC(sa as i32),
            AccessBefore: ab,
            AccessAfter: aa,
        };
        if !globals.iter().any(|g| {
            g.SyncBefore == entry.SyncBefore
                && g.SyncAfter == entry.SyncAfter
                && g.AccessBefore == entry.AccessBefore
                && g.AccessAfter == entry.AccessAfter
        }) {
            globals.push(entry);
        }
    };
    let emit_legacy = |barriers: &[Barrier]| {
        if barriers.is_empty() {
            return;
        }
        // SAFETY: same layout as `D3D12_RESOURCE_BARRIER`; resources kept alive on `list`.
        let host = unsafe {
            std::slice::from_raw_parts(
                barriers.as_ptr().cast::<D3D12_RESOURCE_BARRIER>(),
                barriers.len(),
            )
        };
        // SAFETY: open list and live resources.
        unsafe { list.list.ResourceBarrier(host) };
    };
    for &b in slice {
        match b.kind {
            0 => {
                if enhanced {
                    push_global(&mut s.globals, b.sync_before, b.sync_after, b.access_before, b.access_after);
                } else {
                    need_global_uav = true;
                }
            }
            1 => {
                let target = crate::resource::twin_resource(b.resource)
                    .or_else(|| crate::resource::host_resource(b.resource));
                if let Some(tex) = target {
                    let raw = tex.as_raw().cast_const().cast();
                    if let Some(existing) = s.legacy_uavs.iter_mut().find(|h| h.0.first == raw) {
                        existing.1 |= b.sync_before;
                        existing.2 |= b.sync_after;
                    } else {
                        list.keep(tex);
                        s.legacy_uavs.push((
                            Barrier {
                                kind: 2,
                                flags: 0,
                                first: raw,
                                second: 0,
                                last: 0,
                            },
                            b.sync_before,
                            b.sync_after,
                        ));
                    }
                } else if enhanced {
                    push_global(&mut s.globals, b.sync_before, b.sync_after, 0, 0);
                } else {
                    need_global_uav = true;
                }
            }
            2 => {
                let shadows = crate::resource::buffer_bytes(b.resource)
                    .map(|(data, size)| crate::shadow::peek_overlapping(data as u64, size))
                    .unwrap_or_default();
                if !shadows.is_empty() {
                    let (sb, sa, ab, aa) = resolve_buffer_barrier(b, exact_access, buf_mode);
                    for shadow in shadows {
                        let raw = shadow.buffer.as_raw().cast_const().cast();
                        list.keep(&shadow.buffer);
                        if enhanced {
                            let key = (raw, sb, sa);
                            if let Some(&(_, idx)) = s.seen_bufs.iter().find(|&&(k, _)| k == key) {
                                let existing = &mut s.buffers[idx];
                                existing.AccessBefore = D3D12_BARRIER_ACCESS(
                                    merge_access(existing.AccessBefore.0 as u32, ab) as i32,
                                );
                                existing.AccessAfter = D3D12_BARRIER_ACCESS(
                                    merge_access(existing.AccessAfter.0 as u32, aa) as i32,
                                );
                            } else {
                                let idx = s.buffers.len();
                                s.seen_bufs.push((key, idx));
                                s.buffers.push(D3D12_BUFFER_BARRIER {
                                    SyncBefore: D3D12_BARRIER_SYNC(sb as i32),
                                    SyncAfter: D3D12_BARRIER_SYNC(sa as i32),
                                    AccessBefore: D3D12_BARRIER_ACCESS(ab as i32),
                                    AccessAfter: D3D12_BARRIER_ACCESS(aa as i32),
                                    pResource: std::mem::ManuallyDrop::new(Some(shadow.buffer.clone())),
                                    Offset: 0,
                                    Size: u64::MAX,
                                });
                            }
                        } else if !s.legacy_uavs.iter().any(|h| h.0.first == raw) {
                            s.legacy_uavs.push((
                                Barrier {
                                    kind: 2,
                                    flags: 0,
                                    first: raw,
                                    second: 0,
                                    last: 0,
                                },
                                sb,
                                sa,
                            ));
                        }
                    }
                } else if enhanced {
                    push_global(&mut s.globals, b.sync_before, b.sync_after, 0, 0);
                } else {
                    need_global_uav = true;
                }
            }
            3 => {
                let whole = (b._pad & 1) != 0;
                let legacy_before = enhanced_access_to_legacy_tex_state(b.access_before).unwrap_or(0);
                let legacy_after = enhanced_access_to_legacy_tex_state(b.access_after).unwrap_or(0);
                match list.try_transition_for_barrier(b.resource, legacy_before, legacy_after, whole) {
                    crate::host::BarrierTexTransition::Transition(tex, before, after) => {
                        let raw: This = tex.as_raw().cast_const().cast();
                        if let Some(existing) = s.legacy_transitions.iter_mut().find(|h| h.first == raw) {
                            existing.last = u64::from(after);
                        } else {
                            s.legacy_transitions.push(Barrier {
                                kind: 0,
                                flags: 0,
                                first: raw,
                                second: 0xffff_ffff | (u64::from(before) << 32),
                                last: u64::from(after),
                            });
                        }
                    }
                    crate::host::BarrierTexTransition::Same(tex, state) => {
                        const LEGACY_UAV: u32 = 0x8;
                        const ENHANCED_UAV: u32 = 0x10;
                        if state == LEGACY_UAV && b.access_before == ENHANCED_UAV {
                            let raw: This = tex.as_raw().cast_const().cast();
                            let sb = safe_sync(b.sync_before);
                            let sa = safe_sync(b.sync_after);
                            if let Some(existing) = s.legacy_uavs.iter_mut().find(|h| h.0.first == raw) {
                                existing.1 |= sb;
                                existing.2 |= sa;
                            } else {
                                s.legacy_uavs.push((
                                    Barrier {
                                        kind: 2,
                                        flags: 0,
                                        first: raw,
                                        second: 0,
                                        last: 0,
                                    },
                                    sb,
                                    sa,
                                ));
                            }
                        } else if enhanced {
                            let (sb, sa, ab, aa) = sanitize_barrier(
                                b.sync_before,
                                b.sync_after,
                                b.access_before,
                                b.access_after,
                                false,
                            );
                            push_global(&mut s.globals, sb, sa, ab, aa);
                        } else {
                            need_global_uav = true;
                        }
                    }
                    crate::host::BarrierTexTransition::Fallback => {
                        if enhanced {
                            let (sb, sa, ab, aa) = sanitize_barrier(
                                b.sync_before,
                                b.sync_after,
                                b.access_before,
                                b.access_after,
                                false,
                            );
                            push_global(&mut s.globals, sb, sa, ab, aa);
                        } else {
                            need_global_uav = true;
                        }
                    }
                }
            }
            _ => need_global_uav = true,
        }
        if need_global_uav {
            break;
        }
    }
    if need_global_uav {
        crate::host::place::NARROW_STATS[3].fetch_add(1, Relaxed);
        // Always flush any already-tracked `legacy_transitions` so `list.states`
        // never diverges from actual GPU resource states.
        s.legacy_transitions.retain(|t| (t.second >> 32) != t.last);
        if wait_needed(this) {
            s.legacy_transitions.push(UAV_BARRIER);
        }
        emit_legacy(&s.legacy_transitions);
        return;
    }
    // Any per-buffer barrier or per-texture UAV barrier whose sync stages are
    // strictly covered by a `COMMON -> COMMON` global barrier in the same call
    // is mathematically redundant; drop it to avoid duplicate GPU pipeline stalls.
    let covered_by_global = |sb: u32, sa: u32| -> bool {
        s.globals.iter().any(|g| {
            g.AccessBefore == D3D12_BARRIER_ACCESS_COMMON
                && g.AccessAfter == D3D12_BARRIER_ACCESS_COMMON
                && sync_covers(g.SyncBefore.0 as u32, sb)
                && sync_covers(g.SyncAfter.0 as u32, sa)
        })
    };
    if !s.globals.is_empty() && !s.buffers.is_empty() {
        let mut i = 0;
        while i < s.buffers.len() {
            if covered_by_global(s.buffers[i].SyncBefore.0 as u32, s.buffers[i].SyncAfter.0 as u32) {
                let mut dropped = s.buffers.swap_remove(i);
                // SAFETY: each entry was created with `ManuallyDrop::new(Some(clone))` once.
                unsafe { std::mem::ManuallyDrop::drop(&mut dropped.pResource) };
            } else {
                i += 1;
            }
        }
    }
    let mut emitted_enhanced = false;
    if (!s.globals.is_empty() || !s.buffers.is_empty())
        && let Some(list7) = list.list7.as_ref()
    {
        for g in &s.globals {
            if g.AccessBefore == D3D12_BARRIER_ACCESS_NO_ACCESS
                && g.AccessAfter == D3D12_BARRIER_ACCESS_NO_ACCESS
            {
                crate::host::place::NARROW_DETAIL[6].fetch_add(1, Relaxed);
            } else {
                crate::host::place::NARROW_DETAIL[7].fetch_add(1, Relaxed);
            }
        }
        for b in &s.buffers {
            if b.AccessBefore == D3D12_BARRIER_ACCESS_UNORDERED_ACCESS
                && b.AccessAfter == D3D12_BARRIER_ACCESS_UNORDERED_ACCESS
            {
                crate::host::place::NARROW_DETAIL[3].fetch_add(1, Relaxed);
            } else if b.AccessBefore == D3D12_BARRIER_ACCESS_NO_ACCESS
                && b.AccessAfter == D3D12_BARRIER_ACCESS_NO_ACCESS
            {
                crate::host::place::NARROW_DETAIL[4].fetch_add(1, Relaxed);
            } else {
                crate::host::place::NARROW_DETAIL[5].fetch_add(1, Relaxed);
            }
        }
        if !s.globals.is_empty() {
            s.groups.push(D3D12_BARRIER_GROUP {
                Type: D3D12_BARRIER_TYPE_GLOBAL,
                NumBarriers: s.globals.len() as u32,
                Anonymous: D3D12_BARRIER_GROUP_0 {
                    pGlobalBarriers: s.globals.as_ptr(),
                },
            });
        }
        if !s.buffers.is_empty() {
            s.groups.push(D3D12_BARRIER_GROUP {
                Type: D3D12_BARRIER_TYPE_BUFFER,
                NumBarriers: s.buffers.len() as u32,
                Anonymous: D3D12_BARRIER_GROUP_0 {
                    pBufferBarriers: s.buffers.as_ptr(),
                },
            });
        }
        // SAFETY: open list; all buffer resources are kept alive on `list` and in `s.buffers`.
        unsafe { list7.Barrier(&s.groups) };
        emitted_enhanced = true;
    }
    if !emitted_enhanced && (!s.globals.is_empty() || !s.buffers.is_empty()) {
        crate::host::place::NARROW_STATS[3].fetch_add(1, Relaxed);
        s.legacy_transitions.retain(|t| (t.second >> 32) != t.last);
        if wait_needed(this) {
            s.legacy_transitions.push(UAV_BARRIER);
        }
        emit_legacy(&s.legacy_transitions);
        return;
    }
    // Remove any no-op transitions (before == after after dedup) and combine
    // per-texture legacy transitions + surviving UAV barriers into one call.
    s.legacy_transitions.retain(|t| (t.second >> 32) != t.last);
    let trans_count = s.legacy_transitions.len() as u64;
    let mut uav_count = 0u64;
    for &(b, sb, sa) in &s.legacy_uavs {
        if !(emitted_enhanced && covered_by_global(sb, sa)) {
            s.legacy_transitions.push(b);
            uav_count += 1;
        }
    }
    if trans_count > 0 {
        crate::host::place::NARROW_DETAIL[0].fetch_add(trans_count, Relaxed);
    }
    if uav_count > 0 {
        crate::host::place::NARROW_DETAIL[2].fetch_add(uav_count, Relaxed);
    }
    emit_legacy(&s.legacy_transitions);
    crate::host::place::NARROW_STATS[2].fetch_add(1, Relaxed);
}

/// The enhanced barriers `(group count, groups)`: buffer, texture and
/// global barriers with layouts instead of states. Every host use of a
/// title texture (clears, copies) moves its host copy to the state it needs
/// first, so only their ordering matters: one barrier on every shader
/// write (the title's buffer barriers order compute passes), or narrowed
/// per-resource/scoped barriers when `VICTORY_NARROW_BARRIERS` is enabled.
extern "system" fn barrier_groups(this: This, count: u32, groups: *const u8) {
    // Diagnostics: counted, and left out under `VICTORY_BARRIER_TEST=groups`.
    #[cfg(all(windows, feature = "diagnostics"))]
    if count > 0 {
        crate::copystat::add(crate::copystat::C::WaitsForGroups, 1);
        if crate::copystat::barrier_test() & 1 != 0 {
            return;
        }
    }
    #[cfg(windows)]
    if count > 0 {
        if crate::host::place::narrow_groups() {
            if !groups.is_null() {
                match pack_barrier_groups(count, groups) {
                    PackedGroups::Skip => {
                        with_state(this, |_, state| state.synced());
                        crate::host::place::NARROW_STATS[1].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        return;
                    }
                    PackedGroups::Narrow(items) => {
                        replay_narrow_barrier_groups(this, items.len(), items.as_ptr());
                        return;
                    }
                    PackedGroups::Global => {
                        crate::host::place::NARROW_STATS[3].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            } else {
                crate::host::place::NARROW_STATS[3].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        if let Some(list) = host_list(this) {
            use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_BARRIER;
            with_state(this, |_, state| state.synced());
            if wait_needed(this) {
                // SAFETY: the same layout; no resource named.
                let barrier = unsafe { std::mem::transmute::<Barrier, D3D12_RESOURCE_BARRIER>(UAV_BARRIER) };
                // SAFETY: an open list.
                unsafe { list.list.ResourceBarrier(&[barrier]) };
            }
        }
    }
    #[cfg(not(windows))]
    let _ = (this, count, groups);
}

/// The bottom-of-pipe value writes `(address, value, flush, flags)`, 32 and
/// 64 bits: done when the list has run, as the GPU would. Flag 1 writes the
/// GPU timestamp instead (64-bit form), flag 2 the system timestamp.
extern "system" fn write32(this: This, address: u64, value: u32, _flush: u32, _flags: u32) {
    defer_write(this, address, Written::Value(u64::from(value)), 4);
    value_written(this, address, u64::from(value));
}
extern "system" fn write64(this: This, address: u64, value: u64, _flush: u32, flags: u32) {
    const GPU_TIMESTAMP: u32 = 1;
    const SYSTEM_TIMESTAMP: u32 = 2;
    let what = match flags {
        GPU_TIMESTAMP => Written::GpuTimestamp,
        SYSTEM_TIMESTAMP => Written::SystemTimestamp,
        _ => Written::Value(value),
    };
    defer_write(this, address, what, 8);
    if let Written::Value(value) = what {
        value_written(this, address, value);
    }
}

/// The title wrote a value at the bottom of the pipe (not a timestamp, not
/// a query result): listed (diagnostics), and with `VICTORY_CUT_WRITES=1`
/// the host list is cut right behind it, so that the value is stored when
/// the card has run the list up to there, as on the console, and not when
/// the whole list has run. Lists of other queues wait for these values
/// (the title: the compute list that builds the depth pyramid
/// waits for one, and the meshlet culling of the same frame reads that
/// pyramid). Off by default: every such write then ends a host list, and
/// each part is a submission of its own.
fn value_written(this: This, address: u64, value: u64) {
    #[cfg(windows)]
    {
        if address == 0 || this.is_null() {
            return;
        }
        #[cfg(not(feature = "diagnostics"))]
        let _ = value;
        #[cfg(feature = "diagnostics")]
        if let Some(host) = host_list(this) {
            crate::capture::op(std::ptr::from_ref(host) as usize, || {
                format!("WRITE VALUE at {address:#x} value {value:#x}")
            });
        }
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var_os("VICTORY_CUT_WRITES").is_some_and(|v| v == "1"))
            || !crate::queue::cuts()
        {
            return;
        }
        // SAFETY: the title passes one of our lists; a list is recorded by
        // one thread at a time and is not submitted while it records.
        let list = unsafe { &mut *this.cast_mut().cast::<List>() };
        let Some(current) = list.host.as_ref() else {
            return;
        };
        let Some(fresh) = fresh_list() else {
            return;
        };
        current.close();
        if let Some(done) = list.host.replace(fresh) {
            // The part so far keeps its waits; nothing stands before the
            // next one but this part itself.
            let waits = std::mem::take(&mut list.gate);
            list.earlier.push(Part { waits, host: done });
        }
        if let Some(host) = list.host.as_ref() {
            list.state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .replay(host);
        }
    }
    #[cfg(not(windows))]
    let _ = (this, address, value);
}

fn defer_write(this: This, address: u64, what: Written, bytes: usize) {
    if address == 0 {
        return;
    }
    #[cfg(windows)]
    if let Some(list) = host_list(this) {
        list.defer_write(address as *mut u8, what, bytes);
        return;
    }
    let _ = this;
    // Without a host GPU nothing runs later: write now.
    what.write(address as *mut u8, bytes);
}

/// The list methods by their slot in older titles' lists (the 2020-era
/// layout): IUnknown 3, object 4, device child 1, list 1, graphics list 96
/// (59 as on PC, then console ones), then versions 1-6 (6 + 1 + 1 + 11 + 3
/// + 13): 140 slots.
const METHODS: [(usize, *const ()); 53] = [
    (0, list_query as *const ()),
    (2, list_release as *const ()),
    (7, object::parent_device as *const ()),      // 0x38
    (8, list_type as *const ()),                  // 0x40
    (9, close as *const ()),                      // 0x48
    (10, reset as *const ()),                     // 0x50
    (11, clear_state as *const ()),               // 0x58
    (12, state::draw as *const ()),               // 0x60 instanced
    (13, state::draw_indexed as *const ()),       // 0x68 indexed
    (14, state::dispatch as *const ()),           // 0x70
    (15, copy_buffer_region as *const ()),        // 0x78
    (16, copy_texture_region as *const ()),       // 0x80
    (17, copy_resource as *const ()),             // 0x88
    (19, resolve as *const ()),                   // 0x98
    (20, state::topology as *const ()),           // 0xa0
    (21, state::viewports as *const ()),          // 0xa8
    (22, state::scissors as *const ()),           // 0xb0
    (23, state::blend_factor as *const ()),       // 0xb8
    (24, state::stencil_ref as *const ()),        // 0xc0
    (25, set_pipeline as *const ()),              // 0xc8
    (26, barrier as *const ()),                   // 0xd0
    (32, state::heaps as *const ()),              // 0x100
    (33, ignored_state as *const ()),             // 0x108 compute root signature
    (34, ignored_state as *const ()),             // 0x110 graphics root signature
    (35, state::compute_table as *const ()),      // 0x118
    (36, state::graphics_table as *const ()),     // 0x120
    (37, state::compute_constant as *const ()),   // 0x128
    (38, state::graphics_constant as *const ()),  // 0x130
    (39, state::compute_constants as *const ()),  // 0x138
    (40, state::graphics_constants as *const ()), // 0x140
    (41, state::compute_view as *const ()),       // 0x148 CBV
    (42, state::graphics_view as *const ()),      // 0x150 CBV
    (43, state::compute_view as *const ()),       // 0x158 SRV
    (44, state::graphics_view as *const ()),      // 0x160 SRV
    (45, state::compute_view as *const ()),       // 0x168 UAV
    (46, state::graphics_view as *const ()),      // 0x170 UAV
    (47, state::index_buffer as *const ()),       // 0x178
    (48, state::vertex_buffers as *const ()),     // 0x180
    (50, state::targets as *const ()),            // 0x190
    (51, clear_dsv as *const ()),                 // 0x198
    (52, clear_rtv as *const ()),                 // 0x1a0
    (59, execute_indirect as *const ()),          // 0x1d8 indirect
    (60, copy_memory as *const ()),               // 0x1e0
    (68, state::depth_bounds as *const ()),       // 0x220 depth bounds
    (69, write32 as *const ()),                   // 0x228
    (70, write64 as *const ()),                   // 0x230
    (71, wait_value as *const ()),                // 0x238, 32 bits
    (72, wait_value64 as *const ()),              // 0x240, 64 bits
    (73, ignored_state as *const ()),             // 0x248 pixel shader depth order
    (83, copy_texture_region_x as *const ()),     // 0x298
    (84, copy_resource_x as *const ()),           // 0x2a0
    (124, ignored_state as *const ()),            // 0x3e0 shading rate
    (127, state::dispatch_mesh as *const ()),     // 0x3f8 mesh dispatch
];
/// The rest of [`METHODS`], kept apart only to stay readable.
const MORE_METHODS: [(usize, *const ()); 9] = [
    (28, query_begin as *const ()),            // 0xe0 BeginQuery
    (29, query_end as *const ()),              // 0xe8 EndQuery
    (30, resolve_queries as *const ()),        // 0xf0
    (78, dispatch_x as *const ()),             // 0x270
    (98, state::dispatch_mesh_x as *const ()), // 0x310
    (99, driver_hint as *const ()),            // 0x318
    // Pipeline syncs at the top and bottom of the pipe, 0x408 and 0x410.
    (129, sync as *const ()),
    (130, sync as *const ()),
    (137, reset_x as *const ()), // 0x448
];

/// Newer titles' lists have two more methods in the console part of the
/// base list, after the clears (0x198/0x1a0 as before) and before
/// ExecuteIndirect, which moved from 0x1d8 to 0x1e8: every slot from 0x1d8
/// on is two later (taken here as starting exactly at 0x1d8). Inferred from
/// The title's call shapes: ExecuteIndirect 0x1e8, bottom-of-pipe
/// writes 0x238/0x240, waits 0x248/0x250, depth bounds 0x230, shading rate
/// 0x3f0/0x400, syncs 0x418/0x420, ResetX 0x458 (asserts on failure).
const fn newer_slot(slot: usize) -> usize {
    if slot >= 59 { slot + 2 } else { slot }
}

/// Methods only newer titles' lists have. 0x490: the enhanced barrier
/// `(group count, groups)`, with 16-byte groups `(type, count, barriers)`
/// and 40-byte buffer barriers (title+0x95e0 builds them). 0x470 `(u64)`,
/// called from the title's state flush with its result unused.
/// shortcut: 0x470's purpose is unknown; ignored until a title shows it
/// matters.
const NEWER_METHODS: [(usize, *const ()); 3] = [
    (142, ignored_state as *const ()),
    (146, barrier_groups as *const ()),
    (148, allocate_upload as *const ()),
];

const fn list_table(newer: bool) -> [*const (); 160] {
    let mut f = object::d3d12_object(object::missing_table::<LIST, 160>());
    let mut i = 0;
    while i < METHODS.len() + MORE_METHODS.len() {
        let (slot, method) = if i < METHODS.len() {
            METHODS[i]
        } else {
            MORE_METHODS[i - METHODS.len()]
        };
        f[if newer { newer_slot(slot) } else { slot }] = method;
        i += 1;
    }
    let mut i = 0;
    while newer && i < NEWER_METHODS.len() {
        f[NEWER_METHODS[i].0] = NEWER_METHODS[i].1;
        i += 1;
    }
    f
}

/// Every slot up to the limit exists and logs, for the methods newer
/// titles add.
static LIST_FUNCTIONS: Table<160> = Table(list_table(false));
static NEWER_LIST_FUNCTIONS: Table<160> = Table(list_table(true));
/// Of lists whose calls are written down.
#[cfg(windows)]
static THIN_FUNCTIONS: Table<160> = Table(thin::table(false));
#[cfg(windows)]
static NEWER_THIN_FUNCTIONS: Table<160> = Table(thin::table(true));

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::slot;

    #[test]
    fn trim_count_keeps_the_floor_and_the_step() {
        assert_eq!(trim_count(0, TRIM_FLOOR, TRIM_PER_TICK), 0);
        assert_eq!(trim_count(TRIM_FLOOR, TRIM_FLOOR, TRIM_PER_TICK), 0);
        assert_eq!(trim_count(TRIM_FLOOR + 5, TRIM_FLOOR, TRIM_PER_TICK), 5);
        assert_eq!(trim_count(4096, TRIM_FLOOR, TRIM_PER_TICK), TRIM_PER_TICK);
    }

    /// The low-water mark as `fresh_list` and `recycle` keep it, on plain
    /// numbers: the bytes of each idle list, their total, and the fewest
    /// there were since the last trim.
    #[test]
    fn a_trim_lets_go_what_none_took() {
        let mut lists: Vec<u64> = (0..100).collect();
        let mut bytes: u64 = lists.iter().sum();
        let mut low = lists.len();
        // A push never raises it.
        lists.push(7);
        bytes += 7;
        assert_eq!(low, 100);
        // A window with no pops: all but the floor were idle, a step at most.
        let n = trim_count(low, TRIM_FLOOR, TRIM_PER_TICK);
        assert_eq!(n, (100 - TRIM_FLOOR).min(TRIM_PER_TICK));
        let gone: Vec<u64> = lists.drain(..n).collect();
        bytes -= gone.iter().sum::<u64>();
        low = lists.len();
        // The longest idle went, and the total is what is left.
        assert_eq!(gone[0], 0);
        assert_eq!(bytes, lists.iter().sum::<u64>());
        // A pop lowers it.
        lists.pop();
        low = low.min(lists.len());
        assert_eq!(low, lists.len());
    }

    #[test]
    fn every_inline_command_falls_back_to_the_table() {
        let null = std::ptr::null();
        let mut allocator = null;
        assert_eq!(
            create_allocator(null, 0, &ALLOCATOR_IIDS[0], &mut allocator),
            S_OK
        );
        let mut list = null;
        let hr = create_list(null, 0, 0, allocator, null, &LIST_IIDS[1], &mut list);
        assert_eq!(hr, S_OK);
        // What the title's inline draw checks: put < draw limit.
        // SAFETY: the list is 0x560 bytes.
        let (put, draw_limit, api_limit) = unsafe {
            let at = |o: usize| list.cast::<u8>().add(o).cast::<u64>().read();
            (at(0x18), at(0x28), at(0x30))
        };
        assert!(put >= draw_limit && put >= api_limit);
        // The console's ID3D12GraphicsCommandList6, as the title asks.
        let mut same = null;
        assert_eq!(list_query(list, &LIST_IIDS[7], &mut same), S_OK);
        assert_eq!(same, list);
        assert_eq!(slot::<extern "system" fn(This) -> u32>(list, 0x10)(list), 1);
        assert_eq!(slot::<extern "system" fn(This) -> u32>(list, 0x40)(list), 0);
        assert_eq!(
            slot::<extern "system" fn(This) -> HRESULT>(list, 0x48)(list),
            S_OK
        );
        // List-owned upload memory: aligned, writable, gone at reset.
        let p = allocate_upload(list, 40, 0x100);
        assert!(!p.is_null() && (p as usize).is_multiple_of(0x100));
        // SAFETY: 40 bytes were handed out.
        unsafe { p.write_bytes(0xab, 40) };
        assert!(allocate_upload(list, 8, 0x30).is_null(), "not a power of two");
        assert_eq!(reset(list, allocator, null), S_OK);
        // SAFETY: the list is ours.
        assert!(unsafe { &(*list.cast::<List>()).uploads }.lock().unwrap().is_empty());
        let release = |o: This| slot::<extern "system" fn(This) -> u32>(o, 0x10)(o);
        assert_eq!(release(list), 0);
        assert_eq!(release(allocator), 0);
    }

    /// An offset near `u64::MAX` must not overflow and write outside the
    /// query destination buffer.
    #[test]
    fn resolve_queries_rejects_overflowing_offset() {
        let null = std::ptr::null();
        let mut allocator = null;
        assert_eq!(
            create_allocator(null, 0, &ALLOCATOR_IIDS[0], &mut allocator),
            S_OK
        );
        let mut list = null;
        assert_eq!(
            create_list(null, 0, 0, allocator, null, &LIST_IIDS[1], &mut list),
            S_OK
        );
        let buffer = crate::resource::test_buffer(64);
        // Used to overflow `offset + count * 8` (panic in debug, wrap in release).
        resolve_queries(list, null, 0, 0, 2, buffer, u64::MAX - 8);
        let release = |o: This| slot::<extern "system" fn(This) -> u32>(o, 0x10)(o);
        for object in [buffer, list, allocator] {
            assert_eq!(release(object), 0);
        }
    }

    /// A back-copied texture written, whose memory the title then reuses
    /// (its ticket goes stale), and written again in the same list: the
    /// second write re-registers the read-back. The old dedup stopped at the
    /// stale entry and dropped it, a missed read-back (the title's ocean
    /// height map read back nothing).
    #[cfg(windows)]
    #[test]
    fn a_rewritten_back_texture_after_reuse_is_read_back() {
        use crate::object::guid;
        use crate::resource::{create_committed, readback_test_descriptions};
        let Some(_) = crate::host::host() else {
            return; // no host GPU here
        };
        // Make 256x256 R32_FLOAT a back-copied kind, deterministically,
        // independent of the environment.
        let _test_kinds = ResetTestKinds(crate::texback::TEST_KINDS.replace(Some(&[(256, 256, 41)])));
        struct ResetTestKinds(Option<&'static [(u64, u32, u32)]>);
        impl Drop for ResetTestKinds {
            fn drop(&mut self) {
                crate::texback::TEST_KINDS.set(self.0);
            }
        }
        let null = std::ptr::null();
        let (heap, desc) = readback_test_descriptions();
        let resource = guid(
            0x696442be,
            0xa72e,
            0x4059,
            [0xbc, 0x79, 0x5b, 0x5c, 0x98, 0x04, 0x0f, 0xad],
        );
        let mut tex = null;
        assert_eq!(
            create_committed(null, &heap, 0, &desc, 0, null.cast(), &resource, &mut tex),
            S_OK
        );
        let (_, at, _) = crate::resource::title_texture(tex).expect("synthetic title texture");
        let release = |o: This| slot::<extern "system" fn(This) -> u32>(o, 0x10)(o);
        let new_list = || {
            let mut allocator = null;
            assert_eq!(create_allocator(null, 0, &ALLOCATOR_IIDS[0], &mut allocator), S_OK);
            let mut list = null;
            assert_eq!(create_list(null, 0, 0, allocator, null, &LIST_IIDS[1], &mut list), S_OK);
            (list, allocator)
        };
        let (list, allocator) = new_list();
        let host = host_list(list).expect("a host list");
        host.texture_written(tex);
        assert!(host.back_wanted_fresh(tex), "the write registered a read-back");
        // The title reuses the texture's memory: the ticket goes stale.
        crate::texback::replaced(at);
        assert!(!host.back_wanted_fresh(tex), "the reuse invalidated the read-back");
        // Written again in the same list: the read-back is re-registered, not
        // dropped (the old dedup saw an entry for this texture and stopped).
        host.texture_written(tex);
        assert!(host.back_wanted_fresh(tex), "the second write re-registered the read-back");
        host.close();
        assert_eq!(host.texture_back_count(), 1, "the rewritten texture was read back");
        eprintln!("texture ticket regression exercised on host device");
        assert_eq!(release(list), 0);
        assert_eq!(release(allocator), 0);
        assert_eq!(release(tex), 0);
    }

    #[test]
    fn narrow_barrier_group_packing_and_sync_classification() {
        // Legacy buffer transition write-state detection.
        assert!(!buffer_transition_needs_uav(0x40, 0x80)); // SRV -> SRV
        assert!(buffer_transition_needs_uav(0x8, 0x40));   // UAV -> SRV
        assert!(buffer_transition_needs_uav(0x40, 0x400)); // SRV -> COPY_DEST
        assert!(buffer_transition_needs_uav(0, 0x40));     // COMMON -> SRV

        // Console pipeline sync flush flags.
        assert!(sync_flags_need_uav(0));
        assert!(sync_flags_need_uav(0x0002_0000)); // CS partial flush
        assert!(!sync_flags_need_uav(0x0000_0080)); // pure front-end/PFP flush

        // Texture RTV -> SRV narrows to a single deduplicated scoped global barrier:
        // exact RENDER_TARGET -> PIXEL_SHADING sync bits, widened to COMMON -> COMMON
        // accesses because no direct-queue texture layout supports both RENDER_TARGET
        // and SHADER_RESOURCE simultaneously (D3D12 Debug Layer ID 1331).
        let tex_rt_to_srv = [
            TitleTextureBarrier {
                sync_before: 0x40,  // RENDER_TARGET
                sync_after: 0x10,   // PIXEL_SHADING
                access_before: 0x8, // RENDER_TARGET
                access_after: 0x80, // SHADER_RESOURCE
                layout_before: 3,
                layout_after: 5,
                resource: std::ptr::null(),
                subresources: [0; 6],
                flags: 0,
            },
            TitleTextureBarrier {
                sync_before: 0x40,
                sync_after: 0x10,
                access_before: 0x8,
                access_after: 0x80,
                layout_before: 3,
                layout_after: 5,
                resource: std::ptr::null(),
                subresources: [0; 6],
                flags: 0,
            },
        ];
        let group = TitleBarrierGroup {
            kind: 1,
            num: 2,
            ptr: tex_rt_to_srv.as_ptr().cast(),
        };
        match pack_barrier_groups(1, (&raw const group).cast()) {
            PackedGroups::Narrow(items) => {
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].kind, 0);
                assert_eq!(items[0].sync_before, 0x40);
                assert_eq!(items[0].sync_after, 0x10);
                assert_eq!(items[0].access_before, 0);
                assert_eq!(items[0].access_after, 0);
            }
            _ => panic!("expected deduplicated scoped global barrier for RTV -> SRV"),
        }

        // Read-modify-write texture barrier (SRV -> UAV) must keep concrete accesses
        // (never stripped to `NO_ACCESS -> NO_ACCESS`), while strictly write-only WAR
        // (`SRV -> COPY_DEST`) becomes an execution-only `NO_ACCESS -> NO_ACCESS` barrier
        // that merges cleanly with a RAW barrier sharing the same sync.
        let tex_srv_uav = [TitleTextureBarrier {
            sync_before: 0x80,   // COMPUTE_SHADING
            sync_after: 0x80,    // COMPUTE_SHADING
            access_before: 0x80, // SHADER_RESOURCE (read-only)
            access_after: 0x10,  // UNORDERED_ACCESS (read-modify-write)
            layout_before: 5,
            layout_after: 7,
            resource: std::ptr::null(),
            subresources: [0; 6],
            flags: 0,
        }];
        let srv_uav_group = TitleBarrierGroup {
            kind: 1,
            num: 1,
            ptr: tex_srv_uav.as_ptr().cast(),
        };
        match pack_barrier_groups(1, (&raw const srv_uav_group).cast()) {
            PackedGroups::Narrow(items) => {
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].kind, 0);
                assert_eq!(items[0].access_before, 0x80);
                assert_eq!(items[0].access_after, 0x10);
            }
            _ => panic!("expected concrete SRV -> UAV barrier (must not strip RMW UAV to NO_ACCESS)"),
        }

        let tex_war_copy = [TitleTextureBarrier {
            sync_before: 0x80,   // COMPUTE_SHADING
            sync_after: 0x200,   // COPY
            access_before: 0x80, // SHADER_RESOURCE (read-only)
            access_after: 0x400, // COPY_DEST (strictly write-only)
            layout_before: 5,
            layout_after: 8,
            resource: std::ptr::null(),
            subresources: [0; 6],
            flags: 0,
        }];
        let war_group = TitleBarrierGroup {
            kind: 1,
            num: 1,
            ptr: tex_war_copy.as_ptr().cast(),
        };
        match pack_barrier_groups(1, (&raw const war_group).cast()) {
            PackedGroups::Narrow(items) => {
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].kind, 0);
                assert_eq!(items[0].access_before, BARRIER_ACCESS_NO_ACCESS);
                assert_eq!(items[0].access_after, BARRIER_ACCESS_NO_ACCESS);
            }
            _ => panic!("expected execution-only NO_ACCESS barrier for pure write-only WAR SRV -> COPY_DEST"),
        }

        let tex_merged = [
            tex_war_copy[0],
            TitleTextureBarrier {
                sync_before: 0x80,
                sync_after: 0x200,
                access_before: 0x10, // UAV write
                access_after: 0x800, // COPY_SOURCE read
                layout_before: 7,
                layout_after: 9,
                resource: std::ptr::null(),
                subresources: [0; 6],
                flags: 0,
            },
        ];
        let merge_group = TitleBarrierGroup {
            kind: 1,
            num: 2,
            ptr: tex_merged.as_ptr().cast(),
        };
        match pack_barrier_groups(1, (&raw const merge_group).cast()) {
            PackedGroups::Narrow(items) => {
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].access_before, 0x10);
                assert_eq!(items[0].access_after, 0x800);
            }
            _ => panic!("expected WAR + RAW with identical syncs to merge into one UAV -> COPY_SOURCE barrier"),
        }

        // Texture read -> read is skipped.
        let tex_read_to_read = TitleTextureBarrier {
            sync_before: 0x10,
            sync_after: 0x200,
            access_before: 0x80,
            access_after: 0x800,
            layout_before: 5,
            layout_after: 6,
            resource: std::ptr::null(),
            subresources: [0; 6],
            flags: 0,
        };
        let group = TitleBarrierGroup {
            kind: 1,
            num: 1,
            ptr: (&raw const tex_read_to_read).cast(),
        };
        assert!(matches!(pack_barrier_groups(1, (&raw const group).cast()), PackedGroups::Skip));

        // Texture UAV -> UAV targets that texture.
        let fake_res = 0x1234usize as This;
        let tex_uav_to_uav = TitleTextureBarrier {
            sync_before: 0x80,
            sync_after: 0x80,
            access_before: 0x10,
            access_after: 0x10,
            layout_before: 7,
            layout_after: 7,
            resource: fake_res,
            subresources: [0; 6],
            flags: 0,
        };
        let group = TitleBarrierGroup {
            kind: 1,
            num: 1,
            ptr: (&raw const tex_uav_to_uav).cast(),
        };
        match pack_barrier_groups(1, (&raw const group).cast()) {
            PackedGroups::Narrow(items) => {
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].kind, 1);
                assert_eq!(items[0].resource, fake_res);
            }
            _ => panic!("expected targeted texture UAV barrier"),
        }

        // Enhanced buffer UAV -> indirect barrier narrows to one CompactBarrier and
        // widens sync_after/access_after with COMPUTE_SHADING + SHADER_RESOURCE for host clamp.
        let buf_uav = TitleBufferBarrier {
            sync_before: 0x80,
            sync_after: 0x800,
            access_before: 0x10,
            access_after: 0x200,
            resource: fake_res,
            offset: 0,
            size: u64::MAX,
        };
        let group = TitleBarrierGroup {
            kind: 2,
            num: 1,
            ptr: (&raw const buf_uav).cast(),
        };
        match pack_barrier_groups(1, (&raw const group).cast()) {
            PackedGroups::Narrow(items) => {
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].kind, 2);
                assert_eq!(items[0].sync_before, 0x80);
                assert_eq!(items[0].sync_after, 0x800 | 0x80);
                assert_eq!(items[0].access_before, 0x10);
                assert_eq!(items[0].access_after, 0x200 | 0x80);
                assert_eq!(items[0].resource, fake_res);
            }
            _ => panic!("expected narrowed buffer barrier"),
        }

        // Buffer RMW barrier (`SRV -> UAV`) must keep concrete accesses (never `NO_ACCESS`),
        // while strictly write-only WAR (`SRV -> COPY_DEST`) becomes `NO_ACCESS -> NO_ACCESS`.
        let buf_rmw = TitleBufferBarrier {
            sync_before: 0x80,
            sync_after: 0x80,
            access_before: 0x80,
            access_after: 0x10,
            resource: fake_res,
            offset: 0,
            size: u64::MAX,
        };
        let rmw_buf_group = TitleBarrierGroup {
            kind: 2,
            num: 1,
            ptr: (&raw const buf_rmw).cast(),
        };
        match pack_barrier_groups(1, (&raw const rmw_buf_group).cast()) {
            PackedGroups::Narrow(items) => {
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].kind, 2);
                assert_eq!(items[0].access_before, 0x80);
                assert_eq!(items[0].access_after, 0x10);
            }
            _ => panic!("expected concrete SRV -> UAV buffer barrier"),
        }

        let buf_war = TitleBufferBarrier {
            sync_before: 0x80,
            sync_after: 0x200,
            access_before: 0x80,
            access_after: 0x400, // COPY_DEST (strictly write-only)
            resource: fake_res,
            offset: 0,
            size: u64::MAX,
        };
        let war_buf_group = TitleBarrierGroup {
            kind: 2,
            num: 1,
            ptr: (&raw const buf_war).cast(),
        };
        match pack_barrier_groups(1, (&raw const war_buf_group).cast()) {
            PackedGroups::Narrow(items) => {
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].kind, 2);
                assert_eq!(items[0].access_before, BARRIER_ACCESS_NO_ACCESS);
                assert_eq!(items[0].access_after, BARRIER_ACCESS_NO_ACCESS);
            }
            _ => panic!("expected execution-only NO_ACCESS buffer barrier for write-only WAR"),
        }

        // Sync-incompatible access falls back cleanly to COMMON (0).
        let (sb, sa, ab, aa) = sanitize_barrier(0x40, 0x20, 0x10, 0x8, false);
        assert_eq!((sb, sa, ab, aa), (0x40, 0x20, BARRIER_ACCESS_COMMON, BARRIER_ACCESS_COMMON));

        // Split sync flag is stripped; unknown bits fall back to SYNC_ALL (1).
        assert_eq!(safe_sync(0x80 | 0x8000_0000), 0x80);
        assert_eq!(safe_sync(0x0001_0000), 1);
    }

    #[cfg(windows)]
    #[test]
    fn narrow_access_enhanced_barriers_validate_on_gpu() {
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::core::Interface;
        let Some(host) = crate::host::host() else {
            return;
        };
        if !crate::host::place::enhanced_barriers(host) {
            return;
        }
        let buf = host.uav_buffer(4096).expect("uav buffer");
        let sync_bits: [u32; 19] = [
            0x1, 0x2, 0x4, 0x8, 0x10, 0x20, 0x40, 0x80, 0x100, 0x200, 0x400, 0x800, 0x1000,
            0x2000, 0x4000, 0x8000, 0x0080_0000, 0x0100_0000, 0x8000_0080,
        ];
        let access_bits: [u32; 20] = [
            0, 0x1, 0x2, 0x4, 0x8, 0x10, 0x20, 0x40, 0x80, 0x100, 0x200, 0x400, 0x800, 0x1000,
            0x2000, 0x4000, 0x8000, 0x10000, 0x0002_0000, BARRIER_ACCESS_NO_ACCESS,
        ];

        let mut failures = Vec::new();
        // Exhaustively verify EVERY (sb, ab) and (sa, aa) through `sanitize_barrier`
        // for both `D3D12_GLOBAL_BARRIER` and `D3D12_BUFFER_BARRIER` against real d3d12core.
        for &s in &sync_bits {
            for &a in &access_bits {
                for &(sb_in, sa_in, ab_in, aa_in, label) in &[
                    (s, 0x10, a, 0x80, "before->SRV"),
                    (s, 0x80, a, 0x10, "before->UAV"),
                    (s, 0x1, a, 0, "before->COMMON"),
                    (s, 0x1, a, BARRIER_ACCESS_NO_ACCESS, "before->NO_ACCESS"),
                    (0x80, s, 0x10, a, "UAV->after"),
                    (0x40, s, 0x8, a, "RTV->after"),
                    (0x20, s, 0x20, a, "DSV_W->after"),
                    (0x1, s, 0, a, "COMMON->after"),
                    (0x80, s, BARRIER_ACCESS_NO_ACCESS, a, "NO_ACCESS->after"),
                ] {
                    // Global barrier
                    let (sb, sa, ab, aa) = sanitize_barrier(sb_in, sa_in, ab_in, aa_in, false);
                    let list = host.new_list().unwrap();
                    let list7 = list.list.cast::<ID3D12GraphicsCommandList7>().unwrap();
                    let g = D3D12_GLOBAL_BARRIER {
                        SyncBefore: D3D12_BARRIER_SYNC(sb as i32),
                        SyncAfter: D3D12_BARRIER_SYNC(sa as i32),
                        AccessBefore: D3D12_BARRIER_ACCESS(ab as i32),
                        AccessAfter: D3D12_BARRIER_ACCESS(aa as i32),
                    };
                    let group = D3D12_BARRIER_GROUP {
                        Type: D3D12_BARRIER_TYPE_GLOBAL,
                        NumBarriers: 1,
                        Anonymous: D3D12_BARRIER_GROUP_0 { pGlobalBarriers: &g },
                    };
                    // SAFETY: open list.
                    unsafe { list7.Barrier(&[group]) };
                    if let Err(e) = unsafe { list.list.Close() } {
                        failures.push(format!(
                            "GLOBAL {label} in=({sb_in:#x}->{sa_in:#x},{ab_in:#x}->{aa_in:#x}) out=({sb:#x}->{sa:#x},{ab:#x}->{aa:#x}): {e}"
                        ));
                    }

                    // Buffer barrier (both raw `sanitize_barrier` and `resolve_buffer_barrier(AllSafe)`)
                    let (sb_s, sa_s, ab_s, aa_s) = sanitize_barrier(sb_in, sa_in, ab_in, aa_in, true);
                    let cb = CompactBarrier {
                        kind: 2,
                        sync_before: sb_s,
                        sync_after: sa_s,
                        access_before: ab_s,
                        access_after: aa_s,
                        _pad: 0,
                        resource: std::ptr::null(),
                    };
                    let (sb_r, sa_r, ab_r, aa_r) = resolve_buffer_barrier(cb, false, NarrowBufMode::AllSafe);
                    for (tag, (sb, sa, ab, aa)) in [
                        ("BUFFER", (sb_s, sa_s, ab_s, aa_s)),
                        ("BUFFER_SAFE", (sb_r, sa_r, ab_r, aa_r)),
                    ] {
                        let list = host.new_list().unwrap();
                        let list7 = list.list.cast::<ID3D12GraphicsCommandList7>().unwrap();
                        let mut b = D3D12_BUFFER_BARRIER {
                            SyncBefore: D3D12_BARRIER_SYNC(sb as i32),
                            SyncAfter: D3D12_BARRIER_SYNC(sa as i32),
                            AccessBefore: D3D12_BARRIER_ACCESS(ab as i32),
                            AccessAfter: D3D12_BARRIER_ACCESS(aa as i32),
                            pResource: std::mem::ManuallyDrop::new(Some(buf.clone())),
                            Offset: 0,
                            Size: u64::MAX,
                        };
                        let group = D3D12_BARRIER_GROUP {
                            Type: D3D12_BARRIER_TYPE_BUFFER,
                            NumBarriers: 1,
                            Anonymous: D3D12_BARRIER_GROUP_0 { pBufferBarriers: &b },
                        };
                        // SAFETY: open list.
                        unsafe { list7.Barrier(&[group]) };
                        unsafe { std::mem::ManuallyDrop::drop(&mut b.pResource) };
                        if let Err(e) = unsafe { list.list.Close() } {
                            failures.push(format!(
                                "{tag} {label} in=({sb_in:#x}->{sa_in:#x},{ab_in:#x}->{aa_in:#x}) out=({sb:#x}->{sa:#x},{ab:#x}->{aa:#x}): {e}"
                            ));
                        }
                    }
                }
            }
        }
        assert!(
            failures.is_empty(),
            "Found {} invalid sanitized barriers:\n{}",
            failures.len(),
            failures.iter().take(40).cloned().collect::<Vec<_>>().join("\n")
        );
        assert_eq!(host.log_messages(), None, "D3D12 Debug Layer reported barrier messages");
    }

    #[test]
    fn resolve_buffer_barrier_narrows_safe_buffer_transitions() {
        let mk = |sb, sa, ab, aa| {
            let (sb, sa, ab, aa) = sanitize_barrier(sb, sa, ab, aa, true);
            CompactBarrier {
                kind: 2,
                sync_before: sb,
                sync_after: sa,
                access_before: ab,
                access_after: aa,
                _pad: 0,
                resource: std::ptr::null(),
            }
        };
        // UAV -> UAV stays narrow in both UavOnly and AllSafe.
        let uav_uav = mk(0x80, 0x80, 0x10, 0x10);
        assert_eq!(resolve_buffer_barrier(uav_uav, false, NarrowBufMode::UavOnly), (0x80, 0x80, 0x10, 0x10));
        assert_eq!(resolve_buffer_barrier(uav_uav, false, NarrowBufMode::AllSafe), (0x80, 0x80, 0x10, 0x10));
        assert_eq!(resolve_buffer_barrier(uav_uav, false, NarrowBufMode::Off), (0x80, 0x80, 0, 0));
        // UAV -> SRV narrows in AllSafe, widens in UavOnly.
        let uav_srv = mk(0x80, 0x80, 0x10, 0x80);
        assert_eq!(resolve_buffer_barrier(uav_srv, false, NarrowBufMode::UavOnly), (0x80, 0x80, 0, 0));
        assert_eq!(resolve_buffer_barrier(uav_srv, false, NarrowBufMode::AllSafe), (0x80, 0x80, 0x10, 0x80));
        // UAV -> INDEX_BUFFER widens sync to allow bindless SRV invalidation too.
        let uav_ib = mk(0x80, 0x4, 0x10, 0x4);
        assert_eq!(
            resolve_buffer_barrier(uav_ib, false, NarrowBufMode::AllSafe),
            (0x80, 0x2004, 0x10, 0x84)
        );
        // UAV -> INDIRECT_ARGUMENT (`SYNC_EXECUTE_INDIRECT = 0x800`) keeps compute
        // sync (`0x80`) & SRV (`0x80`) so our clamp shader (`indirect::batch`)
        // sees coherent indirect args.
        let uav_ind = mk(0x80, 0x800, 0x10, 0x200);
        assert_eq!(
            resolve_buffer_barrier(uav_ind, false, NarrowBufMode::AllSafe),
            (0x80, 0x880, 0x10, 0x280)
        );
        // Read-modify-write accesses (UAV, RTV, DSV_WRITE) MUST NOT become `NO_ACCESS -> NO_ACCESS`:
        // shaders/ROPs may read old values (exposure histogram, alpha blend, Z-test).
        let srv_uav = mk(0x80, 0x80, 0x80, 0x10);
        assert_eq!(
            resolve_buffer_barrier_with(srv_uav, false, NarrowBufMode::UavOnly, true),
            (0x80, 0x80, 0, 0)
        );
        assert_eq!(
            resolve_buffer_barrier_with(srv_uav, false, NarrowBufMode::AllSafe, true),
            (0x80, 0x80, 0x80, 0x10)
        );
        // Global barriers for SRV -> RTV and SRV -> DSV_WRITE are NOT pure-WAR
        // `NO_ACCESS -> NO_ACCESS` AND cross texture layouts (Debug Layer ID 1331),
        // so `global_takes` widens them to `COMMON -> COMMON` (not `NO_ACCESS`).
        assert_eq!(sanitize_barrier(0x10, 0x40, 0x80, 0x8, false), (0x10, 0x40, 0, 0));
        assert_eq!(sanitize_barrier(0x10, 0x20, 0x80, 0x20, false), (0x10, 0x20, 0, 0));
        // Strictly write-only WAR (`SRV -> COPY_DEST`) becomes `NO_ACCESS -> NO_ACCESS`
        // only when opt-in `keep_war` (`VICTORY_NARROW_WAR=1`) is enabled; default widens to COMMON.
        let srv_copy_dst = mk(0x80, 0x200, 0x80, 0x400);
        assert_eq!(
            resolve_buffer_barrier_with(srv_copy_dst, false, NarrowBufMode::UavOnly, false),
            (0x80, 0x200, 0, 0)
        );
        assert_eq!(
            resolve_buffer_barrier_with(srv_copy_dst, false, NarrowBufMode::UavOnly, true),
            (0x80, 0x200, BARRIER_ACCESS_NO_ACCESS, BARRIER_ACCESS_NO_ACCESS)
        );
        assert_eq!(
            resolve_buffer_barrier_with(srv_copy_dst, false, NarrowBufMode::AllSafe, true),
            (0x80, 0x200, BARRIER_ACCESS_NO_ACCESS, BARRIER_ACCESS_NO_ACCESS)
        );
        // `NO_ACCESS -> SRV` (layout/split transition) MUST NOT become `NO_ACCESS -> NO_ACCESS`:
        // it must widen safely to `COMMON -> COMMON` so `AccessAfter` cache invalidation is preserved.
        let noacc_srv = mk(0x80, 0x80, BARRIER_ACCESS_NO_ACCESS, 0x80);
        assert_eq!(resolve_buffer_barrier(noacc_srv, false, NarrowBufMode::UavOnly), (0x80, 0x80, 0, 0));
        assert_eq!(
            sanitize_barrier(0x40, 0x80, BARRIER_ACCESS_NO_ACCESS, 0x80, false),
            (0x40, 0x80, 0, 0)
        );
        // Enhanced texture access -> legacy state mapping.
        assert_eq!(enhanced_access_to_legacy_tex_state(0x8), Some(0x4));
        assert_eq!(enhanced_access_to_legacy_tex_state(0x10), Some(0x8));
        assert_eq!(enhanced_access_to_legacy_tex_state(0x20), Some(0x10));
        assert_eq!(enhanced_access_to_legacy_tex_state(0x40), Some(0x20));
        assert_eq!(enhanced_access_to_legacy_tex_state(0x80), Some(0xC0));
        assert_eq!(enhanced_access_to_legacy_tex_state(0xC0), Some(0xE0));
        assert_eq!(enhanced_access_to_legacy_tex_state(0x400), Some(0x400));
        assert_eq!(enhanced_access_to_legacy_tex_state(0x800), Some(0x800));
        assert_eq!(enhanced_access_to_legacy_tex_state(0), None);
        assert_eq!(enhanced_access_to_legacy_tex_state(BARRIER_ACCESS_NO_ACCESS), None);
        // Texture RTV -> SRV: default (`use_narrow_tex=false`) packs as kind=0 global;
        // opt-in (`use_narrow_tex=true`, `VICTORY_NARROW_TEX=1`) packs as kind=3 per-texture transition.
        let fake_tex = 0x5678usize as This;
        let tex_rtv_srv = TitleTextureBarrier {
            sync_before: 0x40,
            sync_after: 0x80,
            access_before: 0x8,
            access_after: 0x80,
            layout_before: 4,
            layout_after: 5,
            resource: fake_tex,
            subresources: [u32::MAX, 0, 0, 0, 0, 0],
            flags: 0,
        };
        let tex_group = TitleBarrierGroup {
            kind: 1,
            num: 1,
            ptr: (&raw const tex_rtv_srv).cast(),
        };
        match pack_barrier_groups_with(1, (&raw const tex_group).cast(), false) {
            PackedGroups::Narrow(items) => {
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].kind, 0);
            }
            _ => panic!("expected default kind=0 global fallback when narrow_tex is off"),
        }
        match pack_barrier_groups_with(1, (&raw const tex_group).cast(), true) {
            PackedGroups::Narrow(items) => {
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].kind, 3);
                assert_eq!(items[0].resource, fake_tex);
                assert_eq!(items[0]._pad & 1, 1); // whole subresource
                assert_eq!(items[0].access_before, 0x8);
                assert_eq!(items[0].access_after, 0x80);
            }
            _ => panic!("expected narrowed kind=3 texture transition"),
        }
        // Texture NO_ACCESS -> RTV must NOT pack as kind=3 (falls back to global COMMON->COMMON).
        let tex_noacc_rtv = TitleTextureBarrier {
            sync_before: 0x80,
            sync_after: 0x40,
            access_before: BARRIER_ACCESS_NO_ACCESS,
            access_after: 0x8,
            layout_before: 0,
            layout_after: 4,
            resource: fake_tex,
            subresources: [u32::MAX, 0, 0, 0, 0, 0],
            flags: 0,
        };
        let tex_group_noacc = TitleBarrierGroup {
            kind: 1,
            num: 1,
            ptr: (&raw const tex_noacc_rtv).cast(),
        };
        match pack_barrier_groups_with(1, (&raw const tex_group_noacc).cast(), true) {
            PackedGroups::Narrow(items) => {
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].kind, 0);
                assert_eq!(items[0].access_before, 0);
                assert_eq!(items[0].access_after, 0);
            }
            _ => panic!("expected global COMMON fallback for NO_ACCESS texture barrier"),
        }
        // Texture UAV -> SRV with subresource range packs as kind=3 with whole=0 when opt-in.
        let tex_uav_srv = TitleTextureBarrier {
            sync_before: 0x80,
            sync_after: 0x10,
            access_before: 0x10,
            access_after: 0x80,
            layout_before: 7,
            layout_after: 5,
            resource: fake_tex,
            subresources: [0, 1, 0, 1, 0, 1],
            flags: 0,
        };
        let tex_group2 = TitleBarrierGroup {
            kind: 1,
            num: 1,
            ptr: (&raw const tex_uav_srv).cast(),
        };
        match pack_barrier_groups_with(1, (&raw const tex_group2).cast(), true) {
            PackedGroups::Narrow(items) => {
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].kind, 3);
                assert_eq!(items[0]._pad & 1, 0); // subresource range
                assert_eq!(items[0].access_before, 0x10);
                assert_eq!(items[0].access_after, 0x80);
            }
            _ => panic!("expected narrowed kind=3 UAV->SRV texture transition"),
        }
        // COMMON on either side falls back cleanly to COMMON -> COMMON.
        let common_uav = mk(0x80, 0x80, 0, 0x10);
        assert_eq!(resolve_buffer_barrier(common_uav, false, NarrowBufMode::AllSafe), (0x80, 0x80, 0, 0));
        // Default ("1", "uav", unset) must resolve to visually verified UavOnly.
        assert_eq!(parse_narrow_buf_mode(None), NarrowBufMode::UavOnly);
        assert_eq!(parse_narrow_buf_mode(Some("1")), NarrowBufMode::UavOnly);
        assert_eq!(parse_narrow_buf_mode(Some("uav")), NarrowBufMode::UavOnly);
        assert_eq!(parse_narrow_buf_mode(Some("all")), NarrowBufMode::AllSafe);
        assert_eq!(parse_narrow_buf_mode(Some("0")), NarrowBufMode::Off);
        // Global barrier sync subsumption checks.
        assert!(sync_covers(0x1, 0x80 | 0x10 | 0x2)); // ALL covers COMPUTE|PIXEL|DRAW
        assert!(sync_covers(0x1000, 0x80 | 0x10 | 0x8)); // ALL_SHADING covers COMPUTE|PIXEL|VERTEX
        assert!(!sync_covers(0x1000, 0x2)); // ALL_SHADING does NOT cover DRAW (RT/DS/II)
        assert!(sync_covers(0x2000, 0x80 | 0x8)); // NON_PIXEL covers COMPUTE|VERTEX
        assert!(!sync_covers(0x2000, 0x2)); // NON_PIXEL does NOT cover DRAW
        assert!(!sync_covers(0x2000, 0x10)); // NON_PIXEL does not cover PIXEL
        assert!(sync_covers(0x2, 0x10 | 0x40)); // DRAW covers PIXEL|RENDER_TARGET
        assert!(sync_covers(0x80, 0x80)); // COMPUTE covers COMPUTE
        assert!(!sync_covers(0x80, 0x10)); // COMPUTE does not cover PIXEL
    }

    #[test]
    fn clear_state_has_the_same_slot_in_both_layouts() {
        assert_eq!(newer_slot(11), 11);
        for table in [&LIST_FUNCTIONS, &NEWER_LIST_FUNCTIONS] {
            assert_eq!(table.0[0x58 / 8], clear_state as *const ());
        }
        #[cfg(windows)]
        for table in [&THIN_FUNCTIONS, &NEWER_THIN_FUNCTIONS] {
            assert_eq!(table.0[0x58 / 8], thin::clear_state as *const ());
        }
    }

    #[cfg(windows)]
    #[test]
    fn clear_state_flushes_and_clears_active_indirect_run() {
        use crate::indirect::merge;
        let Some(_) = crate::host::host() else {
            return;
        };
        let null = std::ptr::null();
        let mut allocator = null;
        assert_eq!(
            create_allocator(null, 0, &ALLOCATOR_IIDS[0], &mut allocator),
            S_OK
        );
        let mut list = null;
        assert_eq!(
            create_list(null, 0, 0, allocator, null, &LIST_IIDS[1], &mut list),
            S_OK
        );
        let host = host_list_held(list).expect("direct list has a host list");
        let call = merge::Call {
            calls: host.title_calls(),
            rebinds: [0, 0],
            kind: 2,
            pipeline: 0x1000,
            single: true,
            alone: false,
            clamped: false,
            epoch: host.epoch(),
            buffer: 0x2000,
            at: 0,
            step: 16,
        };
        *host.indirect_run() = Some((merge::Run::of(&call, host.epoch()), None));
        assert!(host.indirect_run().is_some());

        clear_state(list, null);
        assert!(
            host.indirect_run().is_none(),
            "ClearState must discard any active indirect merge run"
        );
        assert_eq!(slot::<extern "system" fn(This) -> HRESULT>(list, 0x48)(list), S_OK);

        let release = |o: This| slot::<extern "system" fn(This) -> u32>(o, 0x10)(o);
        assert_eq!(release(list), 0);
        assert_eq!(release(allocator), 0);
    }
}

#[cfg(all(test, windows))]
mod bar_scratch_tests {
    use super::bar_scratch::{self, BarScratch};
    use windows::Win32::Graphics::Direct3D12::*;

    fn buffer_barrier() -> D3D12_BUFFER_BARRIER {
        D3D12_BUFFER_BARRIER {
            SyncBefore: D3D12_BARRIER_SYNC_ALL,
            SyncAfter: D3D12_BARRIER_SYNC_ALL,
            AccessBefore: D3D12_BARRIER_ACCESS_COMMON,
            AccessAfter: D3D12_BARRIER_ACCESS_COMMON,
            pResource: std::mem::ManuallyDrop::new(None),
            Offset: 0,
            Size: u64::MAX,
        }
    }

    /// The vectors are emptied, their capacity is kept, and a barrier's resource
    /// is dropped once: no leak, no second drop.
    #[test]
    fn the_scratch_is_emptied_and_keeps_its_capacity() {
        let mut s = BarScratch::default();
        s.buffers.push(buffer_barrier());
        s.globals.push(D3D12_GLOBAL_BARRIER::default());
        let cap = s.buffers.capacity();
        s.clear();
        assert!(
            s.buffers.is_empty()
                && s.globals.is_empty()
                && s.seen_bufs.is_empty()
                && s.legacy_transitions.is_empty()
                && s.legacy_uavs.is_empty()
                && s.groups.is_empty()
        );
        assert_eq!(s.buffers.capacity(), cap);
        s.buffers.push(buffer_barrier());
        s.clear();
        assert!(s.buffers.is_empty());
    }

    /// A panic in the caller leaves the scratch empty and reusable: the guard
    /// drops what the vectors hold on the way out.
    #[test]
    fn a_panic_empties_the_scratch_too() {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut g = bar_scratch::take();
            g.buffers.push(buffer_barrier());
            g.globals.push(D3D12_GLOBAL_BARRIER::default());
            panic!("a barrier that failed");
        }));
        let mut g = bar_scratch::take();
        assert!(
            g.buffers.is_empty()
                && g.globals.is_empty()
                && g.legacy_transitions.is_empty()
                && g.legacy_uavs.is_empty()
                && g.groups.is_empty()
        );
        g.buffers.push(buffer_barrier());
        g.clear();
    }
}

/// The `VICTORY_STATE_POOL` mechanics: the flag decision, the spare-state cap
/// and the batched idle push (count cap and byte budget) [`recycle`] uses.
/// Pure data, no host GPU: the same helpers the real path calls under its one
/// lock each.
#[cfg(test)]
mod state_pool_tests {
    use super::{batch_push, spare_push, state_pool_set};

    /// `VICTORY_STATE_POOL=0` (and only exactly `0`) turns the pool off, so the
    /// old drop-and-per-element-lock path is taken; unset or anything else
    /// keeps it on.
    #[test]
    fn the_state_pool_flag_is_off_only_for_zero() {
        use std::ffi::OsString;
        assert!(state_pool_set(None));
        assert!(state_pool_set(Some(OsString::from("1"))));
        assert!(state_pool_set(Some(OsString::from(""))));
        assert!(state_pool_set(Some(OsString::from("0 "))));
        assert!(!state_pool_set(Some(OsString::from("0"))));
    }

    /// Cleared states are kept up to the cap; the rest are dropped, and a full
    /// pool stays at the cap.
    #[test]
    fn spare_push_keeps_the_cap() {
        let mut spare: Vec<crate::draw::State> = Vec::new();
        let states: Vec<crate::draw::State> = (0..10).map(|_| crate::draw::State::default()).collect();
        spare_push(&mut spare, states, 4);
        assert_eq!(spare.len(), 4);
        let more: Vec<crate::draw::State> = (0..3).map(|_| crate::draw::State::default()).collect();
        spare_push(&mut spare, more, 4);
        assert_eq!(spare.len(), 4);
        spare_push(&mut spare, Vec::new(), 4);
        assert_eq!(spare.len(), 4);
    }

    /// The batched idle push keeps the count cap and the byte budget the
    /// per-element path kept: an item that would exceed either is dropped.
    #[test]
    fn batch_push_keeps_the_count_cap_and_the_byte_budget() {
        let mut pool: Vec<u64> = Vec::new();
        let mut total = 0u64;
        // Budget 600: 100 + 200 + 300 = 600 fits, 400 would overflow.
        batch_push(&mut pool, &mut total, vec![100, 200, 300, 400], |b| *b, 3, 600);
        assert_eq!(pool, vec![100, 200, 300]);
        assert_eq!(total, 600);
        // Count cap alone, with an unbounded byte budget.
        let mut pool2: Vec<u64> = Vec::new();
        let mut total2 = 0u64;
        batch_push(&mut pool2, &mut total2, vec![1, 2, 3, 4], |b| *b, 2, u64::MAX);
        assert_eq!(pool2, vec![1, 2]);
        assert_eq!(total2, 3);
        // Nothing fits a zero cap.
        let mut pool3: Vec<u64> = Vec::new();
        let mut total3 = 0u64;
        batch_push(&mut pool3, &mut total3, vec![1, 2], |b| *b, 0, u64::MAX);
        assert!(pool3.is_empty() && total3 == 0);
    }

    /// An item that does not fit is dropped exactly once during the push (as
    /// the per-element path dropped a host it could not keep): no leak, no
    /// second drop. The kept items are dropped later, with the pool.
    #[test]
    fn batch_push_drops_what_does_not_fit_once() {
        struct Counted(u64, std::rc::Rc<std::cell::Cell<usize>>);
        impl Drop for Counted {
            fn drop(&mut self) {
                self.1.set(self.1.get() + 1);
            }
        }
        let drops = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let mk = |b: u64| Counted(b, drops.clone());
        let mut pool: Vec<Counted> = Vec::new();
        let mut total = 0u64;
        // Cap 2, budget 10: 4 + 4 fit, the third 4 and the 1 are over the cap.
        batch_push(&mut pool, &mut total, vec![mk(4), mk(4), mk(4), mk(1)], |c| c.0, 2, 10);
        assert_eq!(pool.len(), 2);
        assert_eq!(total, 8);
        assert_eq!(drops.get(), 2, "the two that did not fit were dropped once");
        drop(pool);
        assert_eq!(drops.get(), 4, "the kept two are dropped with the pool");
    }
}

#[cfg(test)]
mod barrier_spec_and_priority_tests {
    use super::*;
    use std::ffi::OsStr;

    /// Fix 1: `SYNC_ALL (1)` must NEVER be OR'd with `SYNC_COMPUTE_SHADING (0x80)`
    /// or any other sync bit (would produce illegal `0x81`).
    #[test]
    fn sanitize_never_combines_sync_all_with_other_sync_bits() {
        // Indirect argument with `SyncAfter = SYNC_ALL (1)` stays `1`, NOT `0x81`.
        let (sb, sa, ab, aa) = sanitize_barrier(0x80, 1, 0x10, BARRIER_ACCESS_INDIRECT_ARGUMENT, false);
        assert_eq!((sb, sa), (0x80, 1));
        assert_eq!(ab, 0x10);
        assert_eq!(aa, BARRIER_ACCESS_INDIRECT_ARGUMENT | BARRIER_ACCESS_SHADER_RESOURCE);
        // Same for buffer barrier.
        let (sb_b, sa_b, _, _) = sanitize_barrier(1, 1, 0x10, BARRIER_ACCESS_INDIRECT_ARGUMENT, true);
        assert_eq!((sb_b, sa_b), (1, 1));
        // Input already combining `SYNC_ALL | SYNC_COMPUTE_SHADING` collapses to `1`.
        assert_eq!(safe_sync(0x81), 1);
        let (sb_c, sa_c, _, _) = sanitize_barrier(0x81, 0x81, 0x10, 0x10, false);
        assert_eq!((sb_c, sa_c), (1, 1));
    }

    /// Fix 2: `global_takes` enforces Debug Layer ID 1331 texture-layout
    /// compatibility and rejects asymmetric `NO_ACCESS` on global barriers.
    #[test]
    fn global_takes_widens_id_1331_and_asymmetric_no_access_to_common() {
        // Same-layout pairs accepted:
        assert!(global_takes(0x10, 0x80)); // UAV -> SRV (COMMON layout)
        assert!(global_takes(0x8, 0x8)); // RTV -> RTV (RENDER_TARGET layout)
        assert!(global_takes(0x20, 0x40)); // DSV_W -> DSV_R (DEPTH_STENCIL_WRITE layout)
        assert!(global_takes(0x10, 0)); // UAV -> COMMON (UAV is in COMMON layout)
        assert!(global_takes(0, 0)); // COMMON -> COMMON
        // Cross-layout pairs rejected (Debug Layer ID 1331):
        assert!(!global_takes(0x20, 0x80)); // DSV_W -> SRV
        assert!(!global_takes(0x8, 0x80)); // RTV -> SRV
        assert!(!global_takes(0x8, 0)); // RTV -> COMMON
        assert!(!global_takes(0, 0x80)); // COMMON -> SRV
        // Asymmetric NO_ACCESS rejected:
        assert!(!global_takes(0x10, BARRIER_ACCESS_NO_ACCESS));
        assert!(!global_takes(BARRIER_ACCESS_NO_ACCESS, 0x80));
        // `sanitize_barrier` widens incompatible global barriers to COMMON -> COMMON:
        assert_eq!(
            sanitize_barrier(0x40, 0x10, 0x8, 0x80, false),
            (0x40, 0x10, BARRIER_ACCESS_COMMON, BARRIER_ACCESS_COMMON)
        );
        assert_eq!(
            sanitize_barrier(0x80, 0x1, 0x10, BARRIER_ACCESS_NO_ACCESS, false),
            (0x80, 0x1, BARRIER_ACCESS_COMMON, BARRIER_ACCESS_COMMON)
        );
    }

    /// Fix 3: `push_scoped_global` deduplicates via `global_subsumes` and never
    /// OR-merges incompatible access masks into an illegal ID 1331 combination.
    #[test]
    fn push_scoped_global_uses_subsumption_without_illegal_or_merge() {
        let mut out = Vec::new();
        // Two valid global barriers with identical syncs (`SYNC_ALL -> SYNC_ALL`),
        // but incompatible layouts: RTV->RTV and UAV->SRV. Must NOT merge into
        // `(RTV|UAV) -> (RTV|SRV)`!
        push_scoped_global(&mut out, 1, 1, 0x8, 0x8);
        push_scoped_global(&mut out, 1, 1, 0x10, 0x80);
        assert_eq!(out.len(), 2);
        assert_eq!((out[0].access_before, out[0].access_after), (0x8, 0x8));
        assert_eq!((out[1].access_before, out[1].access_after), (0x10, 0x80));
        // A strictly subsumed barrier (narrower syncs & matching access) is skipped.
        push_scoped_global(&mut out, 0x80, 0x80, 0x10, 0x80);
        assert_eq!(out.len(), 2);
        // A full `SYNC_ALL -> SYNC_ALL, COMMON -> COMMON` subsumes both existing entries.
        push_scoped_global(&mut out, 1, 1, 0, 0);
        assert_eq!(out.len(), 1);
        assert_eq!((out[0].sync_before, out[0].sync_after, out[0].access_before, out[0].access_after), (1, 1, 0, 0));
    }

    #[test]
    fn record_priority_parsing_and_phase_rules() {
        assert_eq!(parse_record_priority_mode(None), 0);
        assert_eq!(parse_record_priority_mode(Some(OsStr::new(""))), 0);
        assert_eq!(parse_record_priority_mode(Some(OsStr::new("0"))), 0);
        assert_eq!(parse_record_priority_mode(Some(OsStr::new("off"))), 0);
        assert_eq!(parse_record_priority_mode(Some(OsStr::new("1"))), 1);
        assert_eq!(parse_record_priority_mode(Some(OsStr::new(" ON "))), 1);
        assert_eq!(parse_record_priority_mode(Some(OsStr::new("ab"))), 2);
        assert_eq!(parse_record_priority_mode(Some(OsStr::new("AB"))), 2);
        assert_eq!(parse_record_priority_mode(Some(OsStr::new("bogus"))), 0);

        assert!(!record_priority_wanted(0, false));
        assert!(!record_priority_wanted(0, true));
        assert!(record_priority_wanted(1, false));
        assert!(record_priority_wanted(1, true));
        assert!(!record_priority_wanted(2, false));
        assert!(record_priority_wanted(2, true));
    }
}
