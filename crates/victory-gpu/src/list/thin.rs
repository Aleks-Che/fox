//! List calls that only write down their arguments (`VICTORY_THIN=1`); what
//! they mean is worked out by threads of ours, beside the title's.
//!
//! Why: the title makes 45,000 to 60,000 list calls a frame. Each was
//! translated inside the call, 3.5 us of it, 160 to 190 ms of processor time a
//! frame on the title's five recording threads; its own code between the calls
//! is a tenth of that. Nothing else of the title's frame could go on
//! meanwhile: recording took 55 of 65 ms, and behind it the card stood idle
//! for half the frame (timeline waits-3). On the console such a call writes a
//! few words into the list's memory and the card reads them when the list
//! runs. So it is here now: a call appends its arguments (and copies of what
//! they point at) to a stream of words; threads of ours run the stream, call
//! by call and in order, through the list methods there were before, on a list
//! of ours ([`Recording::back`]) that the title never sees. They begin while
//! the title still records (every [`CHUNK`] words are handed over), several
//! lists at a time. A submission goes into the line of submissions
//! (`crate::queue::behind`) as it was made, by the recordings' names; the
//! thread that serves the line goes on with it when they are translated.
//!
//! What may be looked at later than before, and why that is all right: all
//! that the card of the console looks at when the list runs (descriptor heaps,
//! constants, upload memory, indirect arguments): it must stay as it is until
//! the list has run, and no fence behind the list is set before. What D3D12
//! reads at the call is copied at the call: the arrays and structures passed,
//! and the render target and depth views, whose slots may be written again
//! right after. Objects named (pipelines, resources) must live until the list
//! has run; a recording the title resets or releases without submitting it is
//! not run any further.

use super::*;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::*};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use crate::descriptor::RtvRecord;
use crate::draw::{IndexView, VertexView};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D12::D3D12_VIEWPORT;

/// Calls COM `IUnknown::AddRef` (vtable slot 1) on a non-null object pointer.
///
/// Ported from VODKA (`larp-gpu/src/list/thin.rs`, GPL-3.0-or-later).
///
/// # Safety
/// `ptr` must be null or point to a live COM `Object` whose vtable slot 1 is `AddRef`.
#[inline]
unsafe fn com_add_ref(ptr: This) {
    if ptr.is_null() {
        return;
    }
    // SAFETY: every console/host COM object starts with a vtable pointer whose
    // slot 1 is `extern "system" fn(This) -> u32` (`AddRef`).
    let vtable = unsafe { (*ptr).table() };
    let add_ref: extern "system" fn(This) -> u32 = unsafe { std::mem::transmute(*vtable.add(1)) };
    add_ref(ptr);
}

/// Calls COM `IUnknown::Release` (vtable slot 2) on a non-null object pointer.
///
/// # Safety
/// `ptr` must match a prior [`com_add_ref`] call on a live COM `Object`.
#[inline]
unsafe fn com_release(ptr: This) {
    if ptr.is_null() {
        return;
    }
    let vtable = unsafe { (*ptr).table() };
    let release: extern "system" fn(This) -> u32 = unsafe { std::mem::transmute(*vtable.add(2)) };
    release(ptr);
}

fn release_refs(refs: Vec<usize>) {
    for ptr in refs {
        // SAFETY: every entry came from `Front::retain`, which called `com_add_ref`.
        unsafe { com_release(ptr as This) };
    }
}

/// Words after which a stream is handed to the translating threads.
const CHUNK: usize = 1024;

/// Whether list calls are only written down (`VICTORY_THIN=1`; needs the line
/// of submissions, which it turns on).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        wanted() && crate::host::host().is_some() && crate::queue::line_on() && {
            start();
            true
        }
    })
}

/// How a list that binds a decoration bake pipeline is translated
/// (`VICTORY_THIN_BAKE`; default `2`):
/// - `0`: asynchronously on worker threads as before;
/// - `1`: synchronously on the calling thread once this list's prior chunks
///   have caught up;
/// - `2`: as `1`, after draining all other live recordings so earlier lists'
///   bindless texture uploads never race ahead of the bake draw.
fn in_order() -> u8 {
    static ON: OnceLock<u8> = OnceLock::new();
    *ON.get_or_init(|| match std::env::var("VICTORY_THIN_BAKE").ok().as_deref().map(str::trim) {
        Some("0") => 0,
        Some("1") => 1,
        _ => 2,
    })
}

/// Whether binding `pipeline` switches this list to inline translation.
fn bakes(pipeline: This) -> bool {
    in_order() > 0 && !pipeline.is_null() && crate::draw::bake_pipeline(pipeline)
}

/// Whether it is asked for.
pub(crate) fn wanted() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_THIN").is_some_and(|v| v == "1"))
}

/// What a title list keeps: the recording being written and the words of it
/// not handed over yet.
#[derive(Default)]
pub(super) struct Front {
    recording: Option<Arc<Recording>>,
    words: Vec<u64>,
    /// COM objects (`Pipeline`, `Resource`, `Heap`, `Signature`, ...) referenced
    /// by `words` that have been `AddRef`d on the title thread and will move
    /// into [`Recording`]'s `inner.refs` at [`Self::hand_over`] or [`Self::run_here`].
    refs: Vec<usize>,
    /// Last object retained for this recording (avoids redundant atomics on
    /// repeated binds of the same PSO/heap).
    last_ref: usize,
    /// Start index in `words` of the last plain op written, for `VICTORY_THIN_COALESCE`.
    last: Option<usize>,
    closed: bool,
    submitted: bool,
    /// Calls are translated inline on the calling thread ([`in_order`]).
    here: bool,
}

impl Drop for Front {
    fn drop(&mut self) {
        self.leave();
    }
}

impl Front {
    /// Pins a COM object pointer (`Pipeline`, `Resource`, `Heap`, `Signature`, ...)
    /// until this recording finishes translating or drops, preventing UAF on
    /// `victory-list-*` translator threads if the title frees the object early.
    #[inline]
    fn retain(&mut self, ptr: This) {
        if self.closed || self.recording.is_none() || ptr.is_null() {
            return;
        }
        let addr = ptr as usize;
        if addr == self.last_ref {
            return;
        }
        // SAFETY: title is actively passing this COM pointer into a list call.
        unsafe { com_add_ref(ptr) };
        self.refs.push(addr);
        self.last_ref = addr;
    }

    /// Lets go of the recording there is: one never submitted is not run any
    /// further.
    fn leave(&mut self) {
        if let Some(recording) = self.recording.take()
            && !self.submitted
        {
            recording.abandoned.store(true, Release);
        }
        // Only this unfinished chunk is still ours. Handed-off chunks moved
        // out of `self.words` and their boxed uploads/external closures belong
        // to the recording/translator.
        drop_untranslated_boxes(&self.words);
        self.words.clear();
        self.last = None;
        self.here = false;
        self.last_ref = 0;
        let refs = std::mem::take(&mut self.refs);
        if !refs.is_empty() {
            release_refs(refs);
        }
    }

    /// Begins a recording, with `pipeline` bound.
    pub(super) fn begin(&mut self, kind: u32, pipeline: This) {
        self.leave();
        let recording = Arc::new(Recording::new(kind));
        {
            let mut live = held(&LIVE);
            if live.len() >= 256 && live.len().is_power_of_two() {
                live.retain(|r| r.strong_count() > 0);
            }
            live.push(Arc::downgrade(&recording));
        }
        self.recording = Some(recording);
        self.closed = false;
        self.submitted = false;
        self.here = false;
        self.bound(bakes(pipeline));
        self.retain(pipeline);
        self.put(RESET, &[pipeline as u64]);
    }

    /// Switches between inline translation (while a bake pipeline is bound)
    /// and asynchronous worker translation ([`in_order`]).
    fn bound(&mut self, bakes: bool) {
        if bakes == self.here || self.closed {
            return;
        }
        if !bakes {
            self.here = false;
            return;
        }
        let Some(recording) = self.recording.clone() else { return };
        self.hand_over();
        let began = std::time::Instant::now();
        if in_order() >= 2 {
            let live: Vec<Arc<Recording>> = held(&LIVE).iter().filter_map(std::sync::Weak::upgrade).collect();
            for other in live.iter().filter(|r| !Arc::ptr_eq(r, &recording)) {
                other.caught_up();
            }
        }
        recording.caught_up();
        STATS[5].fetch_add(began.elapsed().as_micros() as u64, Relaxed);
        self.here = true;
    }

    /// Translates the call just written inline on this thread ([`Self::here`]).
    fn run_here(&mut self) {
        let Some(recording) = &self.recording else { return };
        self.last = None;
        let words = std::mem::take(&mut self.words);
        let refs = std::mem::take(&mut self.refs);
        if !refs.is_empty() {
            held(&recording.inner).refs.extend(refs);
        }
        let draw = words.first().is_some_and(|&w| {
            let op = w & 0xffff;
            op == Plain::DRAW as u64 || op == Plain::DRAW_INDEXED as u64 || op == Plain::EXECUTE_INDIRECT as u64
        });
        STATS[4].fetch_add(u64::from(draw), Relaxed);
        recording.translate_one(words);
    }

    #[inline]
    fn put(&mut self, op: u64, args: &[u64]) {
        if self.closed || self.recording.is_none() {
            return;
        }
        if coalesce() && repeats(&self.words, self.last, op, args) {
            REPEATS.fetch_add(1, Relaxed);
            return;
        }
        self.last = Some(self.words.len());
        self.words.push(op | (args.len() as u64) << 16);
        self.words.extend_from_slice(args);
        if self.here {
            self.run_here();
        } else if self.words.len() >= CHUNK {
            self.hand_over();
        }
    }

    /// [`Self::put`] of some words and then the bytes of some things.
    fn put_with(&mut self, op: u64, args: &[u64], blobs: &[&[u8]]) {
        if self.closed || self.recording.is_none() {
            return;
        }
        let at = self.words.len();
        self.last = None;
        self.words.push(0);
        self.words.extend_from_slice(args);
        for blob in blobs {
            let from = self.words.len();
            self.words.resize(from + blob.len().div_ceil(8), 0);
            // SAFETY: the words just made hold the bytes; plain data.
            unsafe {
                std::ptr::copy_nonoverlapping(blob.as_ptr(), self.words.as_mut_ptr().add(from).cast(), blob.len())
            };
        }
        let len = (self.words.len() - at - 1) as u64;
        self.words[at] = op | len << 16;
        if self.here {
            self.run_here();
        } else if self.words.len() >= CHUNK {
            self.hand_over();
        }
    }

    fn hand_over(&mut self) {
        let Some(recording) = &self.recording else { return };
        self.last = None;
        if self.words.is_empty() && self.refs.is_empty() {
            return;
        }
        let refs = std::mem::take(&mut self.refs);
        if self.words.is_empty() {
            let mut inner = held(&recording.inner);
            if inner.closed {
                drop(inner);
                release_refs(refs);
            } else {
                inner.refs.extend(refs);
            }
            return;
        }
        let fresh = take_word_buf();
        let words = std::mem::replace(&mut self.words, fresh);
        CHUNKS.fetch_add(1, Relaxed);
        let schedule = {
            let mut inner = held(&recording.inner);
            inner.chunks.push(words);
            inner.advance(&recording.handed);
            if !refs.is_empty() {
                inner.refs.extend(refs);
            }
            !std::mem::replace(&mut inner.scheduled, true)
        };
        if schedule {
            held(&READY).push_back(recording.clone());
            WORK.notify_one();
        }
    }

