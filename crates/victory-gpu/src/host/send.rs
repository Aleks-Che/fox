//! What goes up to copies in the card's memory goes up as it was when its
//! submission was prepared (`VICTORY_SEND_OWN`, on by default; `0`: as
//! before).
//!
//! The sends were copies out of the copies' CPU sides, which the card makes
//! when it comes to the submission. By then later submissions are prepared
//! (two frames of them with `VICTORY_RELAY`), and their refreshes have
//! written the same CPU sides: the earlier submission's shaders then read a
//! later one's bytes. For what the title's CPU writes that is as on the
//! console (it does not write what the card still reads). But the title's
//! own buffer copies are commands in its lists, and those are done by us
//! when a submission is prepared: "a value to a buffer, a draw that reads
//! it" in one submission and the same with another value in the next is
//! ordinary, and both draws read the second value.
//!
//! So each submission's bytes are taken out of the CPU sides into memory of
//! the submission's own when they are taken from the dirty lists, and the
//! card copies them from there. Runs of a few words, which a refresh that
//! sends only what changed makes many of, go as pairs of offset and value,
//! stored by one dispatch per copy; the others as a copy each.

use super::*;
use crate::shadow::Shadow;

pub(crate) fn own() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SEND_OWN").is_none_or(|v| v != "0"))
}

/// Runs up to this many bytes go as pairs.
const SHORT: usize = 256;

/// Whether a run of `len` bytes at offset `at` of a copy goes as pairs.
fn short(at: usize, len: usize) -> bool {
    len <= SHORT && at.is_multiple_of(4) && len.is_multiple_of(4)
}

/// Whether a run of `len` bytes at offset `at` of a copy in the card's memory
/// is no copy command of its own, but pairs of one dispatch.
pub(crate) fn goes_as_words(at: usize, len: usize) -> bool {
    own() && short(at, len)
}

/// Whether the title's bytes that go in under flights' writes
/// (`Shadow::merge_under_writes`) go in by whole words
/// (`VICTORY_UNDER_WORDS=0`: by the bytes that changed, as before).
///
/// By bytes nearly every run (a float's three low bytes) was a copy command
/// of its own, and a submission with more than 4,096 of them stood until the
/// flights had landed: 4 to 14 ms of a steady frame (session play-1125-0203:
/// "more changed runs than a submission sends up"), for some 20 KB. Whole
/// words are pairs of one dispatch, and are not counted.
///
/// A word is taken to be the title's or the shaders', not shared: where the
/// title changed a byte of a word of which a flight's shader writes another
/// byte, that byte is as it was before the flight. The landing rests on the
/// same ([`crate::shadow::exact_back`]).
pub(crate) fn words_under() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| own() && std::env::var_os("VICTORY_UNDER_WORDS").is_none_or(|v| v != "0"))
}

const SCATTER: &str = r#"
#define RS "RootConstants(num32BitConstants=2, b0), SRV(t0), UAV(u0)"
cbuffer Part : register(b0) { uint at; uint count; };
ByteAddressBuffer pairs : register(t0);
RWByteAddressBuffer card : register(u0);
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    if (id.x >= count) return;
    uint2 p = pairs.Load2(at + id.x * 8u);
    card.Store(p.x, p.y);
}
"#;

struct Pass {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
}

/// Whether the submitting thread leaves the pass to a thread of its own
/// (`VICTORY_SEND_PASS_AWAY=1`, or `VICTORY_SEND_PASS_ASIDE=1`, which asks
/// for the same; off by default): until it is made, the changed words go up
/// as copies, as with `VICTORY_SEND_OWN=0`.
///
/// Made by the submitting thread at its first use, the create can wait in
/// the driver for its shader cache while pipeline workers compile, longer
/// than 30 s in a run with an empty cache. The title's present waits on
/// the submitting thread (`Lane::wait_presents`), so its watchdog ends the
/// run.
fn away() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        ["VICTORY_SEND_PASS_AWAY", "VICTORY_SEND_PASS_ASIDE"]
            .iter()
            .any(|name| std::env::var_os(name).is_some_and(|v| v == "1"))
    })
}

fn pass(host: &Host) -> Option<&'static Pass> {
    static PASS: OnceLock<Option<Pass>> = OnceLock::new();
    if !away() {
        return PASS.get_or_init(|| make_pass(&host.device)).as_ref();
    }
    if let Some(made) = PASS.get() {
        return made.as_ref();
    }
    static ASKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !ASKED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        let device = host.device.clone();
        let began = std::time::Instant::now();
        let spawned = std::thread::Builder::new()
            .name("victory-send-pass".into())
            .spawn(move || {
                PASS.get_or_init(|| make_pass(&device));
                tracing::info!(
                    ms = began.elapsed().as_millis() as u64,
                    "the pass for changed words is made (VICTORY_SEND_PASS_AWAY)"
                );
            });
        if spawned.is_err() {
            return PASS.get_or_init(|| make_pass(&host.device)).as_ref();
        }
    }
    None
}

fn make_pass(device: &ID3D12Device) -> Option<Pass> {
    let code = compile(
        SCATTER,
        windows::core::s!("main"),
        windows::core::s!("cs_5_1"),
    )
    .ok()?;
    // SAFETY: the code lives through the calls; the root signature is
    // inside it.
    unsafe {
        let root: ID3D12RootSignature = device.CreateRootSignature(0, &code).ok()?;
        let pso: ID3D12PipelineState = device
            .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: code.as_ptr().cast(),
                    BytecodeLength: code.len(),
                },
                ..Default::default()
            })
            .ok()?;
        name(&pso, || "victory: changed words sent to the card".into());
        Some(Pass { root, pso })
    }
}

/// Memory a submission's sends come from, mapped.
pub(super) struct Memory {
    buffer: ID3D12Resource,
    data: usize,
    gpu: u64,
    size: u64,
    /// While a submission has it, not the spares: the bytes its request
    /// needed, at the size made for it ([`IN_USE`]).
    lent: Option<u64>,
}

// SAFETY: a D3D12 object (free-threaded) and its mapping, with one owner.
unsafe impl Send for Memory {}

impl Drop for Memory {
    fn drop(&mut self) {
        // A submission's that is let go without coming back (a plan given
        // up) is not in use any more either.
        if let Some(need) = self.lent {
            IN_USE.back(self.size, need);
        }
    }
}

/// What submissions that have run gave back.
static SPARE: Mutex<Vec<Memory>> = Mutex::new(Vec::new());

/// The least send memory made ([`made_for`]).
const LEAST: u64 = 8 << 20;

/// Send memory is made by doubles from [`LEAST`] up to this, and past it in
/// steps of it up to [`BIG`] ([`made_for`]).
const STEP: u64 = 64 << 20;

/// Send memory past this is made at its own size and let go as soon as its
/// submission has run, never kept ([`give_back`]): at world load one
/// submission sends 2 GB and more, which no frame of play sends again, and
/// kept, those buffers held the PC's memory for nothing.
const BIG: u64 = 256 << 20;

/// Size classes of send memory, by doubles from [`LEAST`]: 8 MiB up to
/// 2 GiB, and the last for every one larger.
const CLASSES: usize = 10;

/// The class of `size` bytes of send memory: one not a double (made in
/// [`STEP`]s, or at its own size) is of the double below it.
fn class(size: u64) -> usize {
    ((size.max(LEAST).ilog2() - LEAST.ilog2()) as usize).min(CLASSES - 1)
}

/// What submissions have of send memory now, and the most they had at once
/// since the sweep before ([`InUse::roll`]): of each class, how many; and
/// the bytes their requests needed, at the sizes made for them. Memory past
/// [`BIG`] is not counted: it is never kept.
struct InUse {
    now: [AtomicU32; CLASSES],
    most: [AtomicU32; CLASSES],
    need_now: std::sync::atomic::AtomicU64,
    need_most: std::sync::atomic::AtomicU64,
}

impl InUse {
    const fn new() -> Self {
        Self {
            now: [const { AtomicU32::new(0) }; CLASSES],
            most: [const { AtomicU32::new(0) }; CLASSES],
            need_now: std::sync::atomic::AtomicU64::new(0),
            need_most: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// A submission took memory of `size` bytes for a request that needed
    /// `need` ([`made_for`]; less than `size` when a bigger spare was free).
    fn lend(&self, size: u64, need: u64) {
        let class = class(size);
        let now = self.now[class].fetch_add(1, Ordering::Relaxed) + 1;
        self.most[class].fetch_max(now, Ordering::Relaxed);
        let need = self.need_now.fetch_add(need, Ordering::Relaxed) + need;
        self.need_most.fetch_max(need, Ordering::Relaxed);
    }

    /// Memory [`InUse::lend`] counted came back (or was let go).
    fn back(&self, size: u64, need: u64) {
        let _ = self.now[class(size)].fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1));
        let _ = self.need_now.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| Some(n.saturating_sub(need)));
    }

    /// The most in use at once since the last call, and what is in use now;
    /// the next count starts from that.
    fn roll(&self) -> Sweep {
        let out = self.need_now.load(Ordering::Relaxed);
        Sweep {
            most: std::array::from_fn(|class| {
                self.most[class].swap(self.now[class].load(Ordering::Relaxed), Ordering::Relaxed)
            }),
            need: self.need_most.swap(out, Ordering::Relaxed),
            out,
        }
    }
}

static IN_USE: InUse = InUse::new();

/// One sweep's [`InUse::roll`]: of each class the most in use at once, the
/// most bytes needed at once, and the bytes in use at the sweep.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Sweep {
    most: [u32; CLASSES],
    need: u64,
    out: u64,
}

/// The last sweeps ([`tick`]), the newest last.
static SEEN: Mutex<std::collections::VecDeque<Sweep>> = Mutex::new(std::collections::VecDeque::new());

/// For how many sweeps (once a second) send memory in use is remembered
/// (`VICTORY_SEND_KEEP_SECONDS`, 10 by default): under pressure the spares
/// keep, of each class, as many as were in use at once in that time
/// ([`trim_line`]). `0`: none is, and they go down to the hot floor, as
/// before.
fn keep_sweeps() -> usize {
    static SWEEPS: OnceLock<usize> = OnceLock::new();
    *SWEEPS.get_or_init(|| {
        std::env::var("VICTORY_SEND_KEEP_SECONDS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(10)
            .min(600)
    })
}

/// Since the last sweep: send memory made, its bytes; let go, its bytes.
static CHURN: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Once a sweep, under pressure or not: what submissions had in use at once
/// since the sweep before is remembered for [`trim`]; what was made and let
/// go meanwhile is said.
pub(super) fn tick() {
    let sweep = IN_USE.roll();
    remember(
        &mut SEEN.lock().unwrap_or_else(|e| e.into_inner()),
        sweep,
        keep_sweeps(),
    );
    let [made, made_bytes, gone, gone_bytes] = std::array::from_fn(|i| CHURN[i].swap(0, Ordering::Relaxed));
    if made + gone > 0 {
        let spare: u64 = SPARE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|m| m.size)
            .sum();
        tracing::info!(
            made,
            made_mib = made_bytes >> 20,
            let_go = gone,
            let_go_mib = gone_bytes >> 20,
            spare_mib = spare >> 20,
            needed_at_once_mib = sweep.need >> 20,
            "submission send memory since the last sweep (VICTORY_SEND_OWN)"
        );
    }
}

/// [`tick`]'s window: `sweep` joins `seen`, which keeps the last `sweeps`.
fn remember(seen: &mut std::collections::VecDeque<Sweep>, sweep: Sweep, sweeps: usize) {
    seen.push_back(sweep);
    while seen.len() > sweeps {
        seen.pop_front();
    }
}

/// Of each class, the most in use at once in any sweep of `seen`.
fn wanted(seen: &std::collections::VecDeque<Sweep>) -> [u32; CLASSES] {
    seen.iter().fold([0; CLASSES], |most, sweep| {
        std::array::from_fn(|class| most[class].max(sweep.most[class]))
    })
}

/// The bytes of spares that stay under pressure whatever was in use lately,
/// the smallest ([`staying`]): the hot floor.
const HOT_FLOOR: u64 = 16 << 20;

/// Free RAM from which the whole of [`kept`] may stay beyond what the
/// window used ([`room`]).
const ROOMY: u64 = 8 << 30;

/// The bytes of spares that may stay under pressure beyond what the window
/// used: `cap` (what [`kept`] allows) by the share of [`ROOMY`] that is
/// `free`.
fn room(cap: u64, free: u64) -> u64 {
    (u128::from(cap) * u128::from(free.min(ROOMY)) / u128::from(ROOMY)) as u64
}

/// At most this much is kept (of the card's memory, with [`on_card`]); a
/// fraction of it on a small host (`crate::residency::small_host_ram`).
/// `VICTORY_SEND_SPARE_MB` sets it instead (`0`: none kept, all is freed
/// when its submission has run).
fn kept() -> u64 {
    static ASKED: OnceLock<Option<u64>> = OnceLock::new();
    let asked = *ASKED.get_or_init(|| {
        std::env::var("VICTORY_SEND_SPARE_MB")
            .ok()
            .and_then(|v| v.trim().parse().ok())
    });
    kept_for(asked, on_card(), crate::residency::small_host_ram())
}

/// [`kept`] for a limit asked in MiB, [`on_card`], and `small_host_ram`.
fn kept_for(asked_mb: Option<u64>, card: bool, small: bool) -> u64 {
    match asked_mb {
        Some(mb) => mb.saturating_mul(1 << 20),
        None => match (card, small) {
            (true, true) => 64 << 20,
            (true, false) => 256 << 20,
            (false, true) => 128 << 20,
            (false, false) => 768 << 20,
        },
    }
}

/// Under host memory pressure the spares go down to what submissions used
/// lately ([`trim_line`]), whatever RAM is free, and beyond that to what the
/// free RAM allows ([`room`]); all of them go when commit is critical. The
/// sweep calls this with the others, and those let go are released on a
/// thread of their own ([`let_go`]).
pub(super) fn trim() {
    let critical = crate::residency::critical_commit();
    let free = if critical {
        0
    } else {
        crate::residency::system_memory().map_or(0, |m| m[1])
    };
    let line = trim_line(
        critical,
        &SEEN.lock().unwrap_or_else(|e| e.into_inner()),
        free,
        kept(),
    );
    let going: Vec<Memory> = {
        let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
        let sizes: Vec<u64> = spare.iter().map(|m| m.size).collect();
        let (stay, going): (Vec<_>, Vec<_>) = std::mem::take(&mut *spare)
            .into_iter()
            .zip(staying(&sizes, &line))
            .partition(|(_, stays)| *stays);
        *spare = stay.into_iter().map(|(m, _)| m).collect();
        going.into_iter().map(|(m, _)| m).collect()
    };
    let_go(going);
    if critical {
        SPARE_PLANS.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

/// What a trim keeps ([`staying`]).
#[derive(Debug, PartialEq)]
struct Line {
    /// Of each class, this many, whatever RAM is free.
    wanted: [u32; CLASSES],
    /// Then the smallest others until the spares are at least these bytes,
    need: u64,
    /// or within these.
    floor: u64,
    /// Then the smallest others while those are within these bytes.
    room: u64,
}

/// [`trim`]'s line from the last sweeps `seen`, with `free` bytes of RAM
/// free and [`kept`]'s `cap`; nothing at all when commit is `critical`, the
/// hot floor alone with no window (`VICTORY_SEND_KEEP_SECONDS=0`).
fn trim_line(critical: bool, seen: &std::collections::VecDeque<Sweep>, free: u64, cap: u64) -> Line {
    if critical {
        return Line { wanted: [0; CLASSES], need: 0, floor: 0, room: 0 };
    }
    let Some(last) = seen.back() else {
        return Line { wanted: [0; CLASSES], need: 0, floor: HOT_FLOOR, room: 0 };
    };
    let busiest = seen.iter().map(|sweep| sweep.need).max().unwrap_or(0);
    Line {
        wanted: wanted(seen),
        need: busiest.saturating_sub(last.out),
        floor: HOT_FLOOR,
        room: room(cap, free),
    }
}

/// [`trim`]'s rule over the spares' `sizes`: which stay. Of each class the
/// `wanted` many, the biggest of a class first; then the smallest of the
/// others while the spares are under `need` bytes or within `floor`; then
/// the smallest of the rest while those are within `room`.
fn staying(sizes: &[u64], line: &Line) -> Vec<bool> {
    let mut stay = vec![false; sizes.len()];
    let mut order: Vec<usize> = (0..sizes.len()).collect();
    order.sort_by_key(|&i| (class(sizes[i]), std::cmp::Reverse(sizes[i])));
    let mut left = line.wanted;
    let mut kept = 0u64;
    for &i in &order {
        let class = class(sizes[i]);
        if left[class] > 0 {
            left[class] -= 1;
            stay[i] = true;
            kept += sizes[i];
        }
    }
    order.sort_by_key(|&i| sizes[i]);
    for &i in &order {
        if !stay[i] && (kept < line.need || kept + sizes[i] <= line.floor) {
            stay[i] = true;
            kept += sizes[i];
        }
    }
    let mut beyond = 0u64;
    for &i in &order {
        if !stay[i] && beyond + sizes[i] <= line.room {
            stay[i] = true;
            beyond += sizes[i];
        }
    }
    stay
}

/// Lets spares go on a thread of their own, so that the submitting thread
/// (the sweep's, and the one giving memory back) does not wait while the
/// driver unmaps and frees each buffer; here if that thread cannot be had.
fn let_go(going: Vec<Memory>) {
    if going.is_empty() {
        return;
    }
    CHURN[2].fetch_add(going.len() as u64, Ordering::Relaxed);
    CHURN[3].fetch_add(going.iter().map(|m| m.size).sum(), Ordering::Relaxed);
    static FREE: OnceLock<Option<std::sync::mpsc::Sender<Vec<Memory>>>> = OnceLock::new();
    let free = FREE.get_or_init(|| {
        let (send, gone) = std::sync::mpsc::channel::<Vec<Memory>>();
        std::thread::Builder::new()
            .name("victory-send-free".into())
            .spawn(move || {
                for going in gone {
                    drop(going);
                }
            })
            .ok()
            .map(|_| send)
    });
    match free {
        Some(send) => {
            if let Err(back) = send.send(going) {
                drop(back.0);
            }
        }
        None => drop(going),
    }
}

/// Whether the memory lies in the card's memory, written by the CPU through
/// the bus (`VICTORY_SEND_BAR=1`): the copies on the card's drawing queue, which
/// nothing overlaps, then cross no bus. Off by default.
fn on_card() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SEND_BAR").is_some_and(|v| v == "1"))
}

/// Whether submission send buffers use CPU write-back (`L0`) memory instead of
/// write-combined upload memory (`VICTORY_SEND_WB=1`; off by default so large
/// sends do not evict hotter working sets from L3).
fn writeback() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SEND_WB").is_some_and(|v| v == "1"))
}