    /// Hands over what is written and waits until it is translated: the calls
    /// made so far have reached the list of ours when this returns. Used for
    /// the copies that must take effect now (into a full-screen video frame),
    /// whose source the title writes again for the next one.
    fn flush(&mut self) {
        let Some(recording) = self.recording.clone() else { return };
        self.hand_over();
        let upto = recording.handed.load(Acquire);
        recording.flush_to(upto);
    }

    fn close(&mut self) {
        if self.closed {
            return;
        }
        self.put(CLOSE, &[]);
        self.closed = true;
        self.hand_over();
    }
}

/// Streams' memory to use again (capped at 1,024 buffers and [`POOL_BYTES`]).
static WORDS: Mutex<Pool> = Mutex::new(Pool::new());

/// The most bytes of streams [`WORDS`] keeps: prevents unbounded RSS growth if
/// streams temporarily grow to `16 * CHUNK` words.
const POOL_BYTES: usize = 8 << 20;

/// Streams kept to use again, at most 1,024 and [`POOL_BYTES`].
struct Pool {
    streams: Vec<Vec<u64>>,
    bytes: usize,
}

impl Pool {
    const fn new() -> Self {
        Pool { streams: Vec::new(), bytes: 0 }
    }

    fn take(&mut self) -> Option<Vec<u64>> {
        let s = self.streams.pop()?;
        self.bytes -= s.capacity() * 8;
        Some(s)
    }

    /// Moves `s` into the pool only if it fits; rejected buffers remain with
    /// the caller so they drop outside the [`WORDS`] lock.
    fn keep(&mut self, s: &mut Vec<u64>) {
        let bytes = s.capacity() * 8;
        if self.streams.len() < 1024 && s.capacity() <= 16 * CHUNK && self.bytes + bytes <= POOL_BYTES {
            s.clear();
            self.bytes += bytes;
            self.streams.push(std::mem::take(s));
        }
    }
}

/// Thread-local word-buffer cache so recording & translator threads recycle
/// chunks without hitting the global [`WORDS`] mutex on every hand-over.
const TLS_WORDS_MAX: usize = 8;
const TLS_WORDS_BATCH: usize = 4;

thread_local! {
    static TLS_WORDS: std::cell::RefCell<Vec<Vec<u64>>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn take_word_buf() -> Vec<u64> {
    if let Ok(Some(buf)) = TLS_WORDS.try_with(|c| c.borrow_mut().pop()) {
        return buf;
    }
    let mut pulled = [const { None }; TLS_WORDS_BATCH];
    let mut n = 0;
    {
        let mut pool = held(&WORDS);
        while n < TLS_WORDS_BATCH {
            if let Some(s) = pool.take() {
                pulled[n] = Some(s);
                n += 1;
            } else {
                break;
            }
        }
    }
    if n == 0 {
        return Vec::with_capacity(CHUNK + 256);
    }
    let first = pulled[0].take().unwrap();
    if n > 1 {
        let _ = TLS_WORDS.try_with(|c| {
            let mut local = c.borrow_mut();
            for slot in &mut pulled[1..n] {
                if let Some(s) = slot.take() {
                    local.push(s);
                }
            }
        });
    }
    first
}
/// Recordings with words to translate.
static READY: Mutex<VecDeque<Arc<Recording>>> = Mutex::new(VecDeque::new());
static WORK: Condvar = Condvar::new();

/// Ordinary hand-offs stay FIFO. A worker draining a long background list
/// checks for blocked submissions only between complete chunks (#811).
const WORKER_QUANTUM: usize = 4;
static SUBMITTING: AtomicUsize = AtomicUsize::new(0);

fn early_priority() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        matches!(
            std::env::var("VICTORY_THIN_EARLY_PRIORITY").ok().as_deref().map(str::trim),
            Some("1" | "on" | "true")
        )
    })
}

fn largest_first() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        matches!(
            std::env::var("VICTORY_THIN_LARGEST_FIRST").ok().as_deref().map(str::trim),
            Some("1" | "on" | "true")
        )
    })
}

pub(crate) struct Submission;

impl Submission {
    pub(crate) fn begin() -> Self {
        SUBMITTING.fetch_add(1, AcqRel);
        Self
    }
}

impl Drop for Submission {
    fn drop(&mut self) {
        SUBMITTING.fetch_sub(1, Release);
    }
}

fn take_required(ready: &mut VecDeque<Arc<Recording>>) -> Option<Arc<Recording>> {
    let index = ready.iter().position(|r| r.required.load(Acquire))?;
    ready.remove(index)
}

fn take_ready(ready: &mut VecDeque<Arc<Recording>>, submitting: bool) -> Option<Arc<Recording>> {
    if submitting && let Some(required) = take_required(ready) {
        return Some(required);
    }
    ready.pop_front()
}

/// Called with the current recording's `inner` lock held, before taking its
/// next chunk. The old owner stops translating it here; the new owner will see
/// `scheduled = true`, the published back list, and the remaining chunks in order.
fn handoff(
    ready: &mut VecDeque<Arc<Recording>>,
    current: &Arc<Recording>,
) -> Option<Arc<Recording>> {
    if current.required.load(Acquire) || current.waiters.load(Acquire) != 0 {
        return None;
    }
    let next = take_required(ready)?;
    ready.push_back(current.clone());
    Some(next)
}

/// Recordings begun, for [`Front::bound`] draining prior recordings.
static LIVE: Mutex<Vec<std::sync::Weak<Recording>>> = Mutex::new(Vec::new());
/// Lists of ours nobody uses, closed.
static BACKS: Mutex<Vec<usize>> = Mutex::new(Vec::new());
/// Since the last line of the log: streams handed over; calls translated and
/// the microseconds that took (all threads), recordings translated,
/// recordings let go of in the middle, bake draws translated inline, and
/// microseconds waited before them.
static CHUNKS: AtomicU64 = AtomicU64::new(0);
static STATS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
/// Longest single recording's cumulative translation time since the last
/// frame-rate line, packed as `(elapsed_us << 24) | calls.min(0xFF_FFFF)`.
static MAX_REC_PACKED: AtomicU64 = AtomicU64::new(0);

/// Number of coarse op-category timers tracked per `VICTORY_THIN` translation.
const CATS: usize = 8;
const CAT_DRAW: usize = 0;
const CAT_IND: usize = 1;
const CAT_DISP: usize = 2;
const CAT_BAR: usize = 3;
const CAT_COPY: usize = 4;
const CAT_STATE: usize = 5;
const CAT_RST: usize = 6;
const CAT_CLS: usize = 7;

/// Cumulative per-op-category microseconds across all `VICTORY_THIN` threads
/// since the last frame-rate line (populated when `profiling()` is true).
static CAT_US: [AtomicU64; CATS] = [const { AtomicU64::new(0) }; CATS];
/// Cumulative per-draw-phase microseconds across all `VICTORY_THIN` threads
/// since the last frame-rate line (`crate::draw::THIN_PROF_BUCKETS`).
static DRAW_US: [AtomicU64; crate::draw::THIN_PROF_BUCKETS] =
    [const { AtomicU64::new(0) }; crate::draw::THIN_PROF_BUCKETS];

#[derive(Default, Clone, Copy)]
struct MaxRecDetail {
    us: u64,
    calls: u64,
    cat_us: [u64; CATS],
    draw_us: [u64; crate::draw::THIN_PROF_BUCKETS],
}

static MAX_REC_DETAIL: Mutex<MaxRecDetail> = Mutex::new(MaxRecDetail {
    us: 0,
    calls: 0,
    cat_us: [0; CATS],
    draw_us: [0; crate::draw::THIN_PROF_BUCKETS],
});

/// Whether lightweight per-category `VICTORY_THIN` + `draw` timing breakdown
/// is active (true whenever INFO logging is enabled, zero overhead otherwise).
#[inline]
pub(crate) fn profiling() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| tracing::enabled!(tracing::Level::INFO))
}

#[inline]
fn op_category(op: u64) -> usize {
    if op == Plain::DRAW as u64
        || op == Plain::DRAW_INDEXED as u64
        || op == Plain::DISPATCH_MESH as u64
        || op == Plain::DISPATCH_MESH_X as u64
    {
        CAT_DRAW
    } else if op == Plain::EXECUTE_INDIRECT as u64 {
        CAT_IND
    } else if op == Plain::DISPATCH as u64 || op == Plain::DISPATCH_X as u64 {
        CAT_DISP
    } else if op == BARRIER || op == BARRIER_GROUPS || op == Plain::SYNC as u64 {
        CAT_BAR
    } else if op == Plain::COPY_BUFFER as u64
        || op == Plain::COPY_RESOURCE as u64
        || op == Plain::COPY_RESOURCE_X as u64
        || op == Plain::COPY_MEMORY as u64
        || op == Plain::RESOLVE as u64
        || op == Plain::RESOLVE_QUERIES as u64
        || op == COPY_TEXTURE
        || op == CLEAR_RTV
        || op == CLEAR_DSV
    {
        CAT_COPY
    } else if op == RESET {
        CAT_RST
    } else if op == CLOSE {
        CAT_CLS
    } else {
        CAT_STATE
    }
}

fn held<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// One recording of a title list: what was written of it and not translated
/// yet, and the list of ours it goes to.
pub(crate) struct Recording {
    kind: u32,
    inner: Mutex<Inner>,
    /// Translated to its end.
    done: AtomicBool,
    /// Set when a blocking submission or lane wait needs this recording.
    required: AtomicBool,
    /// Number of threads currently waiting on [`Self::moved`]; avoids calling
    /// `Condvar::notify_all()` on every chunk when no thread is waiting.
    waiters: AtomicU32,
    /// Mirror of `inner.back` for lock-free reads once created.
    back_ptr: AtomicUsize,
    moved: Condvar,
    abandoned: AtomicBool,
    /// Streams handed over, and streams translated (mutated under `inner`).
    handed: AtomicU64,
    translated: AtomicU64,
    /// Cumulative translation microseconds spent on this recording across chunks.
    elapsed_us: AtomicU64,
    /// Cumulative list calls translated on this recording across chunks.
    calls: AtomicU64,
    /// Per-op-category cumulative microseconds for this recording.
    cat_us: [AtomicU64; CATS],
    /// Per-draw-phase cumulative microseconds for this recording.
    draw_us: [AtomicU64; crate::draw::THIN_PROF_BUCKETS],
}