/// The spare of `sizes` a submission of `size` bytes takes: the least that
/// holds it.
fn fit(sizes: impl Iterator<Item = u64>, size: u64) -> Option<usize> {
    sizes
        .enumerate()
        .filter(|&(_, s)| s >= size)
        .min_by_key(|&(_, s)| s)
        .map(|(i, _)| i)
}

/// The size send memory for `size` bytes is made at: by doubles up to
/// [`STEP`], so that the next of about this size finds it (what submissions
/// send differs from frame to frame), in steps of it up to [`BIG`], and past
/// that at its own size (in 64 KiB steps), since it is not kept.
fn made_for(size: u64) -> u64 {
    let size = size.max(LEAST);
    if size <= STEP {
        size.next_power_of_two()
    } else if size <= BIG {
        size.next_multiple_of(STEP)
    } else {
        size.next_multiple_of(64 << 10)
    }
}

fn memory(host: &Host, size: u64) -> Option<Memory> {
    let need = made_for(size);
    let taken = {
        let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
        fit(spare.iter().map(|m| m.size), size).map(|i| spare.swap_remove(i))
    };
    let mut memory = match taken {
        Some(memory) => memory,
        None => {
            let size = need;
            let mapped = if on_card() { host.mapped_card_buffer(size, false) } else { None };
            let (buffer, data) = match mapped {
                Some(made) => made,
                None if writeback() => host.writeback_upload_buffer(size).or_else(|| host.upload_buffer(size))?,
                None => host.upload_buffer(size)?,
            };
            name(&buffer, || "bytes a submission sends up".into());
            // SAFETY: a live upload/card buffer.
            let gpu = unsafe { buffer.GetGPUVirtualAddress() };
            CHURN[0].fetch_add(1, Ordering::Relaxed);
            CHURN[1].fetch_add(size, Ordering::Relaxed);
            Memory {
                buffer,
                data: data as usize,
                gpu,
                size,
                lent: None,
            }
        }
    };
    if memory.size <= BIG {
        IN_USE.lend(memory.size, need);
        memory.lent = Some(need);
    }
    Some(memory)
}

/// The submission has run.
pub(super) fn give_back(mut memory: Memory) {
    if let Some(need) = memory.lent.take() {
        IN_USE.back(memory.size, need);
    }
    if memory.size > BIG {
        let_go(vec![memory]);
        return;
    }
    let most = kept();
    let mut going = Vec::new();
    {
        let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
        spare.push(memory);
        spare.sort_by_key(|m| std::cmp::Reverse(m.size));
        let mut bytes: u64 = spare.iter().map(|m| m.size).sum();
        while bytes > most && !spare.is_empty() {
            let gone = spare.remove(0);
            bytes -= gone.size;
            going.push(gone);
        }
    }
    let_go(going);
}

/// Since the last frame-rate line: bytes copied, runs copied, words stored,
/// microseconds of taking them out of the CPU sides.
pub(super) static STATS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// One copy's sends: slice bounds in [`PlanBuffers::runs`] (offset in the
/// copy, in the memory, bytes), and its pairs (where in the memory, how many).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Copy {
    runs_start: usize,
    runs_len: usize,
    pairs: (u64, u32),
}

const MAX_SPARE_PLANS: usize = 4;
const MAX_SPARE_COPIES: usize = 4096;
const MAX_SPARE_RUNS: usize = 16_384;
const MAX_SCRATCH_CAP: usize = 16_384;
const MAX_BARRIER_SCRATCH_CAP: usize = 4096;

/// Recycled flattened plan buffers (`copies` + contiguous `runs`).
static SPARE_PLANS: Mutex<Vec<(Vec<Copy>, Vec<(usize, u64, usize)>)>> = Mutex::new(Vec::new());

/// Flattened per-submission send plan (`copies` indexing into one contiguous
/// `runs` buffer), recycled into [`SPARE_PLANS`] on drop.
#[derive(Default)]
struct PlanBuffers {
    copies: Vec<Copy>,
    runs: Vec<(usize, u64, usize)>,
}

impl PlanBuffers {
    fn take() -> Self {
        let (mut copies, mut runs) = SPARE_PLANS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop()
            .unwrap_or_default();
        copies.clear();
        runs.clear();
        Self { copies, runs }
    }

    #[inline]
    fn copy_runs(&self, copy: &Copy) -> &[(usize, u64, usize)] {
        &self.runs[copy.runs_start..copy.runs_start + copy.runs_len]
    }
}

impl Drop for PlanBuffers {
    fn drop(&mut self) {
        if self.copies.capacity() == 0 && self.runs.capacity() == 0 {
            return;
        }
        self.copies.clear();
        self.runs.clear();
        if self.copies.capacity() > MAX_SPARE_COPIES {
            self.copies = Vec::new();
        }
        if self.runs.capacity() > MAX_SPARE_RUNS {
            self.runs = Vec::new();
        }
        if self.copies.capacity() == 0 && self.runs.capacity() == 0 {
            return;
        }
        let mut spare = SPARE_PLANS.lock().unwrap_or_else(|e| e.into_inner());
        if spare.len() < MAX_SPARE_PLANS {
            spare.push((std::mem::take(&mut self.copies), std::mem::take(&mut self.runs)));
        }
    }
}

/// Reusable thread-local scratch buffers for [`take`].
#[derive(Default)]
struct TakeScratch {
    chunk_plans: Vec<(usize, usize, usize, u64)>,
    moves: Vec<(usize, usize, usize)>,
    copy_pieces: Vec<(usize, usize, usize)>,
    copy_tasks: Vec<(usize, usize)>,
}

impl TakeScratch {
    fn reset(&mut self) {
        self.chunk_plans.clear();
        self.moves.clear();
        self.copy_pieces.clear();
        self.copy_tasks.clear();
        if self.chunk_plans.capacity() > MAX_SCRATCH_CAP {
            self.chunk_plans = Vec::new();
        }
        if self.moves.capacity() > MAX_SCRATCH_CAP {
            self.moves = Vec::new();
        }
        if self.copy_pieces.capacity() > MAX_SCRATCH_CAP {
            self.copy_pieces = Vec::new();
        }
        if self.copy_tasks.capacity() > MAX_SCRATCH_CAP {
            self.copy_tasks = Vec::new();
        }
    }
}

thread_local! {
    static TAKE_SCRATCH: std::cell::Cell<Option<TakeScratch>> = const { std::cell::Cell::new(None) };
}

struct TakeScratchGuard(TakeScratch);

impl TakeScratchGuard {
    fn take() -> Self {
        let mut s = TAKE_SCRATCH.with(|c| c.take()).unwrap_or_default();
        s.chunk_plans.clear();
        s.moves.clear();
        s.copy_pieces.clear();
        s.copy_tasks.clear();
        Self(s)
    }
}

impl Drop for TakeScratchGuard {
    fn drop(&mut self) {
        self.0.reset();
        TAKE_SCRATCH.with(|c| c.set(Some(std::mem::take(&mut self.0))));
    }
}

/// Reusable thread-local barrier scratch for [`Own::record`].
#[derive(Default)]
struct RecordScratch {
    first: Vec<D3D12_RESOURCE_BARRIER>,
    last: Vec<D3D12_RESOURCE_BARRIER>,
}

impl RecordScratch {
    fn reset(&mut self) {
        self.first.clear();
        self.last.clear();
        if self.first.capacity() > MAX_BARRIER_SCRATCH_CAP {
            self.first = Vec::new();
        }
        if self.last.capacity() > MAX_BARRIER_SCRATCH_CAP {
            self.last = Vec::new();
        }
    }
}