#[derive(Default)]
struct Inner {
    /// Translated chunks sit in `[..finished]`, pending chunks in `[finished..]`.
    /// Commands can reference inline data in translated chunks until `CLOSE`.
    chunks: Vec<Vec<u64>>,
    finished: usize,
    /// COM objects (`This`) pinned via `AddRef` for the duration of this
    /// recording; released after `CLOSE` finishes translating or on `Drop`.
    refs: Vec<usize>,
    /// It is among [`READY`] or being translated.
    scheduled: bool,
    /// The list of ours (0: none yet).
    back: usize,
    /// Callers waiting on intermediate chunk progress (`flush_to`, `caught_up`).
    /// Submitters only need `CLOSE` and must not be woken on intermediate chunks.
    progress_waiters: usize,
    /// That list was closed by the stream.
    closed: bool,
}

impl Inner {
    fn needs_wake(&self, closed: bool, waiters: &AtomicU32) -> bool {
        self.progress_waiters != 0 || (closed && waiters.load(Acquire) != 0)
    }

    /// Only advance these counters under the recording lock. With writers
    /// serialized, a release store publishes the new count to waiters.
    fn advance(&mut self, count: &AtomicU64) {
        count.store(count.load(Relaxed).wrapping_add(1), Release);
    }

    fn has_pending(&self) -> bool {
        self.finished < self.chunks.len()
    }

    /// Takes the next pending chunk while leaving its slot in `chunks` so
    /// [`Self::finish_chunk`] can restore it without shifting the vector.
    fn next_chunk(&mut self) -> Option<Vec<u64>> {
        self.chunks.get_mut(self.finished).map(std::mem::take)
    }

    fn finish_chunk(&mut self, words: Vec<u64>) {
        debug_assert!(self.chunks[self.finished].is_empty());
        self.chunks[self.finished] = words;
        self.finished += 1;
    }

    /// Inserts an inline-translated chunk (`VICTORY_THIN_BAKE`) at the boundary
    /// between translated and pending chunks, preserving `[..finished]` invariant.
    fn push_finished(&mut self, words: Vec<u64>) {
        if self.finished == self.chunks.len() {
            self.chunks.push(words);
        } else {
            self.chunks.insert(self.finished, words);
        }
        self.finished += 1;
    }

    fn take_finished(&mut self) -> Vec<Vec<u64>> {
        let mut chunks = std::mem::take(&mut self.chunks);
        let finished = std::mem::take(&mut self.finished);
        // `CLOSE` normally ends the stream; leave any trailing chunks queued.
        if finished < chunks.len() {
            self.chunks = chunks.split_off(finished);
        }
        chunks
    }

    fn take_all(&mut self) -> Vec<Vec<u64>> {
        let mut chunks = std::mem::take(&mut self.chunks);
        let finished = std::mem::take(&mut self.finished);
        if finished < chunks.len() {
            // Return pending buffers before translated ones; a panicking
            // translator already dropped its in-flight buffer (leaving empty).
            chunks.rotate_left(finished);
            if chunks[0].is_empty() {
                chunks.remove(0);
            }
        }
        chunks
    }
}

impl Recording {
    fn new(kind: u32) -> Self {
        Recording {
            kind,
            inner: Mutex::default(),
            done: AtomicBool::new(false),
            required: AtomicBool::new(false),
            waiters: AtomicU32::new(0),
            back_ptr: AtomicUsize::new(0),
            moved: Condvar::new(),
            abandoned: AtomicBool::new(false),
            handed: AtomicU64::new(0),
            translated: AtomicU64::new(0),
            elapsed_us: AtomicU64::new(0),
            calls: AtomicU64::new(0),
            cat_us: [const { AtomicU64::new(0) }; CATS],
            draw_us: [const { AtomicU64::new(0) }; crate::draw::THIN_PROF_BUCKETS],
        }
    }

    pub(crate) fn done(&self) -> bool {
        self.done.load(Acquire)
    }

    /// Takes this recording out of [`READY`] if no worker has taken it yet, so
    /// the caller can translate it inline ([`Self::run_guarded`]).
    fn claim(self: &Arc<Self>) -> bool {
        let mut ready = held(&READY);
        match ready.iter().position(|r| Arc::ptr_eq(r, self)) {
            Some(i) => {
                ready.remove(i);
                true
            }
            None => false,
        }
    }

    fn wait_for_change(
        &self,
        mut inner: std::sync::MutexGuard<'_, Inner>,
        whole: bool,
        timeout: std::time::Duration,
    ) -> bool {
        if !whole {
            inner.progress_waiters += 1;
        }
        self.waiters.fetch_add(1, AcqRel);
        let (mut inner, result) = self.moved.wait_timeout(inner, timeout).unwrap_or_else(|e| e.into_inner());
        self.waiters.fetch_sub(1, Release);
        if !whole {
            inner.progress_waiters -= 1;
        }
        !result.timed_out()
    }

    /// Waits until it is translated, stealing it inline from [`READY`] if idle.
    pub(crate) fn wait(self: &Arc<Self>) {
        if self.done() {
            return;
        }
        let t0 = std::time::Instant::now();
        let _sub = Submission::begin();
        self.required.store(true, Release);
        loop {
            if self.done() {
                break;
            }
            if self.claim() {
                self.run_guarded();
                continue;
            }
            let inner = held(&self.inner);
            if self.done() {
                break;
            }
            self.wait_for_change(inner, true, std::time::Duration::from_millis(2));
        }
        crate::host::note_hitch_us(
            crate::host::HITCH_THIN_WAIT,
            t0.elapsed().as_micros() as u64,
        );
    }

    /// Waits until stream `upto` has been translated.
    fn flush_to(self: &Arc<Self>, upto: u64) {
        if self.translated.load(Acquire) >= upto {
            return;
        }
        let t0 = std::time::Instant::now();
        loop {
            if self.translated.load(Acquire) >= upto {
                break;
            }
            if self.claim() {
                self.run_guarded();
                continue;
            }
            let inner = held(&self.inner);
            if self.translated.load(Acquire) >= upto {
                break;
            }
            self.wait_for_change(inner, false, std::time::Duration::from_millis(2));
        }
        crate::host::note_hitch_us(
            crate::host::HITCH_THIN_WAIT,
            t0.elapsed().as_micros() as u64,
        );
    }

    /// The list of ours it went to (null: it was never begun).
    pub(crate) fn back(&self) -> This {
        let p = self.back_ptr.load(Acquire);
        if p != 0 {
            return p as This;
        }
        held(&self.inner).back as This
    }

    fn run_guarded(self: &Arc<Self>) {
        // An inline caller must finish its work before returning.
        let _ = self.run_slice(false);
    }

    fn run_slice(self: &Arc<Self>, worker: bool) -> Option<Arc<Self>> {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.run(worker)))
            .unwrap_or_else(|_| crate::host::fail(format_args!("a thread that translates lists panicked")))
    }

    fn finish_closed(&self) {
        let us = self.elapsed_us.load(Relaxed);
        let calls = self.calls.load(Relaxed);
        let packed = (us << 24) | calls.min(0xFF_FFFF);
        let prev = MAX_REC_PACKED.fetch_max(packed, Relaxed);
        if profiling() && packed > prev {
            let mut detail = held(&MAX_REC_DETAIL);
            if us > detail.us {
                detail.us = us;
                detail.calls = calls;
                for i in 0..CATS {
                    detail.cat_us[i] = self.cat_us[i].load(Relaxed);
                }
                for i in 0..crate::draw::THIN_PROF_BUCKETS {
                    detail.draw_us[i] = self.draw_us[i].load(Relaxed);
                }
            }
        }
        STATS[2].fetch_add(1, Relaxed);
        crate::queue::line_moved();
    }

    /// Translates what there is. Combines recording the previous chunk's
    /// completion with taking the next chunk under a single `self.inner` lock.
    /// On a worker thread, cooperatively hands off after [`WORKER_QUANTUM`]
    /// chunks if a blocking submission has a `required` recording waiting.
    fn run(self: &Arc<Self>, worker: bool) -> Option<Arc<Self>> {
        let mut completed = 0usize;
        let mut prev: Option<(Vec<u64>, bool)> = None;
        let mut back: This = std::ptr::null();
        loop {
            let (chunk, wake_done) = {
                let mut inner = held(&self.inner);
                if let Some((done_chunk, closed)) = prev.take() {
                    inner.finish_chunk(done_chunk);
                    inner.advance(&self.translated);
                    let wake = inner.needs_wake(closed, &self.waiters);
                    if closed {
                        inner.closed = true;
                        let kept = inner.take_finished();
                        let next_chunk = inner.next_chunk();
                        let refs = if next_chunk.is_none() {
                            inner.scheduled = false;
                            std::mem::take(&mut inner.refs)
                        } else {
                            Vec::new()
                        };
                        self.done.store(true, Release);
                        drop(inner);
                        if wake {
                            self.moved.notify_all();
                        }
                        give_back(kept);
                        if !refs.is_empty() {
                            release_refs(refs);
                        }
                        self.finish_closed();
                        (next_chunk?, false)
                    } else {
                        completed += 1;
                        if worker
                            && completed.is_multiple_of(WORKER_QUANTUM)
                            && inner.has_pending()
                            && !wake
                            && !self.required.load(Acquire)
                            && SUBMITTING.load(Acquire) != 0
                            && let Ok(mut ready) = READY.try_lock()
                            && let Some(next) = handoff(&mut ready, self)
                        {
                            return Some(next);
                        }
                        let next_chunk = inner.next_chunk();
                        if next_chunk.is_none() {
                            inner.scheduled = false;
                            drop(inner);
                            if wake {
                                self.moved.notify_all();
                            }
                            return None;
                        }
                        (next_chunk.unwrap(), wake)
                    }
                } else {
                    let Some(chunk) = inner.next_chunk() else {
                        inner.scheduled = false;
                        let wake = self.waiters.load(Acquire) != 0;
                        drop(inner);
                        if wake {
                            self.moved.notify_all();
                        }
                        return None;
                    };
                    if inner.back == 0 {
                        let b = back_list(self.kind) as usize;
                        inner.back = b;
                        self.back_ptr.store(b, Release);
                    }
                    back = inner.back as This;
                    (chunk, false)
                }
            };
            if wake_done {
                self.moved.notify_all();
            }
            let closed = self.translate_on(back, &chunk);
            prev = Some((chunk, closed));
        }
    }

    /// Waits until all chunks handed over before this call have been translated.
    fn caught_up(self: &Arc<Self>) {
        let target = self.handed.load(Acquire);
        loop {
            if self.translated.load(Acquire) >= target {
                return;
            }
            if self.claim() {
                self.run_guarded();
                continue;
            }
            let inner = held(&self.inner);
            if self.translated.load(Acquire) >= target {
                return;
            }
            self.wait_for_change(inner, false, std::time::Duration::from_millis(2));
        }
    }

    /// Translates `words` inline on the calling thread ([`Front::here`]).
    fn translate_one(&self, words: Vec<u64>) {
        let back = {
            let mut inner = held(&self.inner);
            if inner.back == 0 {
                let b = back_list(self.kind) as usize;
                inner.back = b;
                self.back_ptr.store(b, Release);
            }
            inner.back as This
        };
        let closed = self.translate_on(back, &words);
        let mut inner = held(&self.inner);
        inner.push_finished(words);
        let wake = inner.needs_wake(closed, &self.waiters);
        if closed {
            inner.closed = true;
            let kept = inner.take_finished();
            let refs = std::mem::take(&mut inner.refs);
            self.done.store(true, Release);
            drop(inner);
            if wake {
                self.moved.notify_all();
            }
            give_back(kept);
            if !refs.is_empty() {
                release_refs(refs);
            }
            self.finish_closed();
        } else {
            drop(inner);
        }
    }

    fn translate_on(&self, back: This, stream: &[u64]) -> bool {
        #[cfg(feature = "tracy")]
        let _zone = victory_tracy::zone!("thin list: replay");
        let prof = profiling();
        if prof {
            let _ = crate::draw::thin_prof_take();
        }
        let began = std::time::Instant::now();
        let (calls, closed, cat_ns) = translate(back, stream, prof, || self.abandoned.load(Acquire));
        crate::host::flush_thread_retired();
        let us = began.elapsed().as_micros() as u64;
        self.elapsed_us.fetch_add(us, Relaxed);
        self.calls.fetch_add(calls, Relaxed);
        if prof {
            for (i, &ns) in cat_ns.iter().enumerate() {
                let c_us = ns / 1000;
                if c_us > 0 {
                    self.cat_us[i].fetch_add(c_us, Relaxed);
                    CAT_US[i].fetch_add(c_us, Relaxed);
                }
            }
            let draw_ns = crate::draw::thin_prof_take();
            for (i, &ns) in draw_ns.iter().enumerate() {
                let d_us = ns / 1000;
                if d_us > 0 {
                    self.draw_us[i].fetch_add(d_us, Relaxed);
                    DRAW_US[i].fetch_add(d_us, Relaxed);
                }
            }
        }
        STATS[0].fetch_add(calls, Relaxed);
        STATS[1].fetch_add(us, Relaxed);
        closed
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        let inner = self.inner.get_mut().unwrap_or_else(|e| e.into_inner());
        if inner.back != 0 {
            if !inner.closed {
                // Left in the middle.
                STATS[3].fetch_add(1, Relaxed);
                super::close(inner.back as This);
            }
            const BACKS_MOST: usize = 256;
            let keep = {
                let mut backs = held(&BACKS);
                (backs.len() < BACKS_MOST).then(|| backs.push(inner.back)).is_some()
            };
            if !keep {
                // SAFETY: `back_list` made it with `Box::into_raw`; nobody uses it.
                unsafe { drop(Box::from_raw(inner.back as *mut List)) };
            }
        }
        // Only untranslated chunks (`chunks[finished..]`) still own raw boxes
        // from `UPLOAD`/`EXTERNAL`; translated chunks (`chunks[..finished]`)
        // already transferred ownership inside `translate`.
        for chunk in inner.chunks.get(inner.finished..).unwrap_or(&[]) {
            drop_untranslated_boxes(chunk);
        }
        // A partial recording can still refer to its words while `close` flushes it.
        give_back(inner.take_all());
        let refs = std::mem::take(&mut inner.refs);
        if !refs.is_empty() {
            release_refs(refs);
        }
    }
}