thread_local! {
    static RECORD_SCRATCH: std::cell::Cell<Option<RecordScratch>> = const { std::cell::Cell::new(None) };
}

struct RecordScratchGuard(RecordScratch);

impl RecordScratchGuard {
    fn take() -> Self {
        let mut s = RECORD_SCRATCH.with(|c| c.take()).unwrap_or_default();
        s.first.clear();
        s.last.clear();
        Self(s)
    }
}

impl Drop for RecordScratchGuard {
    fn drop(&mut self) {
        self.0.reset();
        RECORD_SCRATCH.with(|c| c.set(Some(std::mem::take(&mut self.0))));
    }
}

/// Where a submission's bytes are taken to.
pub(super) struct Own {
    memory: Memory,
    plan: PlanBuffers,
    used: u64,
    /// Long runs copied in parallel on worker threads while the submitting
    /// thread records the upload command list (`VICTORY_SEND_BESIDE=1`).
    copying: std::sync::Mutex<Option<crate::shadow::Beside>>,
}

/// Whether a submission's long runs are copied into upload memory on worker
/// threads while the submitting thread records the list that sends them
/// (`VICTORY_SEND_BESIDE=1`).
fn beside() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_SEND_BESIDE"))
}

/// Runs whose pairs are one piece of work.
const RUNS_AT_A_TIME: usize = 4096;

/// Target byte size per parallel copy task into upload memory.
const COPY_TASK_BYTES: usize = 128 << 10;
/// Minimum total long-run copy bytes to parallelize when there is no scatter work.
const PARALLEL_COPY_MIN_BYTES: u64 = 256 << 10;
/// Minimum number of long runs to parallelize even when each is small.
const PARALLEL_COPY_MIN_RUNS: usize = 64;
/// Minimum bytes for the many-small-runs path to create at least two tasks.
const PARALLEL_COPY_SMALL_BYTES: u64 = COPY_TASK_BYTES as u64 + 1;
/// Minimum copy length to bypass L3 cache with non-temporal AVX2 streaming
/// stores when writing into CPU-cached (`VICTORY_SEND_WB=1`) upload memory.
const STREAM_COPY_MIN_BYTES: usize = 4096;

fn parallel_copy_work(beside: bool, moves: usize, total_run_bytes: u64, scatter: bool) -> bool {
    !beside
        && moves > 0
        && (scatter
            || total_run_bytes >= PARALLEL_COPY_MIN_BYTES
            || (moves >= PARALLEL_COPY_MIN_RUNS && total_run_bytes >= PARALLEL_COPY_SMALL_BYTES))
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn stream_copy_avx2(src: *const u8, dst: *mut u8, len: usize) {
    use std::arch::x86_64::*;
    let mut off = 0usize;
    let mis = (dst as usize) & 31;
    if mis != 0 {
        let head = (32 - mis).min(len);
        // SAFETY: caller guarantees valid non-overlapping `src` and `dst` of `len` bytes.
        unsafe { std::ptr::copy_nonoverlapping(src, dst, head) };
        off = head;
    }
    while off + 128 <= len {
        // SAFETY: `off + 128 <= len` and `dst.add(off)` is 32-byte aligned.
        unsafe {
            let v0 = _mm256_loadu_si256(src.add(off).cast());
            let v1 = _mm256_loadu_si256(src.add(off + 32).cast());
            let v2 = _mm256_loadu_si256(src.add(off + 64).cast());
            let v3 = _mm256_loadu_si256(src.add(off + 96).cast());
            _mm256_stream_si256(dst.add(off).cast(), v0);
            _mm256_stream_si256(dst.add(off + 32).cast(), v1);
            _mm256_stream_si256(dst.add(off + 64).cast(), v2);
            _mm256_stream_si256(dst.add(off + 96).cast(), v3);
        }
        off += 128;
    }
    while off + 32 <= len {
        // SAFETY: `off + 32 <= len` and `dst.add(off)` is 32-byte aligned.
        unsafe {
            let v = _mm256_loadu_si256(src.add(off).cast());
            _mm256_stream_si256(dst.add(off).cast(), v);
        }
        off += 32;
    }
    if off < len {
        // SAFETY: remaining tail within `len`.
        unsafe { std::ptr::copy_nonoverlapping(src.add(off), dst.add(off), len - off) };
    }
}

/// Copies `len` bytes from `src` to `dst`, bypassing cache via AVX2 streaming
/// stores when `stream && len >= STREAM_COPY_MIN_BYTES`.
unsafe fn copy_upload(src: *const u8, dst: *mut u8, len: usize, stream: bool) -> bool {
    #[cfg(target_arch = "x86_64")]
    if stream && len >= STREAM_COPY_MIN_BYTES {
        static HAS_AVX2: OnceLock<bool> = OnceLock::new();
        if *HAS_AVX2.get_or_init(|| std::arch::is_x86_feature_detected!("avx2")) {
            // SAFETY: AVX2 detected, non-overlapping slices of `len` bytes.
            unsafe { stream_copy_avx2(src, dst, len) };
            return true;
        }
    }
    // SAFETY: caller guarantees valid non-overlapping `src` and `dst` of `len` bytes.
    unsafe { std::ptr::copy_nonoverlapping(src, dst, len) };
    false
}

fn stream_fence() {
    #[cfg(target_arch = "x86_64")]
    // SAFETY: orders prior non-temporal stores before GPU submission reads them.
    unsafe {
        std::arch::x86_64::_mm_sfence();
    }
}

/// Slices large copy runs into [`COPY_TASK_BYTES`] pieces and packs smaller runs
/// into contiguous task ranges `(piece_start, piece_end)` of ~[`COPY_TASK_BYTES`]
/// so parallel workers fill upload memory concurrently without fine-grained
/// claiming overhead.
fn pack_copy_tasks_into(
    moves: &[(usize, usize, usize)],
    pieces: &mut Vec<(usize, usize, usize)>,
    tasks: &mut Vec<(usize, usize)>,
) {
    pieces.clear();
    tasks.clear();
    pieces.reserve(moves.len());
    let mut task_start = 0usize;
    let mut task_bytes = 0usize;
    for &(mut from, mut to, mut len) in moves {
        while len > COPY_TASK_BYTES {
            if task_bytes > 0 {
                tasks.push((task_start, pieces.len()));
                task_start = pieces.len();
                task_bytes = 0;
            }
            pieces.push((from, to, COPY_TASK_BYTES));
            tasks.push((task_start, pieces.len()));
            task_start = pieces.len();
            from += COPY_TASK_BYTES;
            to += COPY_TASK_BYTES;
            len -= COPY_TASK_BYTES;
        }
        if len > 0 {
            if task_bytes > 0 && task_bytes + len > COPY_TASK_BYTES {
                tasks.push((task_start, pieces.len()));
                task_start = pieces.len();
                task_bytes = 0;
            }
            pieces.push((from, to, len));
            task_bytes += len;
        }
    }
    if task_start < pieces.len() {
        tasks.push((task_start, pieces.len()));
    }
}

#[cfg(test)]
fn pack_copy_tasks(moves: &[(usize, usize, usize)]) -> (Vec<(usize, usize, usize)>, Vec<(usize, usize)>) {
    let mut pieces = Vec::new();
    let mut tasks = Vec::new();
    pack_copy_tasks_into(moves, &mut pieces, &mut tasks);
    (pieces, tasks)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PlanSummary {
    used: u64,
    total_run_bytes: u64,
    total_pair_words: u64,
}

/// Plans flattened long runs and short-word scatter chunks across dirty copies
/// into reusable buffers without per-copy `Vec` allocations.
fn plan_dirty_ranges<'a>(
    dirty_ranges: impl ExactSizeIterator<Item = &'a [(usize, usize)]>,
    plan: &mut PlanBuffers,
    chunk_plans: &mut Vec<(usize, usize, usize, u64)>,
) -> PlanSummary {
    plan.copies.clear();
    plan.runs.clear();
    chunk_plans.clear();
    plan.copies.reserve(dirty_ranges.len());
    let mut at = 0u64;
    let mut total_run_bytes = 0u64;
    let mut total_pair_words = 0u64;
    for (dirty_idx, ranges) in dirty_ranges.enumerate() {
        let runs_start = plan.runs.len();
        let mut words = 0usize;
        let mut chunk_start = 0usize;
        let mut chunk_words = 0usize;
        let mut chunk_rel_words = 0usize;
        for (idx, &(a, b)) in ranges.iter().enumerate() {
            let len = b - a;
            if short(a, len) {
                let w = len / 4;
                words += w;
                chunk_words += w;
            } else {
                plan.runs.push((a, at, len));
                // 32-byte alignment keeps AVX2 non-temporal streaming stores aligned.
                at += (len as u64).next_multiple_of(32);
                total_run_bytes += len as u64;
            }
            if idx + 1 - chunk_start == RUNS_AT_A_TIME || idx + 1 == ranges.len() {
                if chunk_words > 0 {
                    chunk_plans.push((dirty_idx, chunk_start, idx + 1, (chunk_rel_words * 8) as u64));
                    chunk_rel_words += chunk_words;
                    chunk_words = 0;
                }
                chunk_start = idx + 1;
            }
        }
        let runs_len = plan.runs.len() - runs_start;
        total_pair_words += words as u64;
        plan.copies.push(Copy {
            runs_start,
            runs_len,
            pairs: (at, words as u32),
        });
        at += (words as u64 * 8).next_multiple_of(16);
    }
    PlanSummary {
        used: at,
        total_run_bytes,
        total_pair_words,
    }
}

/// Takes what `dirty` sends up out of the CPU sides.
pub(super) fn take(host: &Host, dirty: &[(std::sync::Arc<Shadow>, Vec<(usize, usize)>)]) -> Option<Own> {
    let began = std::time::Instant::now();
    pass(host)?;
    let mut scratch = TakeScratchGuard::take();
    let mut plan = PlanBuffers::take();
    // Runs of whole words of the copy: only those are pairs. (A byte beside
    // them in a word may be the card's.)
    let summary = plan_dirty_ranges(
        dirty.iter().map(|(_, ranges)| ranges.as_slice()),
        &mut plan,
        &mut scratch.0.chunk_plans,
    );
    if summary.used == 0 {
        return None;
    }
    let memory = memory(host, summary.used)?;
    scratch.0.moves.reserve(plan.runs.len());
    for ((shadow, _), copy) in dirty.iter().zip(&plan.copies) {
        let copy_runs = plan.copy_runs(copy);
        if !copy_runs.is_empty() {
            let from = shadow.card_data() as usize;
            scratch
                .0
                .moves
                .extend(copy_runs.iter().map(|&(a, to, n)| (from + a, memory.data + to as usize, n)));
        }
    }
    let chunk_plans = &scratch.0.chunk_plans;
    let copies = &plan.copies;
    let run_scatter = |i: usize| {
        let (dirty_idx, start, end, rel_bytes) = chunk_plans[i];
        let (shadow, ranges) = &dirty[dirty_idx];
        let from = shadow.card_data() as usize;
        let to = memory.data + copies[dirty_idx].pairs.0 as usize + rel_bytes as usize;
        let mut to = to as *mut [u32; 2];
        for &(a, b) in ranges[start..end].iter().filter(|&&(a, b)| short(a, b - a)) {
            for offset in (a..b).step_by(4) {
                // SAFETY: inside the copy's mapping (its CPU side, which
                // the thread that asked, and waits, alone writes in these
                // ranges) and inside the memory, which has room for every
                // pair, a piece of work's behind the last one's.
                unsafe {
                    let word = ((from + offset) as *const u32).read_unaligned();
                    to.write([offset as u32, word]);
                    to = to.add(1);
                }
            }
        }
    };
    let move_count = scratch.0.moves.len() as u64;
    let stream = writeback() && !on_card();
    let beside_on = beside() && !stream;
    let parallelize_copies = parallel_copy_work(
        beside_on,
        scratch.0.moves.len(),
        summary.total_run_bytes,
        !chunk_plans.is_empty(),
    );
    let mut copying = None;
    if parallelize_copies {
        pack_copy_tasks_into(
            &scratch.0.moves,
            &mut scratch.0.copy_pieces,
            &mut scratch.0.copy_tasks,
        );
        let copy_pieces = &scratch.0.copy_pieces;
        let copy_tasks = &scratch.0.copy_tasks;
        let n_scatter = chunk_plans.len();
        let total_tasks = n_scatter + copy_tasks.len();
        let one = |i: usize| {
            if i < n_scatter {
                run_scatter(i);
            } else {
                let (lo, hi) = copy_tasks[i - n_scatter];
                let mut streamed = false;
                for &(from, to, len) in &copy_pieces[lo..hi] {
                    // SAFETY: disjoint non-overlapping destination slices in
                    // `memory.data` and read-only CPU-side source mappings.
                    streamed |= unsafe { copy_upload(from as *const u8, to as *mut u8, len, stream) };
                }
                if streamed {
                    stream_fence();
                }
            }
        };
        if total_tasks > 1 {
            crate::land::each_under(total_tasks, &one);
        } else if total_tasks == 1 {
            one(0);
        }
    } else {
        if !chunk_plans.is_empty() {
            if chunk_plans.len() > 1 {
                crate::land::each_under(chunk_plans.len(), &run_scatter);
            } else {
                run_scatter(0);
            }
        }
        if beside_on && !scratch.0.moves.is_empty() {
            copying = Some(crate::shadow::copy_beside(std::mem::take(&mut scratch.0.moves)));
        } else {
            let mut streamed = false;
            for &(from, to, len) in &scratch.0.moves {
                // SAFETY: inside the CPU-side mapping and `memory.data`.
                streamed |= unsafe { copy_upload(from as *const u8, to as *mut u8, len, stream) };
            }
            if streamed {
                stream_fence();
            }
        }
    }
    STATS[0].fetch_add(summary.total_run_bytes, Ordering::Relaxed);
    STATS[1].fetch_add(move_count, Ordering::Relaxed);
    STATS[2].fetch_add(summary.total_pair_words, Ordering::Relaxed);
    STATS[3].fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
    Some(Own {
        memory,
        plan,
        used: summary.used,
        copying: std::sync::Mutex::new(copying),
    })
}

impl Own {
    /// Waits for long runs still being copied into upload memory
    /// (`VICTORY_SEND_BESIDE=1`), counting wait time with upload staging.
    pub(super) fn copied(&self) {
        let copying = self.copying.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(copying) = copying {
            let began = std::time::Instant::now();
            copying.join();
            STATS[3].fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
        }
    }

    /// Used extent of the staging buffer, after any parallel copies complete.
    pub(super) fn source(&self) -> (&ID3D12Resource, u64) {
        self.copied();
        (&self.memory.buffer, self.used)
    }

    /// Records the sends into `list`; the copies that `looked` says are in
    /// `COPY_DEST`, the others in the common state. Those with a "before" are
    /// left readable by compute shaders.
    ///
    /// # Safety
    /// An open list of ours, whose compute state is set anew behind this.
    pub(super) unsafe fn record(
        &self,
        host: &Host,
        list: &ID3D12GraphicsCommandList,
        dirty: &[(std::sync::Arc<Shadow>, Vec<(usize, usize)>)],
        looked: impl Fn(&Shadow) -> bool,
        from: Option<&ID3D12Resource>,
    ) {
        let source = from.unwrap_or(&self.memory.buffer);
        let read = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
        let write = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
        let dest = D3D12_RESOURCE_STATE_COPY_DEST;
        let mut scratch = RecordScratchGuard::take();
        let (first, last) = (&mut scratch.0.first, &mut scratch.0.last);
        for ((shadow, _), copy) in dirty.iter().zip(&self.plan.copies) {
            let copy_runs = self.plan.copy_runs(copy);
            for &(a, from, n) in copy_runs {
                // SAFETY: the caller's; live buffers, ranges inside them.
                unsafe { list.CopyBufferRegion(&shadow.buffer, a as u64, source, from, n as u64) };
            }
            let mut state = (looked(shadow) || !copy_runs.is_empty()).then_some(dest);
            if copy.pairs.1 > 0 {
                if let Some(was) = state {
                    first.push(transition(&shadow.buffer, was, write));
                }
                state = Some(write);
            }
            let hashed = shadow.card_has_before();
            if let Some(was) = state
                && hashed
                && (!copy_runs.is_empty() || copy.pairs.1 > 0)
            {
                last.push(transition(&shadow.buffer, was, read));
            }
        }
        // SAFETY: the caller's; live objects.
        unsafe {
            if !first.is_empty() {
                list.ResourceBarrier(first);
            }
            if let Some(pass) = pass(host)
                && self.plan.copies.iter().any(|c| c.pairs.1 > 0)
            {
                list.SetComputeRootSignature(&pass.root);
                list.SetPipelineState(&pass.pso);
                let source_gpu = match from {
                    Some(buf) => buf.GetGPUVirtualAddress(),
                    None => self.memory.gpu,
                };
                list.SetComputeRootShaderResourceView(1, source_gpu);
                for ((shadow, _), copy) in dirty
                    .iter()
                    .zip(&self.plan.copies)
                    .filter(|(_, c)| c.pairs.1 > 0)
                {
                    list.SetComputeRootUnorderedAccessView(2, shadow.buffer_gpu());
                    const MOST: u32 = 64 * D3D12_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION;
                    let (at, words) = copy.pairs;
                    let mut done = 0;
                    while done < words {
                        let n = (words - done).min(MOST);
                        let constants = [at as u32 + done * 8, n];
                        list.SetComputeRoot32BitConstants(0, 2, constants.as_ptr().cast(), 0);
                        list.Dispatch(n.div_ceil(64), 1, 1);
                        done += n;
                    }
                }
            }
            if !last.is_empty() {
                list.ResourceBarrier(last);
            }
        }
    }

    /// The memory, to be kept until the submission has run.
    pub(super) fn memory(self) -> Memory {
        self.copied();
        self.memory
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;
    /// What [`kept`] allows on a large host.
    const CAP: u64 = 768 * MIB;

    /// Unset: 768 MiB (128 MiB on a small host), 256 MiB in the card's memory (64 MiB small).
    /// An asked limit wins.
    #[test]
    fn kept_is_as_before_unless_asked() {
        assert_eq!(kept_for(None, false, false), 768 << 20);
        assert_eq!(kept_for(None, false, true), 128 << 20);
        assert_eq!(kept_for(None, true, false), 256 << 20);
        assert_eq!(kept_for(None, true, true), 64 << 20);
        for card in [false, true] {
            for small in [false, true] {
                assert_eq!(kept_for(Some(64), card, small), 64 << 20);
                assert_eq!(kept_for(Some(0), card, small), 0);
            }
        }
    }

    #[test]
    fn parallel_copy_threshold_requires_multiple_tasks() {
        assert!(!parallel_copy_work(
            false,
            PARALLEL_COPY_MIN_RUNS,
            COPY_TASK_BYTES as u64,
            false
        ));
        assert!(parallel_copy_work(
            false,
            PARALLEL_COPY_MIN_RUNS,
            PARALLEL_COPY_SMALL_BYTES,
            false
        ));
        assert!(!parallel_copy_work(
            false,
            PARALLEL_COPY_MIN_RUNS - 1,
            PARALLEL_COPY_SMALL_BYTES,
            false
        ));
        assert!(parallel_copy_work(false, 1, PARALLEL_COPY_MIN_BYTES, false));
        assert!(parallel_copy_work(false, 1, 0, true));
        assert!(!parallel_copy_work(true, PARALLEL_COPY_MIN_RUNS, u64::MAX, true));
    }

    #[test]
    fn stream_copy_handles_unaligned_dst_src_and_tails() {
        let sizes = [0usize, 1, 31, 32, 127, 4096, 4096 + 17, 16384 + 131];
        let max_len = *sizes.iter().max().unwrap();
        let src_buf: Vec<u8> = (0..(max_len + 64)).map(|i| ((i * 131 + 17) & 0xff) as u8).collect();
        for src_mis in [0usize, 1, 15, 16, 31] {
            for dst_mis in [0usize, 1, 16, 31] {
                for &len in &sizes {
                    let guard = 64usize;
                    let mut dst_buf = vec![0xA5u8; len + guard * 2 + 64];
                    let base = dst_buf.as_ptr() as usize;
                    let aligned_off = (32 - (base & 31)) & 31;
                    let dst_start = aligned_off + guard + dst_mis;
                    // SAFETY: disjoint non-overlapping slices within `src_buf` and `dst_buf`.
                    let used_stream = unsafe {
                        copy_upload(
                            src_buf.as_ptr().add(src_mis),
                            dst_buf.as_mut_ptr().add(dst_start),
                            len,
                            true,
                        )
                    };
                    if used_stream {
                        stream_fence();
                    }
                    assert_eq!(
                        &dst_buf[dst_start..dst_start + len],
                        &src_buf[src_mis..src_mis + len],
                        "mismatch for src_mis={src_mis} dst_mis={dst_mis} len={len}"
                    );
                    assert!(dst_buf[..dst_start].iter().all(|&b| b == 0xA5));
                    assert!(dst_buf[dst_start + len..].iter().all(|&b| b == 0xA5));
                }
            }
        }
    }

    #[test]
    fn pack_copy_tasks_splits_large_and_groups_small() {
        let moves = vec![
            (0x1000, 0x2000, 4096),
            (0x3000, 0x4000, 8192),
            (0x10_0000, 0x20_0000, COPY_TASK_BYTES * 2 + 5000),
            (0x90_0000, 0xa0_0000, 1024),
        ];
        let (pieces, tasks) = pack_copy_tasks(&moves);
        assert!(tasks.len() >= 3);
        let mut covered = 0usize;
        let mut reconstructed = Vec::new();
        for &(lo, hi) in &tasks {
            assert!(lo < hi);
            assert_eq!(lo, covered);
            covered = hi;
            reconstructed.extend_from_slice(&pieces[lo..hi]);
        }
        assert_eq!(covered, pieces.len());
        assert_eq!(
            reconstructed.iter().map(|m| m.2).sum::<usize>(),
            moves.iter().map(|m| m.2).sum::<usize>()
        );
        assert_eq!(reconstructed[2], (0x10_0000, 0x20_0000, COPY_TASK_BYTES));
        assert_eq!(
            reconstructed[3],
            (0x10_0000 + COPY_TASK_BYTES, 0x20_0000 + COPY_TASK_BYTES, COPY_TASK_BYTES)
        );
        assert_eq!(
            reconstructed[4],
            (
                0x10_0000 + COPY_TASK_BYTES * 2,
                0x20_0000 + COPY_TASK_BYTES * 2,
                5000
            )
        );
    }

    #[test]
    fn pack_copy_tasks_handles_empty_exact_and_zero_length() {
        let (pieces, tasks) = pack_copy_tasks(&[]);
        assert!(pieces.is_empty());
        assert!(tasks.is_empty());

        let (pieces, tasks) = pack_copy_tasks(&[(0x1000, 0x2000, 0), (0x3000, 0x4000, 0)]);
        assert!(pieces.is_empty());
        assert!(tasks.is_empty());

        let (pieces, tasks) = pack_copy_tasks(&[
            (0x1000, 0x2000, 0),
            (0x10_0000, 0x20_0000, COPY_TASK_BYTES),
            (0x30_0000, 0x40_0000, 0),
        ]);
        assert_eq!(pieces, vec![(0x10_0000, 0x20_0000, COPY_TASK_BYTES)]);
        assert_eq!(tasks, vec![(0, 1)]);
    }

    /// A line that keeps `wanted` and the hot floor, with `need` and `room`.
    fn line(wanted: [u32; CLASSES], need: u64, room: u64) -> Line {
        Line { wanted, need, floor: HOT_FLOOR, room }
    }

    /// The spares' sizes `line` leaves, as [`trim`] decides it.
    fn trimmed(spare: Vec<u64>, line: &Line) -> Vec<u64> {
        let stay = staying(&spare, line);
        spare
            .into_iter()
            .zip(stay)
            .filter(|&(_, stays)| stays)
            .map(|(size, _)| size)
            .collect()
    }

    /// A sweep that needed `need` bytes at once, had `out` in use at the
    /// sweep, and of the classes of `most` as many.
    fn sweep(need: u64, out: u64, most: &[(u64, u32)]) -> Sweep {
        let mut sweep = Sweep { need, out, ..Sweep::default() };
        for &(size, n) in most {
            sweep.most[class(size)] = n;
        }
        sweep
    }

    /// Of the classes of `sizes`, one each.
    fn one_of_each(sizes: &[u64]) -> [u32; CLASSES] {
        let mut wanted = [0; CLASSES];
        for &size in sizes {
            wanted[class(size)] = 1;
        }
        wanted
    }

    #[test]
    fn send_memory_classes_are_doubles_from_8_mib() {
        assert_eq!(class(0), 0);
        assert_eq!(class(LEAST), 0);
        assert_eq!(class(16 * MIB - 1), 0);
        assert_eq!(class(16 * MIB), 1);
        assert_eq!(class(64 * MIB), 3);
        assert_eq!(class(192 * MIB), class(128 * MIB));
        assert_eq!(class(2 * GIB), CLASSES - 2);
        assert_eq!(class(4 * GIB), CLASSES - 1);
        assert_eq!(class(u64::MAX), CLASSES - 1);
        assert_eq!(fit([64 * MIB, 16 * MIB, 32 * MIB].into_iter(), 12 * MIB), Some(1));
        assert_eq!(fit([8 * MIB].into_iter(), 12 * MIB), None);
    }

    #[test]
    fn send_memory_is_made_by_doubles_then_in_steps_then_at_its_own_size() {
        assert_eq!(made_for(1), LEAST);
        assert_eq!(made_for(30 * MIB), 32 * MIB);
        assert_eq!(made_for(STEP), STEP);
        assert_eq!(made_for(STEP + 1), 2 * STEP);
        assert_eq!(made_for(100 * MIB), 128 * MIB);
        assert_eq!(made_for(BIG), BIG);
        assert_eq!(made_for(257 * MIB), 257 * MIB);
        assert_eq!(made_for(257 * MIB + 1), 257 * MIB + (64 << 10));
        assert_eq!(made_for(2112 * MIB), 2112 * MIB);
        assert!(made_for(2 * GIB + 1) < 4 * GIB);
        for size in [65 * MIB, 200 * MIB + 1, BIG - 1] {
            assert!(made_for(size) >= size && made_for(size) - size < STEP, "{size}");
        }
    }

    #[test]
    fn in_use_counts_the_most_at_once_between_sweeps() {
        let used = InUse::new();
        used.lend(32 * MIB, 32 * MIB);
        used.lend(32 * MIB, 32 * MIB);
        used.lend(128 * MIB, 8 * MIB);
        used.back(32 * MIB, 32 * MIB);
        used.back(32 * MIB, 32 * MIB);
        used.lend(32 * MIB, 32 * MIB);
        assert_eq!(used.roll(), sweep(72 * MIB, 40 * MIB, &[(32 * MIB, 2), (128 * MIB, 1)]));
        assert_eq!(used.roll(), sweep(40 * MIB, 40 * MIB, &[(32 * MIB, 1), (128 * MIB, 1)]));
        used.back(32 * MIB, 32 * MIB);
        used.back(128 * MIB, 8 * MIB);
        used.back(128 * MIB, 8 * MIB);
        assert_eq!(used.roll(), sweep(40 * MIB, 0, &[(32 * MIB, 1), (128 * MIB, 1)]));
        assert_eq!(used.roll(), Sweep::default());
    }

    #[test]
    fn the_window_wants_the_most_of_each_class_in_its_sweeps() {
        let mut seen = VecDeque::new();
        let a = sweep(0, 0, &[(8 * MIB, 3), (32 * MIB, 1)]);
        let b = sweep(0, 0, &[(8 * MIB, 1), (64 * MIB, 2)]);
        remember(&mut seen, a, 2);
        remember(&mut seen, b, 2);
        let w = wanted(&seen);
        assert_eq!((w[0], w[2], w[3]), (3, 1, 2));
        remember(&mut seen, Sweep::default(), 2);
        let w = wanted(&seen);
        assert_eq!((w[0], w[2], w[3]), (1, 0, 2));
        let mut none = VecDeque::new();
        remember(&mut none, a, 0);
        assert_eq!(wanted(&none), [0; CLASSES]);
        assert_eq!(wanted(&VecDeque::new()), [0; CLASSES]);
    }

    #[test]
    fn the_trim_line_keeps_what_the_window_used_and_scales_only_the_rest_by_free_ram() {
        assert_eq!(room(CAP, 8 * GIB), CAP);
        assert_eq!(room(CAP, 32 * GIB), CAP);
        assert_eq!(room(CAP, 2 * GIB), 192 * MIB);
        assert_eq!(room(CAP, 0), 0);
        let walk = [(32 * MIB, 2), (16 * MIB, 2), (8 * MIB, 2)];
        let seen: VecDeque<_> = [
            sweep(112 * MIB, 56 * MIB, &walk),
            sweep(560 * MIB, 0, &[(128 * MIB, 1)]),
            sweep(112 * MIB, 56 * MIB, &walk),
        ]
        .into_iter()
        .collect();
        let mut wanted = [0; CLASSES];
        for (size, n) in walk {
            wanted[class(size)] = n;
        }
        wanted[class(128 * MIB)] = 1;
        assert_eq!(trim_line(false, &seen, 2 * GIB, CAP), line(wanted, 504 * MIB, 192 * MIB));
        assert_eq!(trim_line(false, &seen, 0, CAP), line(wanted, 504 * MIB, 0));
        assert_eq!(trim_line(false, &seen, 16 * GIB, 128 * MIB), line(wanted, 504 * MIB, 128 * MIB));
        assert_eq!(trim_line(false, &VecDeque::new(), 16 * GIB, CAP), line([0; CLASSES], 0, 0));
        assert_eq!(
            trim_line(true, &seen, 16 * GIB, CAP),
            Line { wanted: [0; CLASSES], need: 0, floor: 0, room: 0 }
        );
    }

    #[test]
    fn a_trim_keeps_what_was_in_use_lately_whatever_ram_is_free() {
        let mut wanted = [0; CLASSES];
        wanted[class(64 * MIB)] = 1;
        wanted[class(32 * MIB)] = 1;
        wanted[class(8 * MIB)] = 1;
        let sizes = [32 * MIB, 64 * MIB, 8 * MIB, 32 * MIB, 16 * MIB, 8 * MIB];
        assert_eq!(staying(&sizes, &line(wanted, 0, 0)), [true, true, true, false, false, false]);
        let small = one_of_each(&[8 * MIB]);
        assert_eq!(staying(&[16 * MIB, 8 * MIB, 8 * MIB], &line(small, 0, 0)), [false, true, true]);
        let mut many = [0; CLASSES];
        many[class(32 * MIB)] = 5;
        assert_eq!(staying(&[32 * MIB, 32 * MIB], &line(many, 0, 0)), [true, true]);
        assert_eq!(
            staying(&[128 * MIB, 192 * MIB], &line(one_of_each(&[128 * MIB]), 0, 0)),
            [false, true]
        );
        let sizes = [64 * MIB, 32 * MIB, 16 * MIB, 8 * MIB];
        assert_eq!(staying(&sizes, &line(small, 40 * MIB, 0)), [false, true, true, true]);
        assert_eq!(staying(&sizes, &line(small, 0, 40 * MIB)), [false, false, true, true]);
        assert_eq!(staying(&sizes, &line(small, 0, CAP)), [true; 4]);
    }

    #[test]
    fn critical_commit_lets_every_spare_go_and_free_ram_governs_only_the_rest() {
        let seen: VecDeque<_> = [sweep(32 * MIB, 0, &[(32 * MIB, 1)])].into_iter().collect();
        assert!(trimmed(vec![32 * MIB, 8 * MIB], &trim_line(true, &seen, 16 * GIB, CAP)).is_empty());
        assert_eq!(trimmed(vec![32 * MIB, 8 * MIB], &trim_line(false, &seen, 0, CAP)), [32 * MIB]);
        assert_eq!(
            trimmed(vec![32 * MIB, 8 * MIB], &trim_line(false, &seen, 16 * GIB, CAP)),
            [32 * MIB, 8 * MIB]
        );
    }

    const STEADY: &[&[u64]] = &[&[30 * MIB, 12 * MIB, 4 * MIB]];

    const JITTER: &[&[u64]] = &[
        &[34 * MIB, 12 * MIB, 4 * MIB],
        &[30 * MIB, 18 * MIB, 4 * MIB],
        &[30 * MIB, 12 * MIB, 6 * MIB, 66 * MIB],
        &[28 * MIB, 14 * MIB, 9 * MIB],
        &[33 * MIB, 12 * MIB, 4 * MIB],
    ];

    fn walk(sweeps: usize, in_air: usize, free: u64, frames: &[&[u64]], burst: &[u64]) -> (Vec<usize>, Vec<u64>) {
        let used = InUse::new();
        let mut seen = VecDeque::new();
        let mut spare: Vec<u64> = Vec::new();
        let mut air: VecDeque<Vec<(u64, u64)>> = VecDeque::new();
        let (mut made, mut kept) = (Vec::new(), Vec::new());
        for second in 0..7 {
            remember(&mut seen, used.roll(), sweeps);
            spare = trimmed(spare, &trim_line(false, &seen, free, CAP));
            kept.push(spare.iter().sum::<u64>() / MIB);
            let mut n = 0;
            for frame in 0..20 {
                let mut sends = frames[frame % frames.len()].to_vec();
                if second == 1 && frame == 0 {
                    sends.extend_from_slice(burst);
                }
                let mut taken = Vec::new();
                for size in sends {
                    let need = made_for(size);
                    let memory = match fit(spare.iter().copied(), size) {
                        Some(i) => spare.swap_remove(i),
                        None => {
                            n += 1;
                            need
                        }
                    };
                    if memory <= BIG {
                        used.lend(memory, need);
                    }
                    taken.push((memory, need));
                }
                air.push_back(taken);
                while air.len() >= in_air {
                    for (memory, need) in air.pop_front().unwrap_or_default() {
                        if memory > BIG {
                            continue;
                        }
                        used.back(memory, need);
                        spare.push(memory);
                        spare.sort_by_key(|&s| std::cmp::Reverse(s));
                        while spare.iter().sum::<u64>() > CAP {
                            spare.remove(0);
                        }
                    }
                }
            }
            made.push(n);
        }
        (made, kept)
    }

    #[test]
    fn under_pressure_that_never_clears_a_steady_frame_makes_nothing_again() {
        assert_eq!(walk(10, 1, 16 * GIB, STEADY, &[]), (vec![3, 0, 0, 0, 0, 0, 0], vec![0, 56, 56, 56, 56, 56, 56]));
        for free in [16 * GIB, 0] {
            assert_eq!(walk(10, 2, free, STEADY, &[]), (vec![6, 0, 0, 0, 0, 0, 0], vec![0, 56, 56, 56, 56, 56, 56]));
        }
        assert_eq!(walk(0, 1, 16 * GIB, STEADY, &[]).0, [3, 2, 2, 2, 2, 2, 2]);
        assert_eq!(walk(0, 2, 16 * GIB, STEADY, &[]).0, [6, 2, 2, 2, 2, 2, 2]);
    }

    #[test]
    fn with_no_ram_free_a_walk_whose_sends_move_makes_nothing_after_its_first_second() {
        for free in [0, 512 * MIB, 16 * GIB] {
            assert_eq!(
                walk(10, 3, free, JITTER, &[]),
                (vec![13, 0, 0, 0, 0, 0, 0], vec![0, 352, 352, 352, 352, 352, 352])
            );
        }
        assert_eq!(walk(0, 3, 0, JITTER, &[]).0, [13, 4, 4, 4, 4, 4, 4]);
    }

    #[test]
    fn a_bursts_buffers_go_with_the_window_or_at_once_past_256_mib() {
        let burst = [300 * MIB, 100 * MIB];
        assert_eq!(walk(3, 2, 0, STEADY, &burst), (vec![6, 2, 0, 0, 0, 0, 0], vec![0, 56, 184, 184, 184, 56, 56]));
        assert_eq!(
            walk(3, 2, 16 * GIB, STEADY, &burst),
            (vec![6, 2, 0, 0, 0, 0, 0], vec![0, 56, 184, 184, 184, 184, 184])
        );
        assert_eq!(
            walk(3, 2, 0, STEADY, &[2112 * MIB]),
            (vec![6, 1, 0, 0, 0, 0, 0], vec![0, 56, 56, 56, 56, 56, 56])
        );
    }

    #[test]
    fn what_a_scene_left_behind_goes_once_the_window_has_passed() {
        let used = InUse::new();
        let mut seen = VecDeque::new();
        used.lend(64 * MIB, 64 * MIB);
        used.lend(8 * MIB, 8 * MIB);
        used.back(64 * MIB, 64 * MIB);
        used.back(8 * MIB, 8 * MIB);
        let mut spare = vec![64 * MIB, 8 * MIB];
        let mut left = Vec::new();
        for _sweep in 0..4 {
            remember(&mut seen, used.roll(), 2);
            spare = trimmed(spare, &trim_line(false, &seen, 0, CAP));
            left.push(spare.len());
            used.lend(8 * MIB, 8 * MIB);
            used.back(8 * MIB, 8 * MIB);
        }
        assert_eq!(left, [2, 2, 1, 1]);
    }

    type RefPlan = (
        Vec<(Vec<(usize, u64, usize)>, (u64, u32))>,
        Vec<(usize, usize, usize, u64)>,
        PlanSummary,
    );

    fn reference_plan_dirty_ranges(dirty: &[Vec<(usize, usize)>]) -> RefPlan {
        let mut at = 0u64;
        let mut copies = Vec::with_capacity(dirty.len());
        let mut chunk_plans = Vec::new();
        let mut total_run_bytes = 0u64;
        let mut total_pair_words = 0u64;
        for (dirty_idx, ranges) in dirty.iter().enumerate() {
            let mut runs = Vec::new();
            let mut words = 0usize;
            let mut chunk_start = 0usize;
            let mut chunk_words = 0usize;
            let mut chunk_rel_words = 0usize;
            for (idx, &(a, b)) in ranges.iter().enumerate() {
                let len = b - a;
                if short(a, len) {
                    let w = len / 4;
                    words += w;
                    chunk_words += w;
                } else {
                    runs.push((a, at, len));
                    at += (len as u64).next_multiple_of(32);
                    total_run_bytes += len as u64;
                }
                if idx + 1 - chunk_start == RUNS_AT_A_TIME || idx + 1 == ranges.len() {
                    if chunk_words > 0 {
                        chunk_plans.push((dirty_idx, chunk_start, idx + 1, (chunk_rel_words * 8) as u64));
                        chunk_rel_words += chunk_words;
                        chunk_words = 0;
                    }
                    chunk_start = idx + 1;
                }
            }
            total_pair_words += words as u64;
            copies.push((runs, (at, words as u32)));
            at += (words as u64 * 8).next_multiple_of(16);
        }
        (
            copies,
            chunk_plans,
            PlanSummary {
                used: at,
                total_run_bytes,
                total_pair_words,
            },
        )
    }

    #[test]
    fn plan_dirty_ranges_matches_reference_across_shapes() {
        let mut plan = PlanBuffers::default();
        let mut chunk_plans = Vec::new();

        let assert_matches = |plan: &mut PlanBuffers,
                              chunk_plans: &mut Vec<(usize, usize, usize, u64)>,
                              dirty: &[Vec<(usize, usize)>]| {
            let summary = plan_dirty_ranges(dirty.iter().map(Vec::as_slice), plan, chunk_plans);
            let (ref_copies, ref_chunks, ref_summary) = reference_plan_dirty_ranges(dirty);
            assert_eq!(summary, ref_summary);
            assert_eq!(chunk_plans.as_slice(), ref_chunks.as_slice());
            assert_eq!(plan.copies.len(), ref_copies.len());
            for (copy, (ref_runs, ref_pairs)) in plan.copies.iter().zip(&ref_copies) {
                assert_eq!(plan.copy_runs(copy), ref_runs.as_slice());
                assert_eq!(copy.pairs, *ref_pairs);
            }
        };

        assert_matches(&mut plan, &mut chunk_plans, &[]);

        let mixed = vec![
            vec![],
            vec![(0, 4), (16, 272), (512, 524)],
            vec![(0, 512), (1024, 2048)],
            vec![(1, 5), (8, 11), (12, 268), (272, 276)],
            vec![(0, 64), (4096, 8192), (8192, 8208), (16384, 32768)],
        ];
        assert_matches(&mut plan, &mut chunk_plans, &mixed);

        let many_short: Vec<(usize, usize)> = (0..(RUNS_AT_A_TIME * 2 + 17))
            .map(|i| {
                let off = i * 16;
                if i % 13 == 0 {
                    (off, off + 320)
                } else {
                    (off, off + 8)
                }
            })
            .collect();
        let exact_chunk: Vec<(usize, usize)> = (0..RUNS_AT_A_TIME).map(|i| (i * 8, i * 8 + 4)).collect();
        let minus_one: Vec<(usize, usize)> = (0..(RUNS_AT_A_TIME - 1)).map(|i| (i * 8, i * 8 + 4)).collect();
        assert_matches(&mut plan, &mut chunk_plans, &[minus_one, exact_chunk, many_short]);

        {
            let mut p = PlanBuffers::take();
            let _ = plan_dirty_ranges(mixed.iter().map(Vec::as_slice), &mut p, &mut chunk_plans);
            assert!(p.copies.capacity() >= mixed.len());
        }
        {
            let p = PlanBuffers::take();
            assert!(p.copies.is_empty() && p.runs.is_empty());
            assert!(p.copies.capacity() >= mixed.len());
            assert!(p.runs.capacity() > 0);
        }
        {
            let mut p = PlanBuffers::take();
            p.runs.reserve(MAX_SPARE_RUNS + 128);
            p.copies.reserve(MAX_SPARE_COPIES + 128);
        }
        {
            let spare = SPARE_PLANS.lock().unwrap_or_else(|e| e.into_inner());
            for (c, r) in spare.iter() {
                assert!(c.capacity() <= MAX_SPARE_COPIES);
                assert!(r.capacity() <= MAX_SPARE_RUNS);
            }
        }
    }

    #[test]
    fn pack_copy_tasks_into_reuses_buffers_and_matches_reference() {
        let mut pieces = Vec::new();
        let mut tasks = Vec::new();
        let moves_a = vec![
            (0x1000, 0x2000, 4096),
            (0x10_0000, 0x20_0000, COPY_TASK_BYTES * 2 + 5000),
            (0x90_0000, 0xa0_0000, 1024),
        ];
        pack_copy_tasks_into(&moves_a, &mut pieces, &mut tasks);
        let (ref_p, ref_t) = pack_copy_tasks(&moves_a);
        assert_eq!(pieces, ref_p);
        assert_eq!(tasks, ref_t);
        let cap_p = pieces.capacity();
        let cap_t = tasks.capacity();

        let moves_b = vec![(0x4000, 0x8000, 2048), (0x12000, 0x16000, 4096)];
        pack_copy_tasks_into(&moves_b, &mut pieces, &mut tasks);
        let (ref_p, ref_t) = pack_copy_tasks(&moves_b);
        assert_eq!(pieces, ref_p);
        assert_eq!(tasks, ref_t);
        assert_eq!(pieces.capacity(), cap_p);
        assert_eq!(tasks.capacity(), cap_t);
    }
}