fn give_back(streams: Vec<Vec<u64>>) {
    give_back_to(streams, &WORDS);
}

fn give_back_to(streams: Vec<Vec<u64>>, pool: &Mutex<Pool>) {
    if streams.is_empty() {
        return;
    }
    let mut streams = streams.into_iter();
    let _ = TLS_WORDS.try_with(|c| {
        let mut local = c.borrow_mut();
        while local.len() < TLS_WORDS_MAX {
            let Some(mut s) = streams.next() else { break };
            if s.capacity() <= 16 * CHUNK {
                s.clear();
                local.push(s);
            }
        }
    });
    if streams.len() != 0 {
        let mut words = held(pool);
        // Leave rejected buffers in the iterator to be freed after unlocking.
        for s in streams.as_mut_slice() {
            words.keep(s);
        }
    }
}

/// A list of ours, closed.
fn back_list(kind: u32) -> This {
    if let Some(back) = held(&BACKS).pop() {
        // SAFETY: a list of ours nobody uses.
        unsafe { (*(back as *mut List)).kind = kind };
        return back as This;
    }
    let list: This = Box::into_raw(super::boxed(kind, std::ptr::null(), false)).cast_const().cast();
    super::close(list);
    list
}

thread_local! {
    /// This thread is one of our `victory-list-*` translator workers.
    static TRANSLATOR: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(super) fn is_translator() -> bool {
    TRANSLATOR.get()
}

fn start() {
    // Cap default workers at half the logical processors (2..=8) so smaller
    // CPUs are not oversubscribed while 16+-thread machines keep 8 workers.
    let default_threads = std::thread::available_parallelism()
        .map(|n| (n.get() / 2).clamp(2, 8))
        .unwrap_or(4);
    let threads = std::env::var("VICTORY_THIN_THREADS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(default_threads)
        .clamp(1, 32);
    let boost_prio = !matches!(
        std::env::var("VICTORY_THIN_PRIORITY").ok().as_deref().map(str::trim),
        Some("0" | "normal" | "off" | "NORMAL" | "OFF")
    );
    for i in 0..threads {
        let worker = move || {
            TRANSLATOR.set(true);
            crate::cores::keep_many_on_fast_cores("victory-list");
            crate::queue::no_drain_here();
            if boost_prio {
                // SAFETY: plain call on our own translator thread.
                unsafe {
                    use windows::Win32::System::Threading::{
                        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
                    };
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
                }
            }
            loop {
                let mut recording = {
                    let mut ready = held(&READY);
                    loop {
                        if let Some(r) = take_ready(&mut ready, SUBMITTING.load(Acquire) != 0) {
                            break r;
                        }
                        ready = WORK.wait(ready).unwrap_or_else(|e| e.into_inner());
                    }
                };
                while let Some(next) = recording.run_slice(true) {
                    recording = next;
                }
            }
        };
        // A draw can compile the pipeline it needs on this thread (`make_here`),
        // so reserve an 8 MiB stack by default (`VICTORY_WORKER_STACK_MB`, #905).
        if let Err(e) = crate::pipeline::worker_builder()
            .name(format!("victory-list-{i}"))
            .spawn(worker)
        {
            tracing::warn!(error = %e, "a thread less to translate lists");
        }
    }
    tracing::info!(
        threads,
        largest_first = largest_first(),
        priority = if boost_prio { "above_normal" } else { "normal" },
        "list calls are written down and translated by threads of ours (VICTORY_THIN=1)"
    );
}

/// Pulls queued recordings of `pending` to the front of `queue` (sorting
/// largest-first when `by_size` is true) and optionally claims the first one
/// for the caller to translate inline (`steal_first`).
///
/// Adapted from VODKA (`larp-gpu/src/list/thin.rs`, GPL-3.0-or-later).
fn promote_pending_inner(
    pending: &mut [Arc<Recording>],
    queue: &Mutex<VecDeque<Arc<Recording>>>,
    by_size: bool,
    steal_first: bool,
) -> Option<Arc<Recording>> {
    if by_size && pending.len() > 1 {
        pending.sort_by_cached_key(|r| {
            std::cmp::Reverse(r.handed.load(Relaxed).saturating_sub(r.translated.load(Relaxed)))
        });
    }
    let mut promoted: Vec<Arc<Recording>> = Vec::with_capacity(pending.len());
    let mut ready = held(queue);
    if ready.is_empty() {
        return None;
    }
    for rec in pending {
        if !rec.done()
            && let Some(pos) = ready.iter().position(|r| Arc::ptr_eq(r, rec))
            && let Some(r) = ready.remove(pos)
        {
            promoted.push(r);
        }
    }
    let mut ordered = promoted.into_iter();
    let first = if steal_first { ordered.next() } else { None };
    for r in ordered.rev() {
        ready.push_front(r);
    }
    first
}

fn promote_pending(
    pending: &mut [Arc<Recording>],
    queue: &Mutex<VecDeque<Arc<Recording>>>,
    by_size: bool,
) -> Option<Arc<Recording>> {
    promote_pending_inner(pending, queue, by_size, true)
}

/// Drains a submitted batch of recordings to completion: promotes all still-queued
/// items to the front of [`READY`] (largest-first if `VICTORY_THIN_LARGEST_FIRST`),
/// steals any queued recording in this batch inline before sleeping, and signals
/// `SUBMITTING` + `required` so worker threads cooperatively hand off long
/// background lists after [`WORKER_QUANTUM`] chunks.
pub(crate) fn drain_batch(recordings: &[Arc<Recording>]) {
    let mut pending: Vec<Arc<Recording>> = recordings
        .iter()
        .filter(|r| !r.done())
        .cloned()
        .collect();
    if pending.is_empty() {
        return;
    }
    let t0 = std::time::Instant::now();
    let _priority = Submission::begin();
    for r in &pending {
        r.required.store(true, Release);
    }
    if let Some(rec) = promote_pending(&mut pending, &READY, largest_first()) {
        rec.run_guarded();
    }
    loop {
        pending.retain(|r| !r.done());
        if pending.is_empty() {
            break;
        }
        let claimed = {
            let mut ready = held(&READY);
            let mut found = None;
            for rec in &pending {
                if let Some(pos) = ready.iter().position(|r| Arc::ptr_eq(r, rec)) {
                    found = ready.remove(pos);
                    break;
                }
            }
            found
        };
        if let Some(rec) = claimed {
            rec.run_guarded();
            continue;
        }
        let target = &pending[0];
        let inner = held(&target.inner);
        if !target.done() {
            target.wait_for_change(inner, true, std::time::Duration::from_millis(1));
        }
    }
    crate::host::note_hitch_us(
        crate::host::HITCH_THIN_WAIT,
        t0.elapsed().as_micros() as u64,
    );
}

/// Helps a waiting submit lane (`queue/behind.rs`) make progress on a blocking
/// `Job::Lists` batch without blocking on in-flight workers: marks incomplete
/// recordings `required`, promotes queued ones to the front of [`READY`], and
/// steals at most one queued recording to translate inline. Returns `true` if
/// an inline recording was translated (so the lane should re-check immediately).
pub(crate) fn help_batch(recordings: &[Arc<Recording>]) -> bool {
    let mut pending: Vec<Arc<Recording>> = recordings
        .iter()
        .filter(|r| !r.done())
        .cloned()
        .collect();
    if pending.is_empty() {
        return false;
    }
    for r in &pending {
        r.required.store(true, Release);
    }
    if let Some(rec) = promote_pending(&mut pending, &READY, largest_first()) {
        let _priority = Submission::begin();
        rec.run_guarded();
        return true;
    }
    false
}

/// The recordings of submitted lists, in order (one that was not begun is left
/// out). Closes every front list in the batch upfront and promotes already-queued
/// recordings of this submission ahead of unsubmitted background recordings.
pub(crate) fn submitted(lists: &[This]) -> Arc<[Arc<Recording>]> {
    let early = early_priority();
    let mut pending: Vec<Arc<Recording>> = Vec::new();
    let recs: Arc<[Arc<Recording>]> = lists
        .iter()
        .filter(|l| !l.is_null())
        .filter_map(|&l| {
            // SAFETY: the title passes its lists, which nobody records into now.
            let front = unsafe { &mut (*l.cast_mut().cast::<List>()).thin };
            if early
                && let Some(r) = &front.recording
                && !r.done()
            {
                r.required.store(true, Release);
            }
            front.close();
            front.submitted = true;
            let rec = front.recording.clone()?;
            if !rec.done() {
                pending.push(rec.clone());
            }
            Some(rec)
        })
        .collect();
    if !pending.is_empty() {
        let _ = promote_pending_inner(&mut pending, &READY, largest_first(), false);
    }
    recs
}

/// For the frame-rate line.
pub(crate) fn line(frames: f64) {
    if !wanted() || !on() {
        return;
    }
    let s: Vec<f64> = STATS.iter().map(|s| s.swap(0, Relaxed) as f64 / frames).collect();
    let max_packed = MAX_REC_PACKED.swap(0, Relaxed);
    let max_rec_ms = (max_packed >> 24) as f64 / 1000.0;
    let max_rec_calls = max_packed & 0xFF_FFFF;
    tracing::info!(
        "list calls translated by threads of ours per frame (VICTORY_THIN): {:.0} in {:.1} ms (all threads, max list {:.1} ms ({} calls)), {:.1} lists, {:.1} pieces; \
         left in the middle {:.2}; bake inline {:.1} draws ({:.2} ms waited, VICTORY_THIN_BAKE={})",
        s[0],
        s[1] / 1000.0,
        max_rec_ms,
        max_rec_calls,
        s[2],
        CHUNKS.swap(0, Relaxed) as f64 / frames,
        s[3],
        s[4],
        s[5] / 1000.0,
        in_order()
    );
    if profiling() {
        let c: [f64; CATS] = std::array::from_fn(|i| CAT_US[i].swap(0, Relaxed) as f64 / frames / 1000.0);
        let d: [f64; crate::draw::THIN_PROF_BUCKETS] =
            std::array::from_fn(|i| DRAW_US[i].swap(0, Relaxed) as f64 / frames / 1000.0);
        let m = std::mem::take(&mut *held(&MAX_REC_DETAIL));
        tracing::info!(
            "VICTORY_THIN split/frame (ms, all threads): ops [draw {:.1}, ind {:.1}, disp {:.1}, bar {:.1}, copy {:.1}, state {:.1}, rst {:.1}, cls {:.1}] \
             draw [pipe {:.1}, tbl_hit {:.1}, tbl_dyn {:.1}, tbl_make {:.1}, tbl_flush {:.1}, roots {:.1}, vbib {:.1}, clamp {:.1}, api {:.1}] \
             mk [cbv {:.1}, lhit {:.1}, lmiss {:.1}, read {:.1}, null {:.1}]",
            c[CAT_DRAW], c[CAT_IND], c[CAT_DISP], c[CAT_BAR], c[CAT_COPY], c[CAT_STATE], c[CAT_RST], c[CAT_CLS],
            d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7], d[8],
            d[9], d[10], d[11], d[12], d[13],
        );
        if m.us > 0 {
            let mc: [f64; CATS] = std::array::from_fn(|i| m.cat_us[i] as f64 / 1000.0);
            let md: [f64; crate::draw::THIN_PROF_BUCKETS] =
                std::array::from_fn(|i| m.draw_us[i] as f64 / 1000.0);
            tracing::info!(
                "VICTORY_THIN max list {:.1} ms ({} calls): ops [draw {:.1}, ind {:.1}, disp {:.1}, bar {:.1}, copy {:.1}, state {:.1}, rst {:.1}, cls {:.1}] \
                 draw [pipe {:.1}, tbl_hit {:.1}, tbl_dyn {:.1}, tbl_make {:.1}, tbl_flush {:.1}, roots {:.1}, vbib {:.1}, clamp {:.1}, api {:.1}] \
                 mk [cbv {:.1}, lhit {:.1}, lmiss {:.1}, read {:.1}, null {:.1}]",
                m.us as f64 / 1000.0,
                m.calls,
                mc[CAT_DRAW], mc[CAT_IND], mc[CAT_DISP], mc[CAT_BAR], mc[CAT_COPY], mc[CAT_STATE], mc[CAT_RST], mc[CAT_CLS],
                md[0], md[1], md[2], md[3], md[4], md[5], md[6], md[7], md[8],
                md[9], md[10], md[11], md[12], md[13],
            );
        }
    }
}

#[inline]
fn front<'a>(this: This) -> &'a mut Front {
    // SAFETY: the title passes one of our lists; a list is recorded by one
    // thread at a time.
    unsafe { &mut (*this.cast_mut().cast::<List>()).thin }
}

/// An argument as a word.
trait Word: Copy {
    fn word(self) -> u64;
    fn unword(w: u64) -> Self;
    /// Retain any COM object pointer carried by this argument.
    #[inline]
    fn retain(self, _front: &mut Front) {}
}
macro_rules! words {
    ($($t:ty),*) => { $(impl Word for $t {
        #[inline]
        fn word(self) -> u64 { self as u64 }
        #[inline]
        fn unword(w: u64) -> Self { w as $t }
    })* };
}
words!(u8, u32, i32, u64);
impl Word for This {
    #[inline]
    fn word(self) -> u64 {
        self as u64
    }
    #[inline]
    fn unword(w: u64) -> Self {
        w as This
    }
    #[inline]
    fn retain(self, front: &mut Front) {
        front.retain(self);
    }
}
impl Word for f32 {
    #[inline]
    fn word(self) -> u64 {
        u64::from(self.to_bits())
    }
    #[inline]
    fn unword(w: u64) -> Self {
        f32::from_bits(w as u32)
    }
}

/// Whether a state call written again right after itself is left out of the
/// stream (`VICTORY_THIN_COALESCE=0`: off; on by default).
fn coalesce() -> bool {
    crate::toggled!("VICTORY_THIN_COALESCE")
}

/// Calls left out as repeats since the last line of the log.
static REPEATS: AtomicU64 = AtomicU64::new(0);

/// Whether `op` with `args` repeats the plain state-setting call at `last`
/// in `words` with nothing written since (safe for ops up to `SET_PIPELINE`).
fn repeats(words: &[u64], last: Option<usize>, op: u64, args: &[u64]) -> bool {
    op <= Plain::SET_PIPELINE as u64
        && last.is_some_and(|at| {
            words.len() == at + 1 + args.len()
                && words[at] == op | (args.len() as u64) << 16
                && words[at + 1..] == *args
        })
}

/// The methods whose arguments are all plain values: the one the title calls,
/// and the call made of it later.
macro_rules! plain {
    ($($op:ident $name:ident = $was:path, ($($a:ident: $t:ty),*);)*) => {
        #[allow(clippy::upper_case_acronyms, non_camel_case_types)]
        #[repr(u64)]
        enum Plain { $($op),* , END }
        $(extern "system" fn $name(this: This $(, $a: $t)*) {
            let f = front(this);
            $(Word::retain($a, f);)*
            f.put(Plain::$op as u64, &[$(Word::word($a)),*]);
        })*
        /// Whether `op` was one of them; done on `list`.
        #[inline]
        fn run_plain(op: u64, list: This, w: &[u64]) -> bool {
            match op {
                $(n if n == Plain::$op as u64 => {
                    let mut words = w.iter();
                    $(let $a: $t = Word::unword(words.next().copied().unwrap_or(0));)*
                    let _ = words;
                    $was(list $(, $a)*);
                })*
                _ => return false,
            }
            true
        }
    };
}

plain! {
    TOPOLOGY topology = state::topology, (v: u32);
    STENCIL_REF stencil_ref = state::stencil_ref, (v: u32);
    DEPTH_BOUNDS depth_bounds = state::depth_bounds, (min: f32, max: f32);
    COMPUTE_TABLE compute_table = state::compute_table, (slot: u32, handle: u64);
    GRAPHICS_TABLE graphics_table = state::graphics_table, (slot: u32, handle: u64);
    COMPUTE_CONSTANT compute_constant = state::compute_constant, (slot: u32, value: u32, offset: u32);
    GRAPHICS_CONSTANT graphics_constant = state::graphics_constant, (slot: u32, value: u32, offset: u32);
    COMPUTE_VIEW compute_view = state::compute_view, (slot: u32, address: u64);
    GRAPHICS_VIEW graphics_view = state::graphics_view, (slot: u32, address: u64);
    SET_PIPELINE put_pipeline = super::set_pipeline, (pipeline: This);
    CLEAR_STATE put_clear_state = super::clear_state, (pipeline: This);
    DRAW draw = state::draw, (vertices: u32, instances: u32, first: u32, first_instance: u32);
    DRAW_INDEXED draw_indexed = state::draw_indexed, (indices: u32, instances: u32, first: u32, base: i32, first_instance: u32);
    DISPATCH dispatch = state::dispatch, (x: u32, y: u32, z: u32);
    DISPATCH_X dispatch_x = super::dispatch_x, (x: u32, y: u32, z: u32, flags: u32);
    DISPATCH_MESH dispatch_mesh = state::dispatch_mesh, (x: u32, y: u32, z: u32);
    DISPATCH_MESH_X dispatch_mesh_x = state::dispatch_mesh_x, (x: u32, flags: u64, indirect: u64, payload: u64);
    COPY_BUFFER copy_buffer_region = super::copy_buffer_region, (dst: This, dst_offset: u64, src: This, src_offset: u64, len: u64);
    COPY_RESOURCE copy_resource = super::copy_resource, (dst: This, src: This);
    COPY_RESOURCE_X copy_resource_x = super::copy_resource_x, (dst: This, src: This, flags: u32);
    COPY_MEMORY copy_memory = super::copy_memory, (dst: u64, src: u64, len: u64, flags: u32);
    RESOLVE resolve = super::resolve, (dst: This, dst_sub: u32, src: This, src_sub: u32, format: u32);
    BEGIN_QUERY query_begin = super::query_begin, (heap: This, kind: u32, index: u32);
    END_QUERY query_end = super::query_end, (heap: This, kind: u32, index: u32);
    RESOLVE_QUERIES resolve_queries = super::resolve_queries, (heap: This, kind: u32, first: u32, count: u32, buffer: This, offset: u64);
    EXECUTE_INDIRECT execute_indirect = super::execute_indirect, (signature: This, max: u32, arguments: This, offset: u64, count: This, count_offset: u64);
    WRITE32 write32 = super::write32, (address: u64, value: u32, flush: u32, flags: u32);
    WRITE64 write64 = super::write64, (address: u64, value: u64, flush: u32, flags: u32);
    WAIT_VALUE wait_value = super::wait_value, (address: u64, comparison: u32, reference: u64);
    WAIT_VALUE64 wait_value64 = super::wait_value64, (address: u64, comparison: u32, reference: u64);
    SYNC sync = super::sync, (flags: u32, control: u32, address: u64, size: u64);
}

const fn after(n: u64) -> u64 {
    Plain::END as u64 + n
}
const RESET: u64 = after(0);
const CLOSE: u64 = after(1);
const UPLOAD: u64 = after(2);
const BARRIER: u64 = after(3);
const BARRIER_GROUPS: u64 = after(4);
const VIEWPORTS: u64 = after(5);
const SCISSORS: u64 = after(6);
const BLEND_FACTOR: u64 = after(7);
const HEAPS: u64 = after(8);
const COMPUTE_CONSTANTS: u64 = after(9);
const GRAPHICS_CONSTANTS: u64 = after(10);
const INDEX_BUFFER: u64 = after(11);
const VERTEX_BUFFERS: u64 = after(12);
const TARGETS: u64 = after(13);
const CLEAR_RTV: u64 = after(14);
const CLEAR_DSV: u64 = after(15);
const COPY_TEXTURE: u64 = after(16);
/// Work of ours (`super::external`), boxed.
const EXTERNAL: u64 = after(17);

/// Writes down work of ours at this place of a title list's stream
/// ([`super::external`]); gives it back if the list is not written down.
pub(super) fn put_external(this: This, work: super::External) -> Result<(), super::External> {
    if !wanted() || !on() {
        return Err(work);
    }
    let front = front(this);
    if front.closed || front.recording.is_none() {
        return Err(work);
    }
    front.put(EXTERNAL, &[Box::into_raw(Box::new(work)) as u64]);
    Ok(())
}

/// The bytes of `count` things at `items` (none if null).
fn bytes_of<'a, T>(items: *const T, count: usize) -> &'a [u8] {
    if items.is_null() || count == 0 {
        return &[];
    }
    // SAFETY: the title passes `count` items.
    unsafe { std::slice::from_raw_parts(items.cast(), count * size_of::<T>()) }
}

/// Where the things are in a stream (null for none).
fn at<T>(w: &[u64], from: usize, count: usize) -> *const T {
    if count == 0 || from >= w.len() { std::ptr::null() } else { w[from..].as_ptr().cast() }
}

/// [`at`] where an empty array is not null.
fn at_or<T>(w: &[u64], from: usize) -> *const T {
    // SAFETY: at most one past the end.
    unsafe { w.as_ptr().add(from.min(w.len())).cast() }
}

/// A view's record as it is now (zeros for no view), so that its slot may be
/// written again: the copy stands for the handle.
fn record(handle: u64) -> [u64; RECORD] {
    let mut words = [0u64; RECORD];
    if handle != 0 {
        // SAFETY: a descriptor slot the title passes (they are larger).
        unsafe {
            std::ptr::copy_nonoverlapping(handle as *const u8, words.as_mut_ptr().cast(), size_of::<RtvRecord>())
        };
    }
    words
}
const RECORD: usize = size_of::<RtvRecord>().div_ceil(8);

extern "system" fn set_pipeline(this: This, pipeline: This) {
    // Before it is written down: the bind switches to inline translation for
    // decoration bake pipelines, or back to worker threads for others.
    front(this).bound(bakes(pipeline));
    put_pipeline(this, pipeline);
}
pub(super) extern "system" fn clear_state(this: This, pipeline: This) {
    front(this).bound(bakes(pipeline));
    put_clear_state(this, pipeline);
}
extern "system" fn list_close(this: This) -> HRESULT {
    front(this).close();
    S_OK
}
extern "system" fn list_reset(this: This, allocator: This, pipeline: This) -> HRESULT {
    if allocator.is_null() {
        return E_INVALIDARG;
    }
    super::recording_priority();
    // SAFETY: the title passes one of our lists.
    let kind = unsafe { (*this.cast::<List>()).kind };
    front(this).begin(kind, pipeline);
    S_OK
}
extern "system" fn list_reset_x(this: This, allocator: This, pipeline: This, _flags: u32) -> HRESULT {
    list_reset(this, allocator, pipeline)
}
extern "system" fn allocate_upload(this: This, size: u64, alignment: u64) -> *mut u8 {
    let align = usize::try_from(alignment).unwrap_or(0).max(16);
    let Some(len) = usize::try_from(size).ok().and_then(|s| s.checked_add(align)) else {
        return std::ptr::null_mut();
    };
    if this.is_null() || !align.is_power_of_two() {
        return std::ptr::null_mut();
    }
    let front = front(this);
    if front.closed || front.recording.is_none() {
        return std::ptr::null_mut();
    }
    let Some(mut block) = Upload::new(len) else {
        return std::ptr::null_mut();
    };
    let start = block.start();
    // SAFETY: the offset is below `align`, so `size` bytes fit after it.
    let place = unsafe { start.add(start.align_offset(align)) };
    front.put(UPLOAD, &[Box::into_raw(Box::new(block)) as u64]);
    place
}
extern "system" fn barrier(this: This, count: u32, barriers: *const Barrier) -> u32 {
    if !barriers.is_null() {
        let f = front(this);
        // SAFETY: the title passes `count` barriers.
        let slice = unsafe { std::slice::from_raw_parts(barriers, count as usize) };
        for b in slice {
            f.retain(b.first);
            if b.kind == 1 {
                f.retain(b.second as This);
            }
        }
        f.put_with(BARRIER, &[u64::from(count)], &[bytes_of(barriers, count as usize)]);
    }
    0
}
extern "system" fn barrier_groups(this: This, count: u32, groups: *const u8) {
    if count > 0 && crate::host::place::narrow_groups() {
        match super::pack_barrier_groups(count, groups) {
            super::PackedGroups::Skip => {
                crate::host::place::NARROW_STATS[1].fetch_add(1, Relaxed);
                // Keep a zero-item marker so replay still invokes `state.synced()`.
                front(this).put(BARRIER_GROUPS, &[1u64 << 63]);
                return;
            }
            super::PackedGroups::Narrow(items) => {
                let f = front(this);
                for item in &items {
                    f.retain(item.resource);
                }
                f.put_with(
                    BARRIER_GROUPS,
                    &[u64::from(items.len() as u32) | (1u64 << 63)],
                    &[bytes_of(items.as_ptr(), items.len())],
                );
                return;
            }
            super::PackedGroups::Global => {}
        }
    }
    front(this).put(BARRIER_GROUPS, &[u64::from(count)]);
}
extern "system" fn viewports(this: This, count: u32, items: *const D3D12_VIEWPORT) {
    let count = if items.is_null() { 0 } else { count };
    front(this).put_with(VIEWPORTS, &[u64::from(count)], &[bytes_of(items, count as usize)]);
}
extern "system" fn scissors(this: This, count: u32, items: *const RECT) {
    let count = if items.is_null() { 0 } else { count };
    front(this).put_with(SCISSORS, &[u64::from(count)], &[bytes_of(items, count as usize)]);
}
extern "system" fn blend_factor(this: This, factor: *const [f32; 4]) {
    let given = !factor.is_null();
    front(this).put_with(BLEND_FACTOR, &[u64::from(given)], &[bytes_of(factor, usize::from(given))]);
}
extern "system" fn heaps(this: This, count: u32, items: *const This) {
    let count = if items.is_null() { 0 } else { count };
    let f = front(this);
    if count > 0 {
        // SAFETY: the title passes `count` descriptor heap pointers.
        for &heap in unsafe { std::slice::from_raw_parts(items, count as usize) } {
            f.retain(heap);
        }
    }
    f.put_with(HEAPS, &[u64::from(count)], &[bytes_of(items, count as usize)]);
}
fn constants(this: This, op: u64, slot: u32, count: u32, values: *const u32, offset: u32) {
    let count = if values.is_null() { 0 } else { count };
    front(this).put_with(
        op,
        &[u64::from(slot) | u64::from(offset) << 32, u64::from(count)],
        &[bytes_of(values, count as usize)],
    );
}
extern "system" fn compute_constants(this: This, slot: u32, count: u32, values: *const u32, offset: u32) {
    constants(this, COMPUTE_CONSTANTS, slot, count, values, offset);
}
extern "system" fn graphics_constants(this: This, slot: u32, count: u32, values: *const u32, offset: u32) {
    constants(this, GRAPHICS_CONSTANTS, slot, count, values, offset);
}
extern "system" fn index_buffer(this: This, view: *const IndexView) {
    let given = !view.is_null();
    front(this).put_with(INDEX_BUFFER, &[u64::from(given)], &[bytes_of(view, usize::from(given))]);
}
extern "system" fn vertex_buffers(this: This, start: u32, count: u32, views: *const VertexView) {
    let given = !views.is_null();
    front(this).put_with(
        VERTEX_BUFFERS,
        &[u64::from(start) | u64::from(count) << 32, u64::from(given)],
        &[bytes_of(views, count as usize)],
    );
}
extern "system" fn targets(this: This, count: u32, handles: *const u64, one_range: i32, depth: *const u64) {
    let count = if handles.is_null() { 0 } else { (count as usize).min(8) };
    // SAFETY: the title passes a handle or null.
    let depth = unsafe { depth.as_ref() }.copied().unwrap_or(0);
    let mut records = [0u64; RECORD * 9];
    let mut present = 0u64;
    for i in 0..count {
        // SAFETY: the title passes `count` handles, or the first of a range
        // of views of 128 bytes.
        let handle = unsafe { if one_range != 0 { *handles + 128 * i as u64 } else { *handles.add(i) } };
        present |= u64::from(handle != 0) << i;
        records[i * RECORD..(i + 1) * RECORD].copy_from_slice(&record(handle));
    }
    records[count * RECORD..(count + 1) * RECORD].copy_from_slice(&record(depth));
    let records = &records[..(count + 1) * RECORD];
    front(this).put_with(
        TARGETS,
        &[count as u64, present, u64::from(depth != 0)],
        &[bytes_of(records.as_ptr(), records.len())],
    );
}
extern "system" fn clear_rtv(this: This, handle: u64, color: *const [f32; 4], count: u32, rects: *const Rect) {
    if handle == 0 || color.is_null() {
        return;
    }
    let count = if rects.is_null() { 0 } else { count };
    let view = record(handle);
    front(this).put_with(
        CLEAR_RTV,
        &[u64::from(count)],
        &[bytes_of(view.as_ptr(), RECORD), bytes_of(color, 1), bytes_of(rects, count as usize)],
    );
}
extern "system" fn clear_dsv(
    this: This,
    handle: u64,
    flags: u32,
    depth: f32,
    stencil: u8,
    count: u32,
    rects: *const Rect,
) {
    if handle == 0 {
        return;
    }
    let count = if rects.is_null() { 0 } else { count };
    let view = record(handle);
    front(this).put_with(
        CLEAR_DSV,
        &[u64::from(count), u64::from(flags) | u64::from(stencil) << 32, Word::word(depth)],
        &[bytes_of(view.as_ptr(), RECORD), bytes_of(rects, count as usize)],
    );
}
extern "system" fn copy_texture_region(
    this: This,
    dst: *const CopyLocation,
    x: u32,
    y: u32,
    z: u32,
    src: *const CopyLocation,
    source_box: *const [u32; 6],
) {
    if dst.is_null() || src.is_null() {
        return;
    }
    let boxed = !source_box.is_null();
    // A copy into a full-screen single-mip image (a decoded video frame): what
    // the list reads must be this copy, so the stream is translated to it
    // before the call returns. Left to the threads, the frame the list reads
    // was the one before (the opening video stopped and went on).
    // SAFETY: checked non-null; the title passes copy locations.
    let (dst_res, src_res) = unsafe { ((*dst).resource, (*src).resource) };
    let video = crate::resource::is_video_frame(dst_res);
    let f = front(this);
    f.retain(dst_res);
    f.retain(src_res);
    f.put_with(
        COPY_TEXTURE,
        &[u64::from(x) | u64::from(y) << 32, u64::from(z) | u64::from(boxed) << 32],
        &[bytes_of(dst, 1), bytes_of(src, 1), bytes_of(source_box, usize::from(boxed))],
    );
    if video {
        f.flush();
    }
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

/// Both translation and abandonment must skip complete payloads, including
/// inline data that happens to look like an upload or external command header.
///
/// Ported from VODKA (`larp-gpu/src/list/thin.rs`, GPL-3.0-or-later).
#[inline]
fn commands(mut stream: &[u64]) -> impl Iterator<Item = (u64, &[u64])> {
    std::iter::from_fn(move || {
        let (&header, rest) = stream.split_first()?;
        let (args, next) = rest.split_at(((header >> 16) as usize).min(rest.len()));
        stream = next;
        Some((header & 0xffff, args))
    })
}

/// Frees raw `Box<Upload>` and `Box<super::External>` pointers embedded in an
/// untranslated word stream (`Front::leave` and untranslated chunks in
/// `Recording::drop`), preventing box/arena leaks when recordings are reset or
/// abandoned before translation (#910).
fn drop_untranslated_boxes(words: &[u64]) {
    for (op, args) in commands(words) {
        if op == UPLOAD {
            if let Some(&ptr) = args.first()
                && ptr != 0
            {
                // SAFETY: `allocate_upload` records each owned `Box<Upload>` once
                // and this chunk was never consumed by `translate`.
                unsafe { drop(Box::from_raw(ptr as *mut Upload)) };
            }
        } else if op == EXTERNAL
            && let Some(&ptr) = args.first()
            && ptr != 0
        {
            // SAFETY: `put_external` records each owned `Box<External>` once
            // and this chunk was never consumed by `translate`.
            unsafe { drop(Box::from_raw(ptr as *mut super::External)) };
        }
    }
}

/// Makes the calls of a stream on `list`: how many, whether the last one
/// closed it, and per-category nanoseconds when `prof` is true. Once `left`
/// says so only what must not be lost is done.
fn translate(list: This, stream: &[u64], prof: bool, left: impl Fn() -> bool) -> (u64, bool, [u64; CATS]) {
    let (mut calls, mut closed) = (0, false);
    let mut cat_ns = [0u64; CATS];
    let mut skip = left();
    for (op, w) in commands(stream) {
        calls += 1;
        if calls % 64 == 0 {
            skip = left();
        }
        let op_start = prof.then(std::time::Instant::now);
        if op == UPLOAD {
            // SAFETY: made by `allocate_upload`, named once.
            let block = *unsafe { Box::from_raw(w[0] as *mut Upload) };
            // SAFETY: a list of ours.
            let uploads = unsafe { &(*list.cast::<List>()).uploads };
            held(uploads).push(block);
            if let Some(t) = op_start {
                cat_ns[CAT_STATE] += t.elapsed().as_nanos() as u64;
            }
            continue;
        }
        if op == EXTERNAL {
            // SAFETY: made by `put_external`, named once.
            let work = *unsafe { Box::from_raw(w[0] as *mut super::External) };
            // (A recording let go of drops it unrun.)
            if !skip {
                super::run_external(list, work);
            }
            if let Some(t) = op_start {
                cat_ns[CAT_STATE] += t.elapsed().as_nanos() as u64;
            }
            continue;
        }
        if skip && op != CLOSE && op != RESET {
            continue;
        }
        if run_plain(op, list, w) {
            if let Some(t) = op_start {
                cat_ns[op_category(op)] += t.elapsed().as_nanos() as u64;
            }
            continue;
        }
        let n = w.first().map_or(0, |&n| n as usize);
        match op {
            RESET => {
                // (Only whether there is an allocator is looked at.)
                let allocator: This = std::ptr::NonNull::<u64>::dangling().as_ptr().cast_const().cast();
                super::reset(list, allocator, w[0] as This);
            }
            CLOSE => {
                super::close(list);
                closed = true;
            }
            BARRIER => {
                super::barrier(list, n as u32, at_or(w, 1));
            }
            BARRIER_GROUPS => {
                if w[0] & (1u64 << 63) != 0 {
                    super::replay_narrow_barrier_groups(list, (w[0] & 0xFFFF_FFFF) as usize, at_or(w, 1));
                } else {
                    super::barrier_groups(list, n as u32, std::ptr::null());
                }
            }
            VIEWPORTS => state::viewports(list, n as u32, at(w, 1, n)),
            SCISSORS => state::scissors(list, n as u32, at(w, 1, n)),
            BLEND_FACTOR => state::blend_factor(list, at(w, 1, n)),
            HEAPS => state::heaps(list, n as u32, at(w, 1, n)),
            COMPUTE_CONSTANTS => {
                state::compute_constants(list, w[0] as u32, w[1] as u32, at(w, 2, w[1] as usize), (w[0] >> 32) as u32)
            }
            GRAPHICS_CONSTANTS => {
                state::graphics_constants(list, w[0] as u32, w[1] as u32, at(w, 2, w[1] as usize), (w[0] >> 32) as u32)
            }
            INDEX_BUFFER => state::index_buffer(list, at(w, 1, n)),
            VERTEX_BUFFERS => {
                let views = if w[1] != 0 { at_or(w, 2) } else { std::ptr::null() };
                state::vertex_buffers(list, w[0] as u32, (w[0] >> 32) as u32, views);
            }
            TARGETS => {
                let mut handles = [0u64; 8];
                let place = |k: usize| w[3 + k * RECORD..].as_ptr() as u64;
                for (k, h) in handles.iter_mut().enumerate().take(n) {
                    if w[1] >> k & 1 != 0 {
                        *h = place(k);
                    }
                }
                let depth = if w[2] != 0 { place(n) } else { 0 };
                state::targets(list, n as u32, handles.as_ptr(), 0, &depth);
            }
            CLEAR_RTV => {
                super::clear_rtv(
                    list,
                    w[1..].as_ptr() as u64,
                    at_or(w, 1 + RECORD),
                    n as u32,
                    at(w, 1 + RECORD + 2, n),
                );
            }
            CLEAR_DSV => {
                super::clear_dsv(
                    list,
                    w[3..].as_ptr() as u64,
                    w[1] as u32,
                    Word::unword(w[2]),
                    (w[1] >> 32) as u8,
                    n as u32,
                    at(w, 3 + RECORD, n),
                );
            }
            COPY_TEXTURE => {
                let step = size_of::<CopyLocation>().div_ceil(8);
                let boxed = (w[1] >> 32) as usize;
                super::copy_texture_region(
                    list,
                    at_or(w, 2),
                    w[0] as u32,
                    (w[0] >> 32) as u32,
                    w[1] as u32,
                    at_or(w, 2 + step),
                    at(w, 2 + 2 * step, boxed),
                );
            }
            _ => {}
        }
        if let Some(t) = op_start {
            cat_ns[op_category(op)] += t.elapsed().as_nanos() as u64;
        }
    }
    (calls, closed, cat_ns)
}

/// The table of a list whose calls are written down: that of the others with
/// the methods that record replaced (slots as in [`super::METHODS`]).
pub(super) const fn table(newer: bool) -> [*const (); 160] {
    let mut f = super::list_table(newer);
    let mut i = 0;
    while i < MINE.len() {
        let (slot, method) = MINE[i];
        f[if newer { newer_slot(slot) } else { slot }] = method;
        i += 1;
    }
    if newer {
        f[146] = barrier_groups as *const ();
        f[148] = allocate_upload as *const ();
    }
    f
}

const MINE: [(usize, *const ()); 53] = [
    (9, list_close as *const ()),
    (10, list_reset as *const ()),
    (11, clear_state as *const ()),
    (12, draw as *const ()),
    (13, draw_indexed as *const ()),
    (14, dispatch as *const ()),
    (15, copy_buffer_region as *const ()),
    (16, copy_texture_region as *const ()),
    (17, copy_resource as *const ()),
    (19, resolve as *const ()),
    (20, topology as *const ()),
    (21, viewports as *const ()),
    (22, scissors as *const ()),
    (23, blend_factor as *const ()),
    (24, stencil_ref as *const ()),
    (25, set_pipeline as *const ()),
    (26, barrier as *const ()),
    (28, query_begin as *const ()),
    (29, query_end as *const ()),
    (30, resolve_queries as *const ()),
    (32, heaps as *const ()),
    (35, compute_table as *const ()),
    (36, graphics_table as *const ()),
    (37, compute_constant as *const ()),
    (38, graphics_constant as *const ()),
    (39, compute_constants as *const ()),
    (40, graphics_constants as *const ()),
    (41, compute_view as *const ()),
    (42, graphics_view as *const ()),
    (43, compute_view as *const ()),
    (44, graphics_view as *const ()),
    (45, compute_view as *const ()),
    (46, graphics_view as *const ()),
    (47, index_buffer as *const ()),
    (48, vertex_buffers as *const ()),
    (50, targets as *const ()),
    (51, clear_dsv as *const ()),
    (52, clear_rtv as *const ()),
    (59, execute_indirect as *const ()),
    (60, copy_memory as *const ()),
    (68, depth_bounds as *const ()),
    (69, write32 as *const ()),
    (70, write64 as *const ()),
    (71, wait_value as *const ()),
    (72, wait_value64 as *const ()),
    (78, dispatch_x as *const ()),
    (83, copy_texture_region_x as *const ()),
    (84, copy_resource_x as *const ()),
    (98, dispatch_mesh_x as *const ()),
    (127, dispatch_mesh as *const ()),
    (129, sync as *const ()),
    (130, sync as *const ()),
    (137, list_reset_x as *const ()),
];

#[cfg(test)]
mod tests {
    use super::*;

    /// Every method of the tables that records is written down too: what is
    /// left in both tables alike records nothing.
    #[test]
    fn every_recording_method_is_written_down() {
        const NOTHING: [usize; 14] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 33, 34, 73, 99, 124];
        let mine: Vec<usize> = MINE.iter().map(|m| m.0).collect();
        for (slot, _) in METHODS.iter().chain(MORE_METHODS.iter()) {
            assert!(mine.contains(slot) != NOTHING.contains(slot), "slot {slot}");
        }
        for &slot in &mine {
            assert!(
                METHODS.iter().chain(MORE_METHODS.iter()).any(|m| m.0 == slot),
                "slot {slot} is written down and not there"
            );
        }
    }

    /// Arguments come out of a stream as they went in.
    #[test]
    fn a_stream_gives_back_what_was_written() {
        let mut f = Front::default();
        f.recording = Some(Arc::new(Recording::new(0)));
        f.put(Plain::DRAW_INDEXED as u64, &[3, 1, 0, Word::word(-7i32), 5]);
        let viewport = [1.0f32, 2.0, 3.0, 4.0, 0.0, 1.0];
        f.put_with(VIEWPORTS, &[1], &[bytes_of(viewport.as_ptr(), 6)]);
        f.put_with(COMPUTE_CONSTANTS, &[4 | 2 << 32, 3], &[bytes_of([7u32, 8, 9].as_ptr(), 3)]);
        let s = std::mem::take(&mut f.words);
        assert_eq!((s[0] & 0xffff, s[0] >> 16), (Plain::DRAW_INDEXED as u64, 5));
        assert_eq!(<i32 as Word>::unword(s[4]), -7);
        let w = &s[6..];
        assert_eq!((w[0] & 0xffff, w[0] >> 16, w[1]), (VIEWPORTS, 4, 1));
        // SAFETY: what was written just now.
        assert_eq!(unsafe { *at::<[f32; 6]>(&w[1..], 1, 1) }, viewport);
        let w = &w[5..];
        assert_eq!((w[0] & 0xffff, w[0] >> 16), (COMPUTE_CONSTANTS, 4));
        // SAFETY: as above.
        assert_eq!(unsafe { *at::<[u32; 3]>(&w[1..], 2, 3) }, [7, 8, 9]);
        assert!(at::<u32>(&w[1..], 2, 0).is_null());
    }

    /// A view's record is the one at the call, also if its slot is written
    /// again right after.
    #[test]
    fn a_target_is_the_one_at_the_call() {
        let mut slot = [0x5256_5476u64, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        let kept = record(slot.as_ptr() as u64);
        std::hint::black_box(&mut slot)[1] = 99;
        assert_eq!(kept[1], 2);
        assert_eq!(record(0), [0; RECORD]);
    }

    /// External work put in a stream is taken out once and either run
    /// on the list the stream is translated on, or dropped unrun when the
    /// recording was let go of (or there is no host list).
    #[test]
    fn external_work_is_taken_out_once() {
        use std::sync::atomic::AtomicUsize;
        struct Counted(Arc<AtomicUsize>);
        impl Drop for Counted {
            fn drop(&mut self) {
                self.0.fetch_add(1, Relaxed);
            }
        }
        let dropped = Arc::new(AtomicUsize::new(0));
        let ran = Arc::new(AtomicUsize::new(0));
        let make = || -> super::super::External {
            let guard = Counted(dropped.clone());
            let ran = ran.clone();
            Box::new(move |_| {
                let _kept = &guard;
                ran.fetch_add(1, Relaxed);
                true
            })
        };
        let mut f = Front::default();
        f.recording = Some(Arc::new(Recording::new(0)));
        f.put(EXTERNAL, &[Box::into_raw(Box::new(make())) as u64]);
        f.put(Plain::TOPOLOGY as u64, &[4]);
        f.put(EXTERNAL, &[Box::into_raw(Box::new(make())) as u64]);
        let s = std::mem::take(&mut f.words);
        let (calls, closed, _) = super::translate(std::ptr::null(), &s, false, || true);
        assert_eq!((calls, closed), (3, false));
        assert_eq!((ran.load(Relaxed), dropped.load(Relaxed)), (0, 2));
        // Not let go of, but without a host list behind it: dropped unrun.
        f.put(EXTERNAL, &[Box::into_raw(Box::new(make())) as u64]);
        let s = std::mem::take(&mut f.words);
        let (calls, closed, _) = super::translate(std::ptr::null(), &s, false, || false);
        assert_eq!((calls, closed), (1, false));
        assert_eq!((ran.load(Relaxed), dropped.load(Relaxed)), (0, 3));
        f.recording = None;
    }

    #[test]
    fn front_retains_and_releases_com_refs_with_dedup() {
        use std::sync::atomic::AtomicU32;
        #[repr(C)]
        struct DummyCom {
            object: Object,
            adds: AtomicU32,
            rels: AtomicU32,
        }
        extern "system" fn dummy_add(this: This) -> u32 {
            // SAFETY: test dummy object.
            unsafe { &*this.cast::<DummyCom>() }.adds.fetch_add(1, Relaxed) + 1
        }
        extern "system" fn dummy_rel(this: This) -> u32 {
            // SAFETY: test dummy object.
            unsafe { &*this.cast::<DummyCom>() }.rels.fetch_add(1, Relaxed) + 1
        }
        static DUMMY_TABLE: Table<3> = Table([
            std::ptr::null(),
            dummy_add as *const (),
            dummy_rel as *const (),
        ]);
        let a = DummyCom {
            object: Object::new(&DUMMY_TABLE),
            adds: AtomicU32::new(0),
            rels: AtomicU32::new(0),
        };
        let b = DummyCom {
            object: Object::new(&DUMMY_TABLE),
            adds: AtomicU32::new(0),
            rels: AtomicU32::new(0),
        };
        let pa: This = std::ptr::from_ref(&a).cast();
        let pb: This = std::ptr::from_ref(&b).cast();

        let mut f = Front::default();
        f.recording = Some(Arc::new(Recording::new(0)));
        // Consecutive duplicate `pa` is deduplicated by `last_ref`.
        f.retain(pa);
        f.retain(pa);
        f.retain(pb);
        f.retain(std::ptr::null());
        assert_eq!(a.adds.load(Relaxed), 1);
        assert_eq!(b.adds.load(Relaxed), 1);
        // Dropping `Front` without hand-over releases retained refs.
        f.leave();
        assert_eq!(a.rels.load(Relaxed), 1);
        assert_eq!(b.rels.load(Relaxed), 1);

        // Handed-over refs move into `Recording::inner.refs` and release when
        // `Recording` drops (or closes).
        let rec = Arc::new(Recording::new(0));
        f.recording = Some(rec.clone());
        f.retain(pa);
        f.put(Plain::TOPOLOGY as u64, &[4]);
        let refs = std::mem::take(&mut f.refs);
        held(&rec.inner).refs.extend(refs);
        f.words.clear();
        f.recording = None;
        assert_eq!(a.adds.load(Relaxed), 2);
        assert_eq!(a.rels.load(Relaxed), 1);
        drop(rec);
        assert_eq!(a.rels.load(Relaxed), 2);
    }

    #[test]
    fn word_pool_enforces_byte_cap() {
        let mut pool = Pool::new();
        let mut rejected = 0usize;
        for _ in 0..2000 {
            let mut v = Vec::with_capacity(CHUNK + 256);
            pool.keep(&mut v);
            if v.capacity() != 0 {
                rejected += 1;
            }
        }
        assert!(pool.bytes <= POOL_BYTES);
        assert!(pool.streams.len() <= 1024);
        assert!(rejected > 0, "rejected buffers remain owned by caller for outside-lock drop");
    }

    #[test]
    fn reset_and_drop_release_only_unhanded_uploads() {
        struct Counted(Arc<AtomicUsize>);
        impl Drop for Counted {
            fn drop(&mut self) {
                self.0.fetch_add(1, Relaxed);
            }
        }
        let dropped = Arc::new(AtomicUsize::new(0));
        let make_ext = || -> super::super::External {
            let guard = Counted(dropped.clone());
            Box::new(move |_| {
                let _kept = &guard;
                true
            })
        };

        let mut front = Front::default();
        front.begin(0, std::ptr::null());
        // Record an Upload (verified via upload::block when low-arena) and External.
        let mut u1 = Upload::new(64).expect("upload alloc");
        let addr1 = u1.start() as usize;
        let low1 = crate::upload::block(addr1).is_some();
        front.put(UPLOAD, &[Box::into_raw(Box::new(u1)) as u64]);
        front.put(EXTERNAL, &[Box::into_raw(Box::new(make_ext())) as u64]);
        // Payload words that mimic UPLOAD/EXTERNAL headers must be skipped by command boundaries.
        front.put(RESET, &[UPLOAD | (1 << 16), 0xdead, EXTERNAL | (1 << 16), 0xbeef]);
        front.put(EXTERNAL, &[Box::into_raw(Box::new(make_ext())) as u64]);
        assert_eq!(dropped.load(Relaxed), 0);

        // Resetting calls `leave()` and drops all unhanded UPLOAD and EXTERNAL boxes.
        front.begin(0, std::ptr::null());
        assert_eq!(dropped.load(Relaxed), 2);
        if low1 {
            assert!(crate::upload::block(addr1).is_none());
        }

        // Dropping `Front` with an unhanded chunk also frees its boxes.
        front.put(EXTERNAL, &[Box::into_raw(Box::new(make_ext())) as u64]);
        drop(front);
        assert_eq!(dropped.load(Relaxed), 3);

        // Recording::drop frees ONLY untranslated chunks (`chunks[finished..]`),
        // never double-freeing already-translated chunks (`chunks[..finished]`).
        let rec = Arc::new(Recording::new(0));
        let translated_chunk = vec![
            EXTERNAL | (1 << 16),
            Box::into_raw(Box::new(make_ext())) as u64,
        ];
        let (calls, _, _) = translate(std::ptr::null(), &translated_chunk, false, || true);
        assert_eq!(calls, 1);
        assert_eq!(dropped.load(Relaxed), 4);

        let untranslated_chunk = vec![
            EXTERNAL | (1 << 16),
            Box::into_raw(Box::new(make_ext())) as u64,
        ];
        {
            let mut inner = held(&rec.inner);
            inner.chunks.push(translated_chunk);
            inner.finished = 1;
            inner.chunks.push(untranslated_chunk);
        }
        drop(rec);
        assert_eq!(dropped.load(Relaxed), 5);
    }

    #[test]
    fn promote_pending_pulls_batch_to_front_and_sorts_largest_first() {
        let small = Arc::new(Recording::new(0));
        small.handed.store(1, Relaxed);
        let big = Arc::new(Recording::new(0));
        big.handed.store(5, Relaxed);
        let bg = Arc::new(Recording::new(0));
        bg.handed.store(10, Relaxed);

        let queue = Mutex::new(VecDeque::from([bg.clone(), small.clone(), big.clone()]));
        let mut pending = vec![small.clone(), big.clone()];
        let first = promote_pending(&mut pending, &queue, true).unwrap();
        assert!(Arc::ptr_eq(&first, &big));
        let ready = held(&queue);
        assert_eq!(ready.len(), 2);
        assert!(Arc::ptr_eq(&ready[0], &small));
        assert!(Arc::ptr_eq(&ready[1], &bg));
    }

    #[test]
    fn worker_handoff_yields_background_recording_to_required_one() {
        let bg = Arc::new(Recording::new(0));
        let req = Arc::new(Recording::new(0));
        req.required.store(true, Release);
        let mut ready = VecDeque::from([req.clone()]);
        let next = handoff(&mut ready, &bg).expect("should hand off to required");
        assert!(Arc::ptr_eq(&next, &req));
        assert_eq!(ready.len(), 1);
        assert!(Arc::ptr_eq(&ready[0], &bg));
        // A required recording never yields to another recording.
        assert!(handoff(&mut ready, &req).is_none());
    }
}
