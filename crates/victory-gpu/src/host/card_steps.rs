//! Steps of a submission that read title memory flights in the air may
//! still write, done on the card in the flights' order instead of on the
//! CPU after a wait for them (`VICTORY_CARD_STEPS`, see [`stage`]).

use std::sync::Arc;

use super::*;
use crate::shadow::Shadow;

/// The stage (`VICTORY_CARD_STEPS`; off by default): `1` constant buffers
/// of descriptor tables (`Step::Fill` with a slot of its own), `2` the
/// title's buffer copies (`Step::Copy`) too, with the steps of the same
/// submission that depend on them. Only with the relay's second stage
/// (`relay_exact`).
///
/// Why: eleven dispatches a frame (the skinning passes, in two early
/// submissions) write through a view of the title's whole 174 MB heap, at
/// places they read out of job records in buffers: no bound of what they
/// write is known before they ran (frame capture replay2: 17af15c4015cb4b6,
/// 55679a0547649d0b, 89d08e561897d4e5, fdd56d97a806bcca and three more,
/// all through one view at offset 5920 of the title's bindless table). The
/// title's ring of constants lies in the same heap. One constant buffer of
/// 480 bytes and one copy of 20 KiB a frame, at a new place of the ring
/// each time, waited for these passes to land: 25-30 ms of a 105 ms frame,
/// the submitting thread standing (run record-1; with `VICTORY_FILL_TITLE=1`
/// in run relaycopy-1 the copy alone took over the wait).
///
/// What is done: a list of ours goes to the card in front of the
/// submission's lists, in the same call. It copies the bytes read from the
/// host copy that the flights write into a buffer of ours, and from there
/// to the destination's host copy (a copy), or the fill's descriptor slot
/// is pointed at that buffer (a fill; the slot is the fill's alone, the
/// root signatures say such descriptors are volatile, and the list that
/// names it has not gone to the card).
///
/// Why that is the value the CPU would have read after the wait. After the
/// wait title memory holds, for every byte read, what the title wrote, or
/// what the last of the flights that wrote it wrote (the landings put it
/// there, in order). The host copy on the card holds the same when our list
/// runs: every flight that may write one of these bytes writes this same
/// host copy ([`holder`]: a write through another host copy, a read-back
/// or a value written behind a flight there, and the old wait is taken),
/// they are all ahead of our list on the queue, and the title's own bytes
/// are brought up to date by a refresh step of our list, which is prepared
/// like any other list's (also under flights' declared writes:
/// `stale_under_flights`, which settles if it cannot). Nothing of this
/// submission writes these bytes earlier than our list: the steps are done
/// in front of all its lists in either case, and among themselves in the
/// order they stand in wherever one depends on another: [`plan`] takes
/// every copy and fill of the submission that writes what a taken one
/// reads or writes, or reads what a taken one writes. Every draw that
/// reads a buffer view of the heap relies on the same refresh and the same
/// order; what is new is only that a constant buffer and a copy do too.
/// Where a page is not mapped the host copy may hold other bytes than the
/// CPU's copy would have left: refused.
///
/// For a copy's destination our list declares a shader write, exactly the
/// bytes copied, after a refresh of them: from there on it is what any
/// shader's write is. The relay compares, and puts what changed into title
/// memory before the title is told anything of this flight (its
/// bottom-of-pipe writes and fences come after, in order); CPU steps of
/// later submissions that read it find it declared and wait, or are done
/// here. Refused: a step of the submission that cannot be taken (a texture,
/// vertices expanded, a fill of memory of another kind) reads the
/// destination behind the copy, or a refresh brings another host copy of it
/// up to date ([`plan`], [`elsewhere`]). While such a copy is in the air a
/// submission that refreshes another host copy of its destination, or
/// reads it in a step that is not checked otherwise, waits for it
/// ([`copied_read`]); with the copy done on the CPU it was there at once.
///
/// What stage 2 does not see: code of ours that reads title memory away
/// from a submission's steps (the pass over textures picked by index, while
/// a list is recorded). With the CPU's copy such a read of the destination
/// found the bytes at once; now it finds them when the flight has landed.
/// The landing tells the guards (`crate::watch::landing`), so a texture
/// made from older bytes is made again. This is why stage 2 is its own.
pub(super) fn stage() -> u32 {
    static STAGE: OnceLock<u32> = OnceLock::new();
    *STAGE.get_or_init(|| match std::env::var("VICTORY_CARD_STEPS").ok().as_deref() {
        Some("1") => 1,
        Some("2") => 2,
        _ => 0,
    })
}

/// Whether a copy at its place in a list ([`place`]) is only in the way of
/// what is done on the card in front of the lists if that stands behind it in
/// them (`VICTORY_PLACED_ORDER=1`; off: wherever it stands), and a
/// submission where it does is cut behind the copy's list ([`cut_for`]). Off:
/// the case did not come up once in runs submit-1 to submit-3, so it has only
/// its tests behind it.
///
/// The fills of constant buffers read the title's ring (7,500 a frame in the
/// opening), and one copy of a few hundred bytes a frame writes into it at its
/// place in a list. The whole submission was refused for it, and stood 40 to
/// 60 ms until the flights had landed (run n19).
fn placed_order() -> bool {
    // Renderer port RT: this order is its part 1.
    if crate::port_rt::on() {
        return true;
    }
    #[cfg(feature = "diagnostics")]
    if let Some(on) = crate::ab::pick("VICTORY_PLACED_ORDER") {
        return on;
    }
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_PLACED_ORDER"))
}

/// Whether a fill behind a copy at its place in a list that reads only bytes
/// the copy writes is redirected on the card to the copy's source
/// (`VICTORY_PLACED_READS=1`).
fn placed_reads() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_PLACED_READS"))
}

/// Fills in `does` behind a placed copy that read only bytes it writes and
/// depend on in-flight writes are redirected to read from the placed copy's
/// source instead. Returns how many were moved.
fn read_behind_placed(does: &mut [Does], written: &[(usize, usize)]) -> usize {
    let placed: Vec<(usize, (usize, usize), usize)> = does
        .iter()
        .enumerate()
        .filter_map(|(i, d)| match *d {
            Does::Placed { dst, src, len } => Some((i, (dst, dst + len), src)),
            _ => None,
        })
        .collect();
    if placed.is_empty() {
        return 0;
    }
    let mut moved = 0;
    for i in 0..does.len() {
        let Does::Fill { src, len, asked, to: true } = does[i] else {
            continue;
        };
        let (mut at, mut before, mut waits) = (src, i, asked);
        let found = loop {
            let Some(&(p, to, from)) =
                placed.iter().rev().find(|&&(p, to, _)| p < before && meet(to, (at, at + len)))
            else {
                break before < i;
            };
            let copies = &does[p + 1..before];
            let between = |range: (usize, usize)| {
                copies.iter().any(|d| matches!(*d, Does::Copy { dst, len: n, .. } if meet((dst, dst + n), range)))
            };
            if at < to.0 || at + len > to.1 || between((at, at + len)) {
                break false;
            }
            waits |= touches(written, to.0, to.1) || touches(written, from, from + (to.1 - to.0));
            (at, before) = (from + (at - to.0), p);
            if between((at, at + len)) {
                break false;
            }
        };
        if found && waits {
            does[i] = Does::Fill { src: at, len, asked: true, to: true };
            moved += 1;
        }
    }
    moved
}

const PLACED_SOURCE: &str = "a copy at its place in a list reads through upload memory what flights write";
const PLACED_READER: &str = "a step other than a fill done on the card reads what a copy at its place writes";

/// How a copy at its place in a list that needs flights' bytes (a source read through upload
/// memory, or a CPU reader behind it) is handled when the card takes the submission's other steps
/// (`VICTORY_PLACED_WAIT`, default `narrow`; `refuse`: refuse the card's steps and wait for every
/// flight; `0`: off).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum PlacedWait {
    Narrow,
    Refuse,
    Off,
}

fn parse_placed_wait(v: Option<&str>) -> PlacedWait {
    match v.map(str::trim) {
        Some("refuse") => PlacedWait::Refuse,
        Some("0") => PlacedWait::Off,
        _ => PlacedWait::Narrow,
    }
}

pub(super) fn placed_wait() -> PlacedWait {
    static SET: OnceLock<PlacedWait> = OnceLock::new();
    *SET.get_or_init(|| parse_placed_wait(std::env::var("VICTORY_PLACED_WAIT").ok().as_deref()))
}

/// Submissions that waited only for a copy at its place's flights since the last line, by why,
/// and the microseconds waited.
static PLACED_WAITS: std::sync::Mutex<Vec<(&'static str, u32)>> = std::sync::Mutex::new(Vec::new());
static PLACED_WAITED_US: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn count_placed_wait(why: &'static str) {
    let mut all = PLACED_WAITS.lock().unwrap_or_else(|e| e.into_inner());
    match all.iter_mut().find(|(w, _)| std::ptr::eq(*w, why)) {
        Some((_, n)) => *n += 1,
        None => all.push((why, 1)),
    }
}

/// Before the submission is prepared: until no flight in the air may write `ranges` (the source
/// and destination of each copy at its place that needs it, [`Taken::placed_wait`]). Landings
/// come in order, so this is the last flight that writes them, not the card's other work.
pub(super) fn wait_for_placed(ranges: &[(usize, usize)]) {
    let started = std::time::Instant::now();
    relay_wait(WHY_READ, |line| !ranges.iter().any(|&(from, to)| touches(&line.written, from, to)));
    PLACED_WAITED_US.fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
}

#[cfg(test)]
fn placed_read_on_cpu(does: &[Does], written: &[(usize, usize)]) -> bool {
    !placed_read_ranges(does, written).is_empty()
}

/// The source and destination of each copy at its place that a step behind it reads on the CPU
/// while flights may write one of them.
fn placed_read_ranges(does: &[Does], written: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    for (p, d) in does.iter().enumerate() {
        let Does::Placed { dst, src, len } = *d else {
            continue;
        };
        if !touches(written, src, src + len) && !touches(written, dst, dst + len) {
            continue;
        }
        let to = (dst, dst + len);
        let read = does[p + 1..].iter().any(|r| match *r {
            Does::Read { from, to: end, .. } => meet((from, end), to),
            Does::Copy { src, len: n, asked: false, .. } | Does::Fill { src, len: n, asked: false, .. } => {
                meet((src, src + n), to)
            }
            Does::Placed { src, len: n, .. } => meet((src, src + n), to),
            _ => false,
        });
        if read {
            ranges.push((src, src + len));
            ranges.push(to);
        }
    }
    ranges
}

/// Why [`plan`] refuses for [`place`].
const BEHIND_PLACED: &str = "a copy at its place in a list writes what it reads, or reads or writes what it writes";

/// The bytes of our buffer between reading and writing: what one submission
/// may do this way (each place read once, however many fills take it).
const BETWEEN: u64 = 4 << 20;

/// The most steps of a submission done this way.
const MOST: usize = 16384;

/// Maximum gap in bytes between two places of the same host copy merged into
/// one `CopyBufferRegion` into the between-buffer (`VICTORY_CARD_STEPS_JOIN`,
/// default 4096; 0 disables coalescing).
fn join_gap() -> usize {
    static GAP: OnceLock<usize> = OnceLock::new();
    *GAP.get_or_init(|| {
        std::env::var("VICTORY_CARD_STEPS_JOIN")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(4096)
    })
}

/// A range of a host copy that steps read, and where it goes in the buffer
/// between ([`lay_out`]).
#[derive(Clone, Copy, Debug, Default)]
struct Place {
    from: usize,
    src: usize,
    len: usize,
    level: u32,
    slot: bool,
    at: u64,
}

/// One coalesced copy into the buffer between.
#[derive(Debug)]
struct Span {
    first: usize,
    src: usize,
    len: usize,
    level: u32,
    at: u64,
}

/// Lays out places in the between-buffer (setting each `Place::at`) and merges
/// runs of the same host copy & level separated by at most `gap` bytes while
/// preserving 256-byte CBV slot alignment.
///
/// Constant-buffer slots (`p.slot == true`) are grouped by `p.src % 256` phase
/// so 16/64/128-byte-aligned Xbox CBV rings coalesce into a handful of spans
/// instead of thousands of individual `CopyBufferRegion` commands while every
/// CBV `Place::at` remains strictly 256-byte aligned.
fn lay_out(places: &mut [Place], gap: usize) -> Vec<Span> {
    let mut order: Vec<usize> = (0..places.len()).collect();
    order.sort_by_key(|&i| {
        let p = places[i];
        let phase = if gap > 0 && p.slot { (p.src % 256) as u16 } else { 0x100 };
        (p.from, p.level, phase, p.src)
    });
    let mut spans: Vec<Span> = Vec::new();
    let mut open = false;
    let mut end = 0u64;
    for i in order {
        let p = places[i];
        let joins = open
            && gap > 0
            && spans.last().is_some_and(|s| {
                places[s.first].from == p.from
                    && s.level == p.level
                    && p.src >= s.src
                    && p.src <= s.src + s.len + gap
                    && (!p.slot || (s.at + (p.src - s.src) as u64).is_multiple_of(256))
            });
        if joins {
            let s = spans.last_mut().unwrap_or_else(|| unreachable!());
            s.len = s.len.max(p.src + p.len - s.src);
            places[i].at = s.at + (p.src - s.src) as u64;
            end = end.max(s.at + s.len as u64);
        } else {
            let base = end.next_multiple_of(256);
            // Slot spans start at a 256-byte boundary so every same-phase slot
            // joined into them lands at a 256-byte boundary too; non-slot spans
            // mirror `src % 256` so any 256-aligned slot joined later stays aligned.
            let at = if p.slot || gap == 0 { base } else { base + (p.src % 256) as u64 };
            places[i].at = at;
            spans.push(Span { first: i, src: p.src, len: p.len, level: p.level, at });
            end = at + p.len as u64;
            open = gap > 0;
        }
    }
    spans
}

/// Runs [`lay_out`] with `gap`, stepping down to tighter gaps (`512`, `0`) if
/// phase-grouped coalescing would exceed `limit` bytes in the between-buffer.
fn lay_out_bounded(places: &mut [Place], gap: usize, limit: u64) -> (Vec<Span>, u64) {
    let mut spans = lay_out(places, gap);
    let mut end = spans.iter().map(|s| s.at + s.len as u64).max().unwrap_or(0);
    if end > limit && gap > 512 {
        spans = lay_out(places, 512);
        end = spans.iter().map(|s| s.at + s.len as u64).max().unwrap_or(0);
    }
    if end > limit && gap > 0 {
        spans = lay_out(places, 0);
        end = spans.iter().map(|s| s.at + s.len as u64).max().unwrap_or(0);
    }
    (spans, end)
}

/// How a fill's bytes get where its list reads them, if the card brings
/// them.
#[derive(Clone)]
pub(super) enum FillTo {
    /// A descriptor slot that shows the fill's memory, and nothing else does
    /// (title heap, slot): it is made to show our buffer instead.
    Slot(usize, u32),
    /// Multiple descriptor slots sharing one deduplicated constant-buffer copy
    /// (`VICTORY_CBV_ONCE=1`): every slot is pointed at the same card buffer slice.
    Slots(Vec<(usize, u32)>),
    /// Same as [`FillTo::Slots`] past 16 sharing slots, with an `AddressHash`
    /// set so deduplicating per-frame CBVs across 1,000+ draws stays O(1)
    /// without increasing `size_of::<Step>()`.
    Many(
        Box<(
            Vec<(usize, u32)>,
            std::collections::HashSet<(usize, u32), std::hash::BuildHasherDefault<crate::host::AddressHash>>,
        )>,
    ),
    /// A buffer the card can write, filled from its beginning.
    Buffer(ID3D12Resource),
}

impl FillTo {
    /// Threshold at which [`FillTo::Slots`] promotes to [`FillTo::Many`] for O(1) dedup.
    const MANY_AT: usize = 16;

    /// Attaches another sharing CBV descriptor `slot` to this fill target.
    /// Returns `false` if the target is a `Buffer` fill rather than CBV slots.
    pub(super) fn add_slot(&mut self, slot: (usize, u32)) -> bool {
        match self {
            FillTo::Slot(heap, index) => {
                let first = (*heap, *index);
                if first != slot {
                    *self = FillTo::Slots(vec![first, slot]);
                }
                true
            }
            FillTo::Slots(slots) => {
                if !slots.contains(&slot) {
                    if slots.len() >= Self::MANY_AT {
                        let mut vec = std::mem::take(slots);
                        let mut set: std::collections::HashSet<
                            (usize, u32),
                            std::hash::BuildHasherDefault<crate::host::AddressHash>,
                        > = std::collections::HashSet::with_capacity_and_hasher(
                            vec.len() * 2,
                            Default::default(),
                        );
                        set.extend(vec.iter().copied());
                        set.insert(slot);
                        vec.push(slot);
                        *self = FillTo::Many(Box::new((vec, set)));
                    } else {
                        slots.push(slot);
                    }
                }
                true
            }
            FillTo::Many(many) => {
                if many.1.insert(slot) {
                    many.0.push(slot);
                }
                true
            }
            FillTo::Buffer(_) => false,
        }
    }
}

/// Title memory something in the air writes: the host copy it goes through
/// (`None`: none, the bytes reach title memory when the flight lands), from,
/// to, and whether it is the destination of a copy done here.
pub(super) struct Writer {
    shadow: Option<Arc<Shadow>>,
    from: usize,
    to: usize,
    copy: bool,
}

/// What `items` of the line write.
pub(super) fn writers(items: &[Late]) -> Vec<Writer> {
    let mut out = Vec::new();
    for item in items {
        match item {
            Late::Run(flight) => {
                for (shadow, ranges) in &flight.back {
                    out.extend(ranges.iter().map(|&(from, to)| Writer {
                        shadow: Some(shadow.clone()),
                        from,
                        to,
                        copy: false,
                    }));
                }
                for &i in &flight.order {
                    for &(_, at, shape) in &flight.lists[i].host().deferred().backs {
                        out.push(Writer {
                            shadow: None,
                            from: at,
                            to: at + shape.guest_bytes(),
                            copy: false,
                        });
                    }
                }
                out.extend(flight.own.iter().flat_map(Taken::copied));
            }
            Late::Write(at, _, bytes) => out.push(Writer {
                shadow: None,
                from: *at,
                to: *at + *bytes,
                copy: false,
            }),
            Late::Signal(..) => {}
        }
    }
    out
}

/// The destinations of copies done here that have not landed.
pub(super) fn copies(line: &Line) -> Vec<Writer> {
    if stage() < 2 {
        return Vec::new();
    }
    let flying = line.line.iter().filter_map(|l| match l {
        Late::Run(flight) => flight.own.as_ref(),
        _ => None,
    });
    let landing = line.landing.iter().filter(|w| w.copy).map(|w| Writer {
        shadow: w.shadow.clone(),
        ..*w
    });
    flying.flat_map(Taken::copied).chain(landing).collect()
}

/// Whether `runs` refresh another host copy of a destination in `copies`,
/// or read it in a step that flights are not waited for otherwise
/// (`Step::Host`): that reads title memory, where the copy is not yet.
pub(super) fn copied_read(copies: &[Writer], runs: &[&HostList]) -> bool {
    if copies.is_empty() {
        return false;
    }
    runs.iter().any(|list| {
        list.deferred().copies.iter().any(|step| match step {
            Step::Refresh(shadow, at, len) => copies
                .iter()
                .any(|w| w.from < *at + *len && *at < w.to && w.shadow.as_ref().is_none_or(|s| !Arc::ptr_eq(s, shadow))),
            Step::Host(_, (from, to)) => copies.iter().any(|w| w.from < *to && *from < w.to),
            Step::Plane((at, len), _) => copies.iter().any(|w| w.from < at.saturating_add(*len) && *at < w.to),
            _ => false,
        })
    })
}

/// What a step of a submission does to title memory, as the plan sees it.
/// `asked`: flights in the air stop it from being done on the CPU now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Does {
    Copy { dst: usize, src: usize, len: usize, asked: bool },
    /// `to`: its memory can be given the bytes on the card.
    Fill { src: usize, len: usize, asked: bool, to: bool },
    /// Another read on the CPU (a texture, vertices expanded).
    Read { from: usize, to: usize, asked: bool },
    /// A refresh of a host copy (named by its address).
    #[cfg(test)]
    Refresh { shadow: usize, from: usize, to: usize },
    /// A copy that its list does on the card ([`place`]).
    Placed { dst: usize, src: usize, len: usize },
    /// Anything, anywhere.
    Run,
}

fn meet(a: (usize, usize), b: (usize, usize)) -> bool {
    a.0 < b.1 && b.0 < a.1
}

/// The bytes `d` reads and writes as a copy or a fill (empty ranges for
/// what it does not).
fn reads_writes(d: &Does) -> Option<((usize, usize), (usize, usize))> {
    match *d {
        Does::Copy { dst, src, len, .. } => Some(((src, src + len), (dst, dst + len))),
        Does::Fill { src, len, .. } => Some(((src, src + len), (0, 0))),
        _ => None,
    }
}

fn touched(ranges: &[(usize, usize)], r: (usize, usize)) -> bool {
    touches(ranges, r.0, r.1)
}

/// The steps of `does` (by place) to be done on the card, in order, each
/// with its level; or why not. All that are asked for, and every copy and
/// fill that is in the way of one that is done there: it writes what that
/// one reads or writes, or reads what it writes, whichever comes first. So
/// what is left on the CPU writes none of their bytes, and reads of them
/// only what a taken copy has not been told to write yet: bytes a step
/// ahead of it reads, in title memory as it is.
///
/// `behind`: for [`BEHIND_PLACED`], the copy at its place and the first step
/// behind it that is in its way.
///
/// Steps of a level are done together, every read before every write; a
/// step that writes what an earlier one reads or writes, or reads what it
/// writes, is of a higher level. Our list does them level by level.
fn plan(
    does: &[Does],
    stage: u32,
    by_order: bool,
    behind: &mut Option<(usize, usize)>,
    mut by_order_helped: Option<&mut bool>,
) -> Result<Vec<(usize, u32)>, &'static str> {
    let takes = |d: &Does| match *d {
        Does::Copy { .. } if stage < 2 => Err("a buffer copy (VICTORY_CARD_STEPS=2 does it on the card)"),
        Does::Fill { to: false, .. } => Err("a fill of memory the card cannot be given the bytes of"),
        _ => Ok(()),
    };
    let mut taken = vec![false; does.len()];
    let mut taken_count = 0usize;
    let (mut read, mut written) = (Vec::new(), Vec::new());
    let mut more = Vec::new();
    let mut has_any_copy = false;
    for (i, d) in does.iter().enumerate() {
        match *d {
            Does::Run => return Err("a step of ours runs"),
            Does::Read { asked: true, .. } => return Err("a texture reads it"),
            Does::Copy { asked, .. } => {
                has_any_copy = true;
                if asked {
                    more.push(i);
                }
            }
            Does::Fill { asked: true, .. } => more.push(i),
            _ => {}
        }
    }
    while !more.is_empty() {
        // (Joined once for the round: one by one the 2,800 fills of a frame
        // sorted the ranges each time, 16 ms of the submitting thread.)
        let (mut reads, mut writes) = (Vec::new(), Vec::new());
        for i in std::mem::take(&mut more) {
            takes(&does[i])?;
            if !taken[i] {
                taken[i] = true;
                taken_count += 1;
            }
            if let Some((r, w)) = reads_writes(&does[i]) {
                if w.0 < w.1 && meet(r, w) {
                    return Err("a copy onto itself");
                }
                reads.push(r);
                if w.0 < w.1 {
                    writes.push(w);
                }
            }
        }
        join_ranges(&mut read, reads);
        if !writes.is_empty() {
            join_ranges(&mut written, writes);
        }
        if taken_count > MOST {
            return Err("too many steps depend on it");
        }
        // Only `Does::Copy` writes memory, so with no writes taken yet and no
        // copies anywhere in `does`, no untaken step can conflict.
        if written.is_empty() && !has_any_copy {
            break;
        }
        for (i, d) in does.iter().enumerate() {
            // A fill that cannot be taken is looked at below.
            if taken[i] || matches!(d, Does::Fill { to: false, .. }) {
                continue;
            }
            if written.is_empty() {
                if let Does::Copy { dst, len, .. } = *d
                    && touched(&read, (dst, dst + len))
                {
                    more.push(i);
                }
            } else if let Some((r, w)) = reads_writes(d)
                && (touched(&written, r) || touched(&written, w) || touched(&read, w))
            {
                more.push(i);
            }
        }
    }
    // A copy at its place in a list comes after what is done in front of all
    // of them: as it should after the steps ahead of it, but not after those
    // behind it that read or write its bytes.
    for (p, d) in does.iter().enumerate() {
        if let Does::Placed { dst, src, len } = *d
            && (touched(&read, (dst, dst + len)) || touched(&written, (dst, dst + len)) || touched(&written, (src, src + len)))
        {
            let (to, from) = ((dst, dst + len), (src, src + len));
            let in_the_way = |i: usize| {
                reads_writes(&does[i]).is_some_and(|(r, w)| meet(r, to) || w.0 < w.1 && (meet(w, to) || meet(w, from)))
            };
            let found = (p + 1..does.len()).find(|&i| taken[i] && in_the_way(i));
            *behind = found.map(|i| (p, i));
            if !by_order || found.is_some() {
                return Err(BEHIND_PLACED);
            }
            if let Some(helped) = by_order_helped.as_deref_mut() {
                *helped = true;
            }
        }
    }
    // Fast path: no taken step writes title memory (the common open-world case
    // of pure CBV fills): nothing behind can read what we write, and every
    // taken step runs together at level 0.
    if written.is_empty() {
        let mut out = Vec::with_capacity(taken_count);
        for (i, &is_taken) in taken.iter().enumerate() {
            if is_taken && reads_writes(&does[i]).is_some() {
                out.push((i, 0));
            }
        }
        return Ok(out);
    }
    let order: Vec<usize> = (0..does.len()).filter(|&i| taken[i]).collect();
    // What stays on the CPU and reads what an earlier taken copy writes
    // would read it too early.
    let mut behind: Vec<(usize, usize)> = Vec::new();
    for (i, d) in does.iter().enumerate() {
        if taken[i] {
            if let Some((_, w)) = reads_writes(d)
                && w.0 < w.1
            {
                join_ranges(&mut behind, [w]);
            }
            continue;
        }
        match *d {
            Does::Read { from, to, .. } if touched(&behind, (from, to)) => {
                return Err("a texture or expanded vertices read what it writes");
            }
            Does::Fill { src, len, .. } if touched(&behind, (src, src + len)) => {
                return Err("a fill of memory the card cannot be given the bytes of reads what it writes");
            }
            _ => {}
        }
    }
    let mut out: Vec<(usize, u32)> = Vec::with_capacity(order.len());
    // The copies among them, which alone put others behind them or have to
    // stand behind others.
    let mut copies: Vec<usize> = Vec::new();
    for &i in &order {
        let Some((r, w)) = reads_writes(&does[i]) else {
            continue;
        };
        let writes = w.0 < w.1;
        let mut level = 0;
        // Behind what writes what this reads or writes, and, if this
        // writes, behind what reads it.
        if writes {
            for &(j, at) in &out {
                let Some((jr, jw)) = reads_writes(&does[j]) else {
                    continue;
                };
                if at >= level && (meet(jw, r) || meet(jw, w) || meet(jr, w)) {
                    level = at + 1;
                }
            }
            copies.push(out.len());
        } else {
            for &k in &copies {
                let (j, at) = out[k];
                let Some((jr, jw)) = reads_writes(&does[j]) else {
                    continue;
                };
                if at >= level && (meet(jw, r) || meet(jw, w) || meet(jr, w)) {
                    level = at + 1;
                }
            }
        }
        out.push((i, level));
    }
    Ok(out)
}

/// Whether any refresh in `runs` brings a host copy other than `shadow` up to
/// date in `[from, to)` (used only for the rare `Does::Copy` path so `does_of`
/// can omit tens of thousands of `Step::Refresh` entries per frame).
fn elsewhere_in(runs: &[&HostList], shadow: usize, from: usize, to: usize) -> bool {
    runs.iter().any(|list| {
        list.deferred().copies.iter().any(|step| match step {
            Step::Refresh(s, at, len) => {
                Arc::as_ptr(s) as usize != shadow && meet((*at, *at + *len), (from, to))
            }
            _ => false,
        })
    })
}

/// Whether a refresh of `does` brings a host copy other than `shadow` up to
/// date in `[from, to)`.
#[cfg(test)]
fn elsewhere(does: &[Does], shadow: usize, from: usize, to: usize) -> bool {
    does.iter().any(|d| match *d {
        Does::Refresh { shadow: s, from: a, to: b } => s != shadow && meet((a, b), (from, to)),
        _ => false,
    })
}

/// The host copy that holds `[from, to)` on the card once what `writers`
/// write is there: the one they all write it through, or without any the
/// one shaders would be given.
#[cfg(test)]
fn holder(writers: &[Writer], from: usize, to: usize) -> Result<Arc<Shadow>, &'static str> {
    let mut found: Option<&Arc<Shadow>> = None;
    for w in writers.iter().filter(|w| meet((w.from, w.to), (from, to))) {
        match (&w.shadow, found) {
            (None, _) => return Err("a read-back or a value behind a flight is written there"),
            (Some(s), Some(f)) if !Arc::ptr_eq(s, f) => return Err("flights write it through two host copies"),
            (Some(s), _) => found = Some(s),
        }
    }
    let shadow = match found {
        Some(s) => s.clone(),
        None => crate::shadow::find(from as u64, (to - from) as u64).ok_or("no host copy of it")?,
    };
    let (start, len) = shadow.span();
    if shadow.in_place() || (from as u64) < start || to as u64 > start + len {
        return Err("no host copy holds all of it");
    }
    Ok(shadow)
}

/// Indexed view of in-flight `Writer` spans for O(1)/O(log W) `holder` queries
/// across thousands of constant-buffer fills targeting the same ring buffer.
struct WriterIndex {
    writers: Vec<Writer>,
    /// `prefix_max_to[k] = max(writers[0..=k].to)`, enabling backward early-out.
    prefix_max_to: Vec<usize>,
    /// Verified conflict-free sub-span `(from, to, shadow)` inside a covering
    /// writer whose `shadow` holds `[from, to)` and is not in-place.
    fast_span: Option<(usize, usize, Arc<Shadow>)>,
}

impl WriterIndex {
    fn new(mut writers: Vec<Writer>) -> Self {
        writers.sort_unstable_by_key(|w| w.from);
        let mut prefix_max_to = Vec::with_capacity(writers.len());
        let mut max_to = 0usize;
        for w in &writers {
            max_to = max_to.max(w.to);
            prefix_max_to.push(max_to);
        }
        Self { writers, prefix_max_to, fast_span: None }
    }

    fn push(&mut self, writer: Writer) {
        self.fast_span = None;
        let at = self.writers.partition_point(|w| w.from <= writer.from);
        self.writers.insert(at, writer);
        self.prefix_max_to.resize(self.writers.len(), 0);
        let mut max_to = if at > 0 { self.prefix_max_to[at - 1] } else { 0 };
        for i in at..self.writers.len() {
            max_to = max_to.max(self.writers[i].to);
            self.prefix_max_to[i] = max_to;
        }
    }

    /// Whether any writer overlapping `[from, to)` is `None` or a shadow other
    /// than `shadow`.
    fn has_conflict(&self, from: usize, to: usize, shadow: &Arc<Shadow>) -> bool {
        let mut k = self.writers.partition_point(|w| w.from < to);
        while k > 0 {
            k -= 1;
            if self.prefix_max_to[k] <= from {
                break;
            }
            let w = &self.writers[k];
            if w.to > from {
                match &w.shadow {
                    None => return true,
                    Some(s) if !Arc::ptr_eq(s, shadow) => return true,
                    _ => {}
                }
            }
        }
        false
    }

    /// Exact equivalent of [`holder`], with O(1) fast-path cache for clean
    /// covering spans (e.g. the title's 174 MB heap ring buffer) and O(log W)
    /// interval pruning otherwise.
    fn holder(&mut self, from: usize, to: usize) -> Result<Arc<Shadow>, &'static str> {
        if from < to
            && let Some((cf, ct, ref shadow)) = self.fast_span
            && from >= cf
            && to <= ct
        {
            return Ok(shadow.clone());
        }
        let mut found: Option<&Arc<Shadow>> = None;
        let mut covering: Option<(usize, usize)> = None;
        let mut k = self.writers.partition_point(|w| w.from < to);
        while k > 0 {
            k -= 1;
            if self.prefix_max_to[k] <= from {
                break;
            }
            let w = &self.writers[k];
            if w.to > from {
                match (&w.shadow, found) {
                    (None, _) => return Err("a read-back or a value behind a flight is written there"),
                    (Some(s), Some(f)) if !Arc::ptr_eq(s, f) => {
                        return Err("flights write it through two host copies");
                    }
                    (Some(s), _) => {
                        found = Some(s);
                        if w.from <= from && to <= w.to {
                            let width = w.to - w.from;
                            if covering.is_none_or(|(cf, ct)| width > ct - cf) {
                                covering = Some((w.from, w.to));
                            }
                        }
                    }
                }
            }
        }
        let shadow = match found {
            Some(s) => s.clone(),
            None => crate::shadow::find(from as u64, (to - from) as u64).ok_or("no host copy of it")?,
        };
        let (start, len) = shadow.span();
        if shadow.in_place() || (from as u64) < start || to as u64 > start + len {
            return Err("no host copy holds all of it");
        }
        let (cf, ct) = match covering {
            Some((cov_from, cov_to)) => (cov_from.max(start as usize), cov_to.min((start + len) as usize)),
            None => (start as usize, (start + len) as usize),
        };
        if cf < ct && !self.has_conflict(cf, ct, &shadow) {
            self.fast_span = Some((cf, ct, shadow.clone()));
        }
        Ok(shadow)
    }

    /// Borrowed fast-path check for [`Self::fast_span`]: avoids `Arc::clone`
    /// and `Arc::drop` atomic traffic across thousands of fills in the same heap.
    #[inline]
    fn fast_holder(&self, from: usize, to: usize) -> Option<&Arc<Shadow>> {
        if from < to
            && let Some((cf, ct, ref shadow)) = self.fast_span
            && from >= cf
            && to <= ct
        {
            Some(shadow)
        } else {
            None
        }
    }
}

/// What the steps of `runs` do, and which step each is (its list by address,
/// its place in it), plus whether any `Step::Placed` was present.
/// `Step::Refresh` is omitted because `plan()` never inspects refreshes and the
/// rare `Does::Copy` path checks refreshes directly via [`elsewhere_in`], cutting
/// `does`/`steps` by ~25x (~50,000 -> ~2,000 entries/frame).
fn does_of(
    written: &[(usize, usize)],
    runs: &[&HostList],
    mut fills: Option<&mut Vec<(usize, FillTo)>>,
) -> (Vec<Does>, Vec<(usize, usize)>, bool) {
    let mut does = Vec::new();
    // Which step each is. One list's lock at a time: a submission may
    // name a list twice.
    let mut steps = Vec::new();
    let mut has_placed = false;
    for list in runs {
        let front = list.front_summary(false);
        if front.card_steps.is_empty() {
            continue;
        }
        let addr = std::ptr::from_ref::<HostList>(list) as usize;
        let deferred = list.deferred();
        for &idx in &front.card_steps {
            let i = idx as usize;
            let step = &deferred.copies[i];
            let does_idx = does.len();
            let entry = match step {
                &Step::Copy(dst, src, len) => Does::Copy {
                    dst,
                    src,
                    len,
                    asked: copy_blocked(written, dst, src, len).is_some(),
                },
                Step::Fill(_, src, len, to) => {
                    if let (Some(out), Some(dest)) = (fills.as_deref_mut(), to) {
                        out.push((does_idx, dest.clone()));
                    }
                    Does::Fill {
                        src: *src,
                        len: *len,
                        asked: read_blocked(written, *src, *len),
                        to: to.is_some(),
                    }
                }
                Step::Texture(staging) | Step::TextureReady(staging) => {
                    let (at, len) = staging.memory();
                    Does::Read {
                        from: at,
                        to: at + len,
                        asked: touches(written, at, at + len),
                    }
                }
                &Step::Plane((at, len), _) => Does::Read {
                    from: at,
                    to: at.saturating_add(len),
                    asked: touches(written, at, at.saturating_add(len)),
                },
                &Step::Host(_, (from, to)) if from < to => Does::Read { from, to, asked: false },
                Step::Run(_) => Does::Run,
                Step::Placed(p) => {
                    has_placed = true;
                    Does::Placed { dst: p.dst, src: p.src, len: p.len }
                }
                Step::Refresh(..) | Step::GpuWrite(..) | Step::Host(..) => continue,
            };
            does.push(entry);
            steps.push((addr, i));
        }
    }
    (does, steps, has_placed)
}

/// With flights in the air: before which of `runs` the submission is cut so
/// that what reads or writes the bytes of a copy at its place in an earlier
/// list ([`BEHIND_PLACED`]) is done on the card in front of a submission of
/// its own, behind that copy.
pub(super) fn cut_for(runs: &[&HostList]) -> Option<usize> {
    if stage() == 0 || !relay_exact() || !placed_order() || runs.len() < 2 {
        return None;
    }
    // (Most submissions have none.)
    let first = runs.iter().position(|l| l.front_summary(false).has_placed)?;
    if first + 1 == runs.len() {
        return None;
    }
    let written = line().blocking().clone();
    blocked_by(&written, runs, false)?;
    let (does, steps, _) = does_of(&written, runs, None);
    let mut behind = None;
    if plan(&does, stage(), true, &mut behind, None) != Err(BEHIND_PLACED) {
        return None;
    }
    let (placed, reader) = behind?;
    let place = |i: usize| runs.iter().position(|l| std::ptr::from_ref::<HostList>(l) as usize == steps[i].0);
    let cut = place(placed)? + 1;
    let apart = place(reader)? >= cut;
    crate::port_rt::count(if apart { crate::port_rt::CUT } else { crate::port_rt::SAME_LIST });
    if !apart {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            tracing::info!(
                placed = ?does[placed],
                reader = ?does[reader],
                "renderer port RT: first same-list step behind a copy at its place"
            );
        });
    }
    apart.then_some(cut)
}

/// Per-submission cache of mapped title-memory spans/pages so thousands of CBV
/// fills inside the same view heap validate in O(1) without per-page HashMap
/// insertions or repeated `inplace::views()` lock acquisitions.
#[derive(Default)]
struct MappedCache {
    last_span: (usize, usize),
    spans: Vec<(usize, usize)>,
    pages: HashMap<usize, ()>,
}

/// Whether every page of `[from, to)` can be read (through the kernel:
/// asking Windows walks the page tables, milliseconds in the title's heap).
fn mapped(from: usize, to: usize, known: &mut MappedCache) -> bool {
    const PAGE: usize = 4096;
    if from >= to {
        return true;
    }
    if from >= known.last_span.0 && to <= known.last_span.1 {
        return true;
    }
    for &(lo, hi) in &known.spans {
        if from >= lo && to <= hi {
            known.last_span = (lo, hi);
            return true;
        }
    }
    let first = from / PAGE;
    let last = to.div_ceil(PAGE);
    if !known.pages.is_empty() && (first..last).all(|page| known.pages.contains_key(&page)) {
        return true;
    }
    if crate::texture::mapped_by_views()
        && let Some((lo, hi)) = crate::inplace::shown_span_containing(from, to - from)
    {
        known.last_span = (lo, hi);
        known.spans.push((lo, hi));
        return true;
    }
    (first..last).all(|page| {
        known.pages.contains_key(&page) || {
            let there = read_into((page * PAGE).max(from) as *const u8, &mut [0]);
            if there {
                known.pages.insert(page, ());
            }
            there
        }
    })
}

/// A table by addresses and numbers of ours.
type HashMap<K, V> = std::collections::HashMap<K, V, std::hash::BuildHasherDefault<AddressHash>>;

/// A step done on the card.
struct Op {
    /// Index into `take_steps`'s deduplicated `shadows` table, and source title address.
    from: (u32, usize),
    len: usize,
    /// Its place in the buffer between.
    at: u64,
    level: u32,
    to: To,
}

enum To {
    /// A host copy, and the title address.
    Copy(Arc<Shadow>, usize),
    /// A descriptor slot (title heap, slot).
    Slot(usize, u32),
    /// Multiple descriptor slots sharing one deduplicated constant-buffer copy.
    Slots(Vec<(usize, u32)>),
    /// A buffer's beginning.
    Buffer(ID3D12Resource),
}

/// Records a level of what [`stage`] describes into `list` (open): `reads`
/// are copied into `between` (source, offset in it, offset in `between`,
/// bytes), then `writes` out of it (destination, offset in it, offset in
/// `between`, bytes). `between` is left readable as constants (and must be
/// so, unless this is the `first` level), the others in the common state,
/// as the submission's lists expect them.
fn record(
    first_uav: Option<&[&ID3D12Resource]>,
    list: &ID3D12GraphicsCommandList,
    between: &ID3D12Resource,
    reads: &[(&ID3D12Resource, u64, u64, u64)],
    writes: &[(&ID3D12Resource, u64, u64, u64)],
) {
    let common = D3D12_RESOURCE_STATE_COMMON;
    let (source, dest) = (D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COPY_DEST);
    let mut sources: Vec<&ID3D12Resource> = Vec::new();
    let mut dests: Vec<&ID3D12Resource> = Vec::new();
    for (all, list) in [(reads, &mut sources), (writes, &mut dests)] {
        for &(buffer, ..) in all {
            if list.last().is_none_or(|b| b.as_raw() != buffer.as_raw())
                && !list.iter().any(|b| b.as_raw() == buffer.as_raw())
            {
                list.push(buffer);
            }
        }
    }
    let both = |b: &ID3D12Resource| dests.iter().any(|d| d.as_raw() == b.as_raw());
    let constants = source | D3D12_RESOURCE_STATE_VERTEX_AND_CONSTANT_BUFFER;
    let mut barriers = vec![transition(between, dest, constants)];
    barriers.extend(sources.iter().map(|b| transition(b, source, if both(b) { dest } else { common })));
    let done: Vec<D3D12_RESOURCE_BARRIER> = dests.iter().map(|b| transition(b, dest, common)).collect();
    // SAFETY: an open list; live buffers, and the callers' ranges lie in
    // them. The buffers start in the common state (the list is the first of
    // its call) and are promoted by their first use.
    unsafe {
        if let Some(extra_uav) = first_uav {
            // What earlier lists' shaders wrote to the buffers these levels
            // read or overwrite, first.
            let uav = crate::host::scoped_uav_barriers(
                sources
                    .iter()
                    .copied()
                    .chain(dests.iter().copied())
                    .chain(extra_uav.iter().copied()),
            );
            if !uav.is_empty() {
                list.ResourceBarrier(&uav);
            }
        } else {
            list.ResourceBarrier(&[transition(between, constants, dest)]);
        }
        for &(buffer, offset, at, len) in reads {
            list.CopyBufferRegion(between, at, buffer, offset, len);
        }
        list.ResourceBarrier(&barriers);
        for &(buffer, offset, at, len) in writes {
            list.CopyBufferRegion(buffer, offset, between, at, len);
        }
        if !done.is_empty() {
            list.ResourceBarrier(&done);
        }
    }
}

/// The list in front of a submission's, and its buffer ([`BETWEEN`] bytes).
struct Own {
    list: HostList,
    between: ID3D12Resource,
    /// True while `list` is still freshly open and unrecorded since creation
    /// (e.g. when deferred submissions record via `SendPreludeBundle` instead).
    fresh_open: bool,
}

// SAFETY: D3D12 objects are free-threaded, and the list is touched by one
// thread at a time (the submitting one until it is sent, then the one that
// lands it, then nobody until it is taken out of `POOL`).
unsafe impl Send for Own {}

/// Those that have landed: closed (or still freshly open), their steps dropped.
static POOL: Mutex<Vec<Own>> = Mutex::new(Vec::new());

/// Since the last frame-rate line: fills and copies done on the card, their
/// bytes, and submissions that waited instead, refused by a check.
static DONE: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];
/// Coalesced read copies issued into the between-buffer ([`lay_out`]).
static READS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Deferred constant-buffer slot writes for a published submission
/// ([`crate::host::off_line`]), executed on the sender thread after the
/// submission's heap-sync round completes and before its lists execute.
pub(super) struct Slots {
    ops: Vec<(usize, u32, u64, u32)>,
    between: ID3D12Resource,
}

// SAFETY: D3D12 resources are free-threaded; each `Slots` value is written
// once on the sender thread in submission order.
unsafe impl Send for Slots {}

impl Slots {
    pub(super) fn write(self) {
        let Slots { ops, between } = self;
        if ops.is_empty() {
            return;
        }
        if ops.len() < 256 {
            crate::descriptor::constant_slots(&between, ops);
        } else {
            let mut buckets: [Vec<(usize, u32, u64, u32)>; 8] = Default::default();
            for (heap, index, gpu, len) in ops {
                buckets[(index as usize / 4) & 7].push((heap, index, gpu, len));
            }
            crate::land::each_view(true, 8, &|part| {
                if !buckets[part].is_empty() {
                    crate::descriptor::constant_slots(&between, buckets[part].iter().copied());
                }
            });
        }
    }
}

struct RecordLevel {
    reads: Vec<(u32, u64, u64, u64)>,
    writes: Vec<(u32, u64, u64, u64)>,
}

/// Owned GPU copy plan for [`Host::card_steps`], recorded on `victory-send`
/// inside `SendPreludeBundle` when `VICTORY_SPLIT_SEND=1` + `VICTORY_OFF_LINE=1`
/// so D3D12 allocator/list `Reset`, `CopyBufferRegion`, and `Close` stay off
/// `victory-submit`.
pub(super) struct RecordPlan {
    between: ID3D12Resource,
    buffers: Vec<ID3D12Resource>,
    levels: Vec<RecordLevel>,
}

// SAFETY: D3D12 resources are free-threaded; all COM references are owned
// inside `RecordPlan` and kept alive through GPU execution by `SendPreludeBundle`.
unsafe impl Send for RecordPlan {}

/// Records `plan` into an open D3D12 graphics command list.
pub(super) fn record_plan(list: &ID3D12GraphicsCommandList, plan: &RecordPlan) {
    let all_bufs: Vec<&ID3D12Resource> = plan.buffers.iter().collect();
    for (idx, level) in plan.levels.iter().enumerate() {
        let reads: Vec<(&ID3D12Resource, u64, u64, u64)> = level
            .reads
            .iter()
            .map(|&(buf, offset, at, len)| (&plan.buffers[buf as usize], offset, at, len))
            .collect();
        let writes: Vec<(&ID3D12Resource, u64, u64, u64)> = level
            .writes
            .iter()
            .map(|&(buf, offset, at, len)| (&plan.buffers[buf as usize], offset, at, len))
            .collect();
        record(
            (idx == 0).then_some(all_bufs.as_slice()),
            list,
            &plan.between,
            &reads,
            &writes,
        );
    }
}

/// What [`Host::card_steps`] took off a submission: the list that does it,
/// for the submission to run first, and the steps the CPU leaves out (per
/// distinct list address, a dense bitmap indexed by step position).
pub(super) struct Taken {
    own: Own,
    steps: Vec<(usize, Vec<bool>)>,
    copied: Vec<(Arc<Shadow>, usize, usize)>,
    slots: Option<Slots>,
    record: Option<RecordPlan>,
    /// What the submission still waits for before it is prepared ([`wait_for_placed`]): the
    /// source and destination of copies at their place that need flights' bytes.
    placed_wait: Vec<(usize, usize)>,
}

impl Taken {
    pub(super) fn list(&self) -> &HostList {
        &self.own.list
    }

    /// See [`Taken::placed_wait`]'s field.
    pub(super) fn placed_wait(&self) -> &[(usize, usize)] {
        &self.placed_wait
    }

    /// Takes deferred slot writes to be executed on the sender thread
    /// ([`crate::host::off_line`]).
    pub(super) fn slots(&mut self) -> Option<Slots> {
        self.slots.take()
    }

    /// Takes the deferred D3D12 copy plan to be recorded on `victory-send`
    /// ([`crate::host::off_line`]).
    pub(super) fn record(&mut self) -> Option<RecordPlan> {
        self.record.take()
    }

    /// Returns the dense taken-step bitmap for `list`, hoisted once per list in
    /// `Host::submit` instead of searching `self.steps` on every deferred step.
    #[inline]
    pub(super) fn for_list(&self, list: &HostList) -> Option<&[bool]> {
        let addr = std::ptr::from_ref(list) as usize;
        self.steps
            .iter()
            .find(|(a, _)| *a == addr)
            .map(|(_, flags)| flags.as_slice())
    }

    /// Whether step `i` of `list` is done by this.
    pub(super) fn takes(&self, list: &HostList, i: usize) -> bool {
        self.for_list(list)
            .is_some_and(|flags| flags.get(i).copied().unwrap_or(false))
    }

    fn copied(&self) -> impl Iterator<Item = Writer> {
        self.copied.iter().map(|(shadow, from, to)| Writer {
            shadow: Some(shadow.clone()),
            from: *from,
            to: *to,
            copy: true,
        })
    }

    /// The submission has run and landed: the list and its buffer are free.
    pub(super) fn landed(self) {
        // The host copies its steps held go; its commands stay until the
        // next use resets it.
        drop(std::mem::take(&mut *self.own.list.deferred()));
        POOL.lock().unwrap_or_else(|e| e.into_inner()).push(self.own);
    }
}

impl Host {
    /// With flights in the air: if what keeps `runs` from being prepared
    /// now is reads of title memory that can all be done on the card
    /// ([`stage`]), the list that does them. `None` if nothing is in the
    /// way or the old wait is due. Under the submission lock.
    pub(super) fn card_steps(&self, runs: &[&HostList], defer_slots: bool) -> Option<Taken> {
        if stage() == 0 || !relay_exact() {
            return None;
        }
        let (written, copies) = {
            let line = line();
            if line.blocking().is_empty() {
                return None;
            }
            (line.blocking().clone(), copies(&line))
        };
        blocked_by(&written, runs, false)?;
        let taken = if !copies.is_empty() && copied_read(&copies, runs) {
            Err("a copy done on the card is read through another host copy")
        } else {
            self.take_steps(&written, runs, defer_slots)
        };
        match taken {
            Ok(taken) => taken,
            Err(why) => {
                DONE[3].fetch_add(1, Ordering::Relaxed);
                #[cfg(feature = "diagnostics")]
                refused(why);
                let _ = why;
                None
            }
        }
    }

    fn take_steps(&self, written: &[(usize, usize)], runs: &[&HostList], defer_slots: bool) -> Result<Option<Taken>, &'static str> {
        let mut spent = crate::timeline::span("steps on the card: chosen");
        let mut fills: Vec<(usize, FillTo)> = Vec::new();
        let (mut does, steps, has_placed) = does_of(written, runs, Some(&mut fills));
        let mode = placed_wait();
        let mut placed_wait: Vec<(usize, usize)> = Vec::new();
        let mut why_wait: Option<&'static str> = None;
        if mode != PlacedWait::Off && has_placed {
            for list in runs {
                for step in &list.deferred().copies {
                    if let Step::Placed(p) = step
                        && matches!(p.waits(written), super::place::Waits::Yes)
                    {
                        if mode == PlacedWait::Refuse {
                            return Err(PLACED_SOURCE);
                        }
                        placed_wait.push((p.src, p.src + p.len));
                        placed_wait.push((p.dst, p.dst + p.len));
                        why_wait = Some(PLACED_SOURCE);
                    }
                }
            }
        }
        let by_source = has_placed && placed_reads() && read_behind_placed(&mut does, written) > 0;
        if mode != PlacedWait::Off && has_placed {
            let read = placed_read_ranges(&does, written);
            if !read.is_empty() {
                if mode == PlacedWait::Refuse {
                    return Err(PLACED_READER);
                }
                placed_wait.extend(read);
                why_wait.get_or_insert(PLACED_READER);
            }
        }
        let by_order = placed_order() || by_source;
        let mut by_order_helped = false;
        let chosen = plan(&does, stage(), by_order, &mut None, Some(&mut by_order_helped));
        match (&chosen, by_order) {
            (Err(BEHIND_PLACED), false) => crate::port_rt::count(crate::port_rt::REFUSED_OFF),
            (Ok(_), true) if by_order_helped => crate::port_rt::count(crate::port_rt::BY_ORDER),
            _ => {}
        }
        let chosen = chosen?;
        if chosen.is_empty() {
            return Ok(None);
        }
        if let Some(why) = why_wait {
            count_placed_wait(why);
        }
        spent.next("steps on the card: what holds their bytes");
        let mut writers = WriterIndex::new({
            let line = line();
            let mut all = writers(&line.line);
            all.extend(line.landing.iter().map(|w| Writer {
                shadow: w.shadow.clone(),
                ..*w
            }));
            all
        });
        let mut ops: Vec<Op> = Vec::with_capacity(chosen.len());
        // Deduplicated `Arc<Shadow>` table (typically 1-3 shadows per submission)
        // so thousands of CBV fills avoid redundant `Arc::clone`/`Arc::drop` atomics.
        let mut shadows: Vec<Arc<Shadow>> = Vec::with_capacity(4);
        let intern_ref = |shadows: &mut Vec<Arc<Shadow>>, s: &Arc<Shadow>| -> u32 {
            if let Some(pos) = shadows.iter().position(|existing| Arc::ptr_eq(existing, s)) {
                pos as u32
            } else {
                let idx = shadows.len() as u32;
                shadows.push(s.clone());
                idx
            }
        };
        let intern_owned = |shadows: &mut Vec<Arc<Shadow>>, s: Arc<Shadow>| -> u32 {
            if let Some(pos) = shadows.iter().position(|existing| Arc::ptr_eq(existing, &s)) {
                pos as u32
            } else {
                let idx = shadows.len() as u32;
                shadows.push(s);
                idx
            }
        };
        // The places read (host copy, address, bytes, level) indexed into
        // `read_at`: laid out once all are known ([`lay_out`]), coalescing
        // adjacent ranges into far fewer `CopyBufferRegion` commands.
        let mut places: HashMap<(usize, usize, usize, u32), usize> =
            HashMap::with_capacity_and_hasher(chosen.len(), Default::default());
        let mut read_at: Vec<Place> = Vec::with_capacity(chosen.len());
        let mut read_from: Vec<u32> = Vec::with_capacity(chosen.len());
        let mut room = MappedCache::default();
        let mut fill_cursor = 0usize;
        for &(i, level) in &chosen {
            let Some(((src, _), (dst, _))) = reads_writes(&does[i]) else {
                continue;
            };
            let (Does::Copy { len, .. } | Does::Fill { len, .. }) = does[i] else {
                continue;
            };
            if len == 0 {
                return Err("nothing to read");
            }
            let (from_idx, from_ptr) = if let Some(s) = writers.fast_holder(src, src + len) {
                let ptr = Arc::as_ptr(s) as usize;
                (intern_ref(&mut shadows, s), ptr)
            } else {
                let s = writers.holder(src, src + len)?;
                let ptr = Arc::as_ptr(&s) as usize;
                (intern_owned(&mut shadows, s), ptr)
            };
            let place = (from_ptr, src, len, level);
            let number = match places.get(&place) {
                Some(&number) => number,
                None => {
                    if !mapped(src, src + len, &mut room) {
                        return Err("not all of what it reads is mapped");
                    }
                    read_at.push(Place {
                        from: from_ptr,
                        src,
                        len,
                        level,
                        slot: false,
                        at: 0,
                    });
                    read_from.push(from_idx);
                    places.insert(place, read_at.len() - 1);
                    read_at.len() - 1
                }
            };
            let at = number as u64;
            let to = match does[i] {
                Does::Copy { .. } => {
                    let to = writers.holder(dst, dst + len)?;
                    if elsewhere_in(runs, Arc::as_ptr(&to) as usize, dst, dst + len) {
                        return Err("another host copy of what it writes is read");
                    }
                    if !mapped(dst, dst + len, &mut room) {
                        return Err("not all of what it writes is mapped");
                    }
                    // What the steps behind it read of it is in that host
                    // copy, or nowhere.
                    writers.push(Writer {
                        shadow: Some(to.clone()),
                        from: dst,
                        to: dst + len,
                        copy: true,
                    });
                    To::Copy(to, dst)
                }
                _ => {
                    // `fills` and `chosen` are both ordered by ascending `does` index `i`;
                    // fall back to binary search only if an earlier pass reordered `chosen`.
                    let found = if fill_cursor < fills.len() && fills[fill_cursor].0 <= i {
                        while fill_cursor < fills.len() && fills[fill_cursor].0 < i {
                            fill_cursor += 1;
                        }
                        if fill_cursor < fills.len() && fills[fill_cursor].0 == i {
                            let idx = fill_cursor;
                            fill_cursor += 1;
                            Some(idx)
                        } else {
                            None
                        }
                    } else {
                        fills.binary_search_by_key(&i, |&(idx, _)| idx).ok()
                    };
                    match found.map(|idx| &fills[idx].1) {
                        Some(&FillTo::Slot(heap, index)) => To::Slot(heap, index),
                        Some(FillTo::Slots(slots)) => To::Slots(slots.clone()),
                        Some(FillTo::Many(many)) => To::Slots(many.0.clone()),
                        Some(FillTo::Buffer(buffer)) => To::Buffer(buffer.clone()),
                        None => continue,
                    }
                }
            };
            ops.push(Op {
                from: (from_idx, src),
                len,
                at,
                level,
                to,
            });
        }
        for op in &ops {
            if matches!(op.to, To::Slot(..) | To::Slots(..)) {
                read_at[op.at as usize].slot = true;
            }
        }
        let (read_spans, end) = lay_out_bounded(&mut read_at, join_gap(), BETWEEN);
        READS.fetch_add(read_spans.len() as u64, Ordering::Relaxed);
        if end > BETWEEN {
            return Err("too much at once");
        }
        for op in &mut ops {
            op.at = read_at[op.at as usize].at;
        }
        spent.next("steps on the card: the list");
        let Some(own) = self.own_list_for(!defer_slots) else {
            return Err("no host list or buffer for it");
        };
        // First every refresh, then the writes: the bytes compared with are
        // the title's. (One step for each host copy, over all that is read of
        // it: a flush brings a copy up to date from the first range asked for
        // to the last, whatever the steps.)
        let mut src_spans: Vec<(usize, usize)> = vec![(usize::MAX, 0); shadows.len()];
        let mut extra_spans: ByCopy<(Arc<Shadow>, usize, usize)> = ByCopy::default();
        for op in &ops {
            let s = &mut src_spans[op.from.0 as usize];
            s.0 = s.0.min(op.from.1);
            s.1 = s.1.max(op.from.1 + op.len);
            if let To::Copy(to, dst) = &op.to {
                if let Some(pos) = shadows.iter().position(|existing| Arc::ptr_eq(existing, to)) {
                    let s = &mut src_spans[pos];
                    s.0 = s.0.min(*dst);
                    s.1 = s.1.max(*dst + op.len);
                } else {
                    let span = extra_spans
                        .entry(Arc::as_ptr(to) as usize)
                        .or_insert_with(|| (to.clone(), *dst, *dst + op.len));
                    (span.1, span.2) = (span.1.min(*dst), span.2.max(*dst + op.len));
                }
            }
        }
        for (shadow, (from, to)) in shadows.iter().zip(src_spans) {
            if from < to {
                shadow.refresh(&own.list, from as u64, (to - from) as u64);
            }
        }
        for (shadow, from, to) in extra_spans.into_values() {
            shadow.refresh(&own.list, from as u64, (to - from) as u64);
        }
        let mut copied = Vec::new();
        for op in &ops {
            if let To::Copy(to, dst) = &op.to {
                to.gpu_writes(&own.list, *dst as u64, op.len as u64);
                copied.push((to.clone(), *dst, *dst + op.len));
            }
        }
        #[cfg(feature = "diagnostics")]
        own.list.note_op(|| format!("{} copies of title memory done on the card, {end} bytes (VICTORY_CARD_STEPS)", ops.len()));
        let levels = ops.iter().map(|op| op.level).max().unwrap_or(0);
        let deferred_record = if defer_slots {
            let mut buffers: Vec<ID3D12Resource> = shadows.iter().map(|s| s.buffer.clone()).collect();
            let mut intern_buf = |res: &ID3D12Resource| -> u32 {
                let raw = res.as_raw();
                if let Some(pos) = buffers.iter().position(|existing| existing.as_raw() == raw) {
                    pos as u32
                } else {
                    let idx = buffers.len() as u32;
                    buffers.push(res.clone());
                    idx
                }
            };
            let mut plan_levels = Vec::with_capacity(levels as usize + 1);
            for level in 0..=levels {
                let reads: Vec<(u32, u64, u64, u64)> = read_spans
                    .iter()
                    .filter(|s| s.level == level)
                    .map(|s| {
                        let buf_idx = read_from[s.first];
                        let from = &shadows[buf_idx as usize];
                        (buf_idx, from.offset(s.src as u64), s.at, s.len as u64)
                    })
                    .collect();
                let mut writes = Vec::new();
                for op in ops.iter().filter(|op| op.level == level) {
                    let len = op.len as u64;
                    match &op.to {
                        To::Copy(to, dst) => {
                            let idx = intern_buf(&to.buffer);
                            writes.push((idx, to.offset(*dst as u64), op.at, len));
                        }
                        To::Buffer(buffer) => {
                            let idx = intern_buf(buffer);
                            writes.push((idx, 0, op.at, len));
                        }
                        To::Slot(..) | To::Slots(..) => {}
                    }
                }
                plan_levels.push(RecordLevel { reads, writes });
            }
            Some(RecordPlan {
                between: own.between.clone(),
                buffers,
                levels: plan_levels,
            })
        } else {
            let mut later_uav: Vec<&ID3D12Resource> = Vec::new();
            if levels > 0 {
                for s in read_spans.iter().filter(|s| s.level > 0) {
                    later_uav.push(&shadows[read_from[s.first] as usize].buffer);
                }
                for op in ops.iter().filter(|op| op.level > 0) {
                    match &op.to {
                        To::Copy(to, _) => later_uav.push(&to.buffer),
                        To::Buffer(buffer) => later_uav.push(buffer),
                        To::Slot(..) | To::Slots(..) => {}
                    }
                }
            }
            for level in 0..=levels {
                let reads: Vec<(&ID3D12Resource, u64, u64, u64)> = read_spans
                    .iter()
                    .filter(|s| s.level == level)
                    .map(|s| {
                        let from = &shadows[read_from[s.first] as usize];
                        (&from.buffer, from.offset(s.src as u64), s.at, s.len as u64)
                    })
                    .collect();
                let mut writes = Vec::new();
                for op in ops.iter().filter(|op| op.level == level) {
                    let len = op.len as u64;
                    match &op.to {
                        To::Copy(to, dst) => writes.push((&to.buffer, to.offset(*dst as u64), op.at, len)),
                        To::Buffer(buffer) => writes.push((buffer, 0, op.at, len)),
                        To::Slot(..) | To::Slots(..) => {}
                    }
                }
                record(
                    (level == 0).then_some(later_uav.as_slice()),
                    &own.list.list,
                    &own.between,
                    &reads,
                    &writes,
                );
            }
            own.list.close();
            None
        };
        // SAFETY: a live buffer.
        let gpu = unsafe { own.between.GetGPUVirtualAddress() };
        spent.next("steps on the card: the slots");
        // (11,000 slots a frame in a street, two descriptors each: on
        // several threads, a slot always on the same one, in the steps'
        // order; each worker locks `SHADER_HEAPS` once for its batch.)
        let slots = if defer_slots {
            let mut deferred: Vec<(usize, u32, u64, u32)> = Vec::new();
            for op in &ops {
                match &op.to {
                    To::Slot(heap, index) => deferred.push((*heap, *index, gpu + op.at, op.len as u32)),
                    To::Slots(list) => {
                        for &(heap, index) in list {
                            deferred.push((heap, index, gpu + op.at, op.len as u32));
                        }
                    }
                    _ => {}
                }
            }
            (!deferred.is_empty()).then(|| Slots {
                ops: deferred,
                between: own.between.clone(),
            })
        } else {
            let total_slots: usize = ops
                .iter()
                .map(|op| match &op.to {
                    To::Slot(..) => 1,
                    To::Slots(list) => list.len(),
                    _ => 0,
                })
                .sum();
            if total_slots < 256 {
                let mut direct: Vec<(usize, u32, u64, u32)> = Vec::with_capacity(total_slots);
                for op in &ops {
                    match &op.to {
                        To::Slot(heap, index) => direct.push((*heap, *index, gpu + op.at, op.len as u32)),
                        To::Slots(list) => {
                            for &(heap, index) in list {
                                direct.push((heap, index, gpu + op.at, op.len as u32));
                            }
                        }
                        _ => {}
                    }
                }
                crate::descriptor::constant_slots(&own.between, direct);
            } else {
                let mut buckets: [Vec<(usize, u32, u64, u32)>; 8] = Default::default();
                for op in &ops {
                    match &op.to {
                        To::Slot(heap, index) => {
                            buckets[(*index as usize / 4) & 7].push((*heap, *index, gpu + op.at, op.len as u32));
                        }
                        To::Slots(list) => {
                            for &(heap, index) in list {
                                buckets[(index as usize / 4) & 7].push((heap, index, gpu + op.at, op.len as u32));
                            }
                        }
                        _ => {}
                    }
                }
                crate::land::each_under(8, &|part| {
                    if !buckets[part].is_empty() {
                        // (A heap that is gone: nothing can read the slot.)
                        crate::descriptor::constant_slots(&own.between, buckets[part].iter().copied());
                    }
                });
            }
            None
        };
        let copies = ops.iter().filter(|op| matches!(op.to, To::Copy(..))).count();
        DONE[0].fetch_add((ops.len() - copies) as u64, Ordering::Relaxed);
        DONE[1].fetch_add(copies as u64, Ordering::Relaxed);
        DONE[2].fetch_add(ops.iter().map(|op| op.len as u64).sum(), Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        noted(&ops, &shadows);
        let mut taken_steps: Vec<(usize, Vec<bool>)> = Vec::new();
        let mut last_list: Option<usize> = None;
        for &(i, _) in &chosen {
            let (addr, idx) = steps[i];
            let slot = match last_list {
                Some(k) if taken_steps[k].0 == addr => k,
                _ => match taken_steps.iter().position(|(a, _)| *a == addr) {
                    Some(k) => k,
                    None => {
                        taken_steps.push((addr, Vec::new()));
                        taken_steps.len() - 1
                    }
                },
            };
            last_list = Some(slot);
            let flags = &mut taken_steps[slot].1;
            if flags.len() <= idx {
                flags.resize(idx + 1, false);
            }
            flags[idx] = true;
        }
        spent.end();
        Ok(Some(Taken {
            own,
            steps: taken_steps,
            copied,
            slots,
            record: deferred_record,
            placed_wait,
        }))
    }

    /// A list of ours and its between-buffer; resets the D3D12 command list
    /// only when `need_open` is true and the pooled list is closed.
    fn own_list_for(&self, need_open: bool) -> Option<Own> {
        let pooled = POOL.lock().unwrap_or_else(|e| e.into_inner()).pop();
        if let Some(mut own) = pooled {
            if need_open {
                if !own.fresh_open {
                    own.list.reset();
                }
                // Caller records and closes `own.list`, so the next `need_open`
                // caller after landing must reset it.
                own.fresh_open = false;
            }
            return Some(own);
        }
        let between = self.uav_buffer(BETWEEN)?;
        name(&between, || "copies of title memory on the card".into());
        let list = self.new_list().ok()?;
        Some(Own {
            list,
            between,
            fresh_open: !need_open,
        })
    }

    /// A list of ours open for recording, and its buffer (used by tests).
    #[cfg(test)]
    fn own_list(&self) -> Option<Own> {
        self.own_list_for(true)
    }
}

/// Diagnostics: the copies and fills done on the card since the last
/// frame-rate line, by bytes, host copy read and host copy written (start
/// and length; zeros for a fill): how many, and the last title addresses.
#[cfg(feature = "diagnostics")]
type Noted = std::collections::HashMap<(usize, (u64, u64), (u64, u64)), (u64, usize, usize)>;
#[cfg(feature = "diagnostics")]
static NOTED: Mutex<Option<Noted>> = Mutex::new(None);

#[cfg(feature = "diagnostics")]
fn noted(ops: &[Op], shadows: &[Arc<Shadow>]) {
    let mut noted = NOTED.lock().unwrap_or_else(|e| e.into_inner());
    let noted = noted.get_or_insert_with(Default::default);
    for op in ops {
        let (to, dst) = match &op.to {
            To::Copy(to, dst) => (to.span(), *dst),
            To::Slot(..) | To::Slots(..) | To::Buffer(_) => ((0, 0), 0),
        };
        let e = noted.entry((op.len, shadows[op.from.0 as usize].span(), to)).or_default();
        *e = (e.0 + 1, op.from.1, dst);
    }
}

/// For the frame-rate line.
pub(super) fn log(frames: f64) {
    if stage() == 0 {
        return;
    }
    let waits = std::mem::take(&mut *PLACED_WAITS.lock().unwrap_or_else(|e| e.into_inner()));
    let waited_ms = PLACED_WAITED_US.swap(0, Ordering::Relaxed) as f64 / 1000.0 / frames;
    if !waits.is_empty() || waited_ms > 0.0 {
        let all: Vec<String> = waits
            .iter()
            .map(|(why, n)| format!("{:.2} {why}", f64::from(*n) / frames))
            .collect();
        tracing::info!(
            "submissions whose steps the card took that waited only for the flights of a copy at its place, per frame \
             (VICTORY_PLACED_WAIT={:?}): {}; {waited_ms:.2} ms waited",
            placed_wait(),
            if all.is_empty() { "none".to_owned() } else { all.join("; ") }
        );
    }
    let d: Vec<f64> = DONE.iter().map(|d| d.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    let reads = READS.swap(0, Ordering::Relaxed) as f64 / frames;
    tracing::info!(
        "steps done on the card instead of waiting for flights, per frame (VICTORY_CARD_STEPS={}, JOIN={}): {:.2} fills, {:.2} buffer \
         copies ({reads:.1} coalesced reads), {:.1} KB; {:.2} submissions refused and waited",
        stage(),
        join_gap(),
        d[0],
        d[1],
        d[2] / 1024.0,
        d[3],
    );
    #[cfg(feature = "diagnostics")]
    {
        let noted = NOTED.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default();
        let mut noted: Vec<_> = noted.into_iter().collect();
        noted.sort_unstable_by_key(|(_, e)| std::cmp::Reverse(e.0));
        for ((len, from, to), (n, src, dst)) in noted.into_iter().take(5) {
            let n = n as f64 / frames;
            if to.1 == 0 {
                tracing::info!("done on the card, per frame: {n:.2} fills of {len:#x} bytes from the host copy of {:#x}+{:#x} (last {src:#x})", from.0, from.1);
            } else {
                tracing::info!(
                    "done on the card, per frame: {n:.2} copies of {len:#x} bytes from the host copy of {:#x}+{:#x} (last {src:#x}) \
                     to that of {:#x}+{:#x} (last {dst:#x})",
                    from.0,
                    from.1,
                    to.0,
                    to.1
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn copy(dst: usize, src: usize, len: usize, asked: bool) -> Does {
        Does::Copy { dst, src, len, asked }
    }

    fn fill(src: usize, len: usize, asked: bool) -> Does {
        Does::Fill { src, len, asked, to: true }
    }

    fn stuck(src: usize, len: usize) -> Does {
        Does::Fill { src, len, asked: false, to: false }
    }

    /// What is done on the card, as (place, level), in stage 2.
    fn planned(does: &[Does]) -> Vec<(usize, u32)> {
        plan(does, 2, true, &mut None, None).unwrap()
    }

    /// Only what is asked for is taken, all of it, and a step that stands
    /// in none of their ways stays where it is.
    #[test]
    fn steps_apart_from_one_another_are_taken() {
        let does = [
            copy(1000, 5000, 100, false),
            fill(2000, 64, true),
            Does::Refresh { shadow: 1, from: 0, to: 9000 },
            copy(3000, 6000, 100, true),
            fill(1000, 64, false),
            Does::Read { from: 3100, to: 4000, asked: false },
            stuck(3100, 5),
        ];
        assert_eq!(planned(&does), [(1, 0), (3, 0)]);
        // Two fills of the same bytes.
        assert_eq!(plan(&[fill(0, 64, true), fill(32, 64, true)], 1, true, &mut None, None), Ok(vec![(0, 0), (1, 0)]));
        assert_eq!(plan(&[fill(0, 64, false)], 1, true, &mut None, None), Ok(vec![]));
        // Ends that touch are apart.
        let does = [
            copy(1000, 5000, 100, true),
            copy(900, 9000, 100, false),
            copy(1100, 9000, 5, false),
            copy(4900, 9000, 100, false),
        ];
        assert_eq!(planned(&does), [(0, 0)]);
    }

    /// What depends on a taken step, or it on it, is taken too, on the level
    /// the order of the steps asks for.
    #[test]
    fn steps_that_depend_on_one_another_are_taken_in_order() {
        let taken = copy(1000, 5000, 100, true);
        // Reads what it writes, behind and ahead of it.
        assert_eq!(planned(&[taken, fill(1099, 64, false)]), [(0, 0), (1, 1)]);
        assert_eq!(planned(&[fill(1099, 64, false), taken]), [(0, 0), (1, 1)]);
        assert_eq!(planned(&[taken, copy(7000, 1050, 10, false)]), [(0, 0), (1, 1)]);
        // Writes what it reads, and what it writes.
        assert_eq!(planned(&[copy(5099, 9000, 1, false), taken]), [(0, 0), (1, 1)]);
        assert_eq!(planned(&[taken, copy(5099, 9000, 1, false)]), [(0, 0), (1, 1)]);
        assert_eq!(planned(&[taken, copy(999, 9000, 2, false)]), [(0, 0), (1, 1)]);
        // The same list twice.
        assert_eq!(planned(&[taken, taken]), [(0, 0), (1, 1)]);
        // A chain, with steps apart from it in between, and two fills of one
        // copy on one level.
        let does = [
            copy(8000, 7000, 50, false),
            taken,
            copy(2000, 1010, 20, false),
            fill(90_000, 10, false),
            fill(2000, 20, false),
            fill(2010, 20, true),
            copy(1000, 2005, 5, false),
            fill(1000, 100, false),
        ];
        assert_eq!(planned(&does), [(1, 0), (2, 1), (4, 2), (5, 2), (6, 2), (7, 3)]);
        // A fill is in nobody's way.
        assert_eq!(planned(&[taken, fill(5000, 100, false)]), [(0, 0)]);
        // A copy ahead that a taken one only shares its source with.
        assert_eq!(planned(&[copy(7000, 5000, 10, false), taken]), [(1, 0)]);
    }

    /// A copy at its place in a list is in the way of what reads or writes its
    /// bytes behind it, not of what did ahead of it.
    #[test]
    fn copies_at_their_place_stand_in_the_way_of_what_is_behind_them() {
        let placed = Does::Placed { dst: 2000, src: 3000, len: 64 };
        let behind = |does: &[Does]| {
            let mut found = None;
            let mut helped = false;
            let refused = plan(does, 2, true, &mut found, Some(&mut helped));
            assert!(refused.is_ok() || found.is_some() && refused == Err(BEHIND_PLACED));
            let without = plan(does, 2, false, &mut None, None);
            assert_eq!(without.is_err(), does.len() > 1 && !matches!(does, [_, Does::Fill { src: 5000, .. }]));
            assert_eq!(refused.is_ok() && helped, refused.is_ok() && without == Err(BEHIND_PLACED));
            found
        };
        assert_eq!(behind(&[fill(2032, 64, true), placed]), None);
        assert_eq!(behind(&[placed, fill(2032, 64, true)]), Some((0, 1)));
        assert_eq!(behind(&[placed, fill(5000, 64, true)]), None);
        assert_eq!(behind(&[fill(2000, 8, true), placed, fill(2000, 8, true)]), Some((1, 2)));
        // One that writes what it copies from, and one that writes over it.
        assert_eq!(behind(&[copy(3000, 5000, 8, true), placed]), None);
        assert_eq!(behind(&[placed, copy(3000, 5000, 8, true)]), Some((0, 1)));
        assert_eq!(behind(&[copy(2060, 5000, 8, true), placed]), None);
        assert_eq!(behind(&[placed, copy(2060, 5000, 8, true)]), Some((0, 1)));
    }

    /// Whatever the steps, done level by level (in a level every read
    /// before every write) they read and leave what they read and leave one
    /// after the other, the CPU's steps ahead of all of them.
    #[test]
    fn levels_do_what_the_order_does() {
        let mut seed = 12345u32;
        let mut random = move |n: u32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (seed >> 16) % n
        };
        let (mut done, mut refused) = (0, 0);
        for _ in 0..4000 {
            let does: Vec<Does> = (0..2 + random(9))
                .map(|_| {
                    let (at, other, len) = (random(60) as usize, random(60) as usize, 1 + random(8) as usize);
                    let asked = random(4) == 0;
                    match random(8) {
                        0..4 => copy(at, other, len, asked),
                        4..6 => fill(at, len, asked),
                        6 => stuck(at, len),
                        _ => Does::Read { from: at, to: at + len, asked: false },
                    }
                })
                .collect();
            let Ok(chosen) = plan(&does, 2, true, &mut None, None) else {
                refused += 1;
                continue;
            };
            done += 1;
            let start: Vec<u32> = (0..80).collect();
            // One after the other: what each reads, and what is left.
            let mut memory = start.clone();
            let mut wanted = Vec::new();
            for d in &does {
                let (from, to) = match *d {
                    Does::Read { from, to, .. } => (from, to),
                    _ => reads_writes(d).unwrap().0,
                };
                wanted.push(memory[from..to].to_vec());
                if let Does::Copy { dst, src, len, .. } = *d {
                    memory.copy_within(src..src + len, dst);
                }
            }
            // The CPU's, then the card's.
            let mut cpu = start.clone();
            let taken = |i: usize| chosen.iter().any(|c| c.0 == i);
            for (i, d) in does.iter().enumerate().filter(|&(i, _)| !taken(i)) {
                let (from, to) = match *d {
                    Does::Read { from, to, .. } => (from, to),
                    _ => reads_writes(d).unwrap().0,
                };
                assert_eq!(cpu[from..to], wanted[i][..], "step {i} of {does:?}");
                if let Does::Copy { dst, src, len, .. } = *d {
                    cpu.copy_within(src..src + len, dst);
                }
            }
            let mut card = cpu.clone();
            for level in 0..=chosen.iter().map(|c| c.1).max().unwrap_or(0) {
                let of: Vec<usize> = chosen.iter().filter(|c| c.1 == level).map(|c| c.0).collect();
                let before = card.clone();
                for i in of {
                    let ((from, to), (dst, _)) = reads_writes(&does[i]).unwrap();
                    assert_eq!(before[from..to], wanted[i][..], "step {i} of {does:?}: {chosen:?}");
                    if matches!(does[i], Does::Copy { .. }) {
                        card[dst..dst + to - from].copy_from_slice(&before[from..to]);
                    }
                }
            }
            assert_eq!(card, memory, "{does:?}: {chosen:?}");
        }
        assert!(done > 500 && refused > 100, "{done} {refused}");
    }

    /// What cannot be done on the card refuses the lot, where it stands in
    /// the way.
    #[test]
    fn steps_in_the_way_are_refused() {
        let taken = copy(1000, 5000, 100, true);
        assert!(plan(&[taken, Does::Run], 2, true, &mut None, None).is_err());
        // A texture that itself waits for flights; a fill that cannot be
        // taken but waits.
        assert!(plan(&[taken, Does::Read { from: 1, to: 2, asked: true }], 2, true, &mut None, None).is_err());
        assert!(plan(&[Does::Fill { src: 1, len: 1, asked: true, to: false }], 2, true, &mut None, None).is_err());
        // Reads on the CPU of what it writes: behind it, not ahead of it.
        for read in [Does::Read { from: 900, to: 1001, asked: false }, stuck(1050, 3)] {
            assert!(plan(&[taken, read], 2, true, &mut None, None).is_err(), "{read:?} behind");
            assert_eq!(planned(&[read, taken]), [(1, 0)], "{read:?} ahead");
        }
        // Also of what is taken along.
        assert!(plan(&[taken, copy(3000, 1000, 10, false), stuck(3005, 1)], 2, true, &mut None, None).is_err());
        // Into itself, and copies without stage 2.
        assert!(plan(&[copy(1000, 1050, 100, true)], 2, true, &mut None, None).is_err());
        assert!(plan(&[taken], 1, true, &mut None, None).is_err());
        assert!(plan(&[fill(1000, 4, true), copy(1000, 5000, 100, false)], 1, true, &mut None, None).is_err());
    }

    #[test]
    fn a_refresh_of_another_host_copy_is_seen() {
        let does = [Does::Refresh { shadow: 7, from: 100, to: 200 }];
        assert!(!elsewhere(&does, 7, 100, 200));
        assert!(elsewhere(&does, 8, 199, 300));
        assert!(!elsewhere(&does, 8, 200, 300));
    }

    /// A value written behind a flight, or a read-back, is in no host copy
    /// before it lands.
    #[test]
    fn what_no_host_copy_holds_is_refused() {
        let writers = [Writer { shadow: None, from: 100, to: 108, copy: false }];
        assert!(holder(&writers, 104, 120).is_err());
        let mut idx = WriterIndex::new(vec![
            Writer { shadow: None, from: 500, to: 520, copy: false },
            Writer { shadow: None, from: 100, to: 108, copy: false },
        ]);
        assert!(idx.holder(104, 120).is_err());
        assert!(idx.holder(510, 515).is_err());
        idx.push(Writer { shadow: None, from: 250, to: 260, copy: false });
        assert!(idx.holder(255, 258).is_err());
    }

    /// Reads are all before writes, between two buffers and within one, and
    /// the buffers are usable in the lists that follow in the same call.
    #[test]
    fn the_card_copies_what_is_recorded() {
        let Some(host) = host() else {
            return; // no host GPU
        };
        let (a, a_data) = host.shared_buffer(1 << 16).unwrap();
        let (b, b_data) = host.shared_buffer(1 << 16).unwrap();
        // SAFETY: mappings of 64 KiB.
        let (a_bytes, b_bytes) =
            unsafe { (std::slice::from_raw_parts_mut(a_data, 1 << 16), std::slice::from_raw_parts_mut(b_data, 1 << 16)) };
        for (i, (x, y)) in a_bytes.iter_mut().zip(b_bytes.iter_mut()).enumerate() {
            (*x, *y) = (i as u8 ^ (i >> 8) as u8, 0xee);
        }
        let was = a_bytes.to_vec();
        let own = host.own_list().unwrap();
        // Within `a` (there and back), from `a` to `b`, and a read alone.
        record(
            Some(&[&b]),
            &own.list.list,
            &own.between,
            &[(&a, 33, 0, 100), (&a, 2000, 256, 100), (&a, 5001, 512, 7), (&a, 9, 1024, 4)],
            &[(&a, 2000, 0, 100), (&a, 33, 256, 100), (&b, 77, 512, 7)],
        );
        // A level behind it, of what it wrote.
        record(None, &own.list.list, &own.between, &[(&b, 77, 2048, 7)], &[(&b, 1077, 2048, 7)]);
        own.list.close();
        // A list behind it that uses the buffers in other ways.
        let next = host.new_list().unwrap();
        let (out, out_data) = host.shared_buffer(1 << 16).unwrap();
        // SAFETY: an open list; live buffers.
        unsafe {
            next.list.CopyBufferRegion(&out, 0, &own.between, 1024, 4);
            next.list.CopyBufferRegion(&b, 4096, &a, 33, 100);
        }
        next.close();
        host.execute(&[&own.list, &next]);
        // With the debug layer (`VICTORY_D3D12_DEBUG=1`, diagnostics).
        assert_eq!(host.log_messages(), None);
        assert_eq!(a_bytes[2000..2100], was[33..133]);
        assert_eq!(a_bytes[33..133], was[2000..2100]);
        assert_eq!(b_bytes[77..84], was[5001..5008]);
        assert_eq!(b_bytes[1077..1084], was[5001..5008]);
        assert_eq!(b_bytes[4096..4196], was[2000..2100]);
        // SAFETY: a mapping of 64 KiB.
        assert_eq!(unsafe { std::slice::from_raw_parts(out_data, 4) }, &was[9..13]);
        assert!(b_bytes[..77].iter().all(|&x| x == 0xee));
        a_bytes[2000..2100].copy_from_slice(&was[2000..2100]);
        a_bytes[33..133].copy_from_slice(&was[33..133]);
        assert_eq!(a_bytes, &was[..]);
        // As the landing does: its next use records anew.
        POOL.lock().unwrap().push(own);
        let own = host.own_list().unwrap();
        own.list.close();
    }

    /// The whole way, in a process of its own with the relay on:
    /// `VICTORY_RELAY=2 VICTORY_CARD_STEPS=2 cargo test -p victory-gpu --lib
    /// card_steps -- --ignored --test-threads=1`. A flight's list writes
    /// part of what the next submission's copy reads, the title wrote the
    /// rest; the copy is done on the card behind the flight, and a second
    /// one reads what the first wrote. Title memory ends as on the CPU.
    #[test]
    #[ignore = "wants VICTORY_RELAY=2 VICTORY_CARD_STEPS=2 and a process of its own"]
    fn a_copy_behind_a_flight_reads_what_the_flight_wrote() {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
        const LEN: usize = 4 << 20;
        // Without it (`TEST_UNWATCHED=1`) the title's bytes cannot be put in
        // under a flight's writes: the flights that declared them are waited
        // for.
        let write_watch = if std::env::var_os("TEST_UNWATCHED").is_some() { 0 } else { 0x20_0000 };
        let Some(host) = host() else {
            return;
        };
        assert!(relay_exact() && stage() == 2, "set VICTORY_RELAY=2 VICTORY_CARD_STEPS=2");
        // Two title buffers: in the first a copy within it, from it into the
        // second, and back.
        let (title, start) = {
            // SAFETY: memory of our own, never freed.
            let base = unsafe { VirtualAlloc(std::ptr::null(), LEN, MEM_RESERVE | MEM_COMMIT | write_watch, PAGE_READWRITE) }.cast::<u8>();
            assert!(!base.is_null());
            // SAFETY: `LEN` bytes just committed.
            (unsafe { std::slice::from_raw_parts_mut(base, LEN) }, base as usize)
        };
        const HALF: usize = LEN / 2;
        crate::shadow::register(0x1111, start as u64, HALF as u64);
        crate::shadow::register(0x2222, (start + HALF) as u64, HALF as u64);
        let first = crate::shadow::find(start as u64, 64).unwrap();
        let (slow_from, slow_to) = (host.uav_buffer(64 << 20).unwrap(), host.uav_buffer(64 << 20).unwrap());
        let before = DONE[1].load(Ordering::Relaxed);
        let mut lists = Vec::new();
        for round in 0..8usize {
            // The title writes; then a "shader" of a flight writes 300 bytes
            // of what the copy reads, behind some work.
            let seed = |i: usize| (i * 7 + round * 13 + i / 251) as u8;
            for (i, b) in title[4000..6000].iter_mut().enumerate() {
                *b = seed(i);
            }
            let (upload, data) = host.upload_buffer(4096).unwrap();
            for i in 0..300 {
                // SAFETY: inside the mapping.
                unsafe { data.add(i).write(0x80 | (round * 31 + i) as u8) };
            }
            let a = host.new_list().unwrap();
            first.refresh(&a, start as u64, HALF as u64);
            first.gpu_writes(&a, start as u64, HALF as u64);
            // SAFETY: an open list; live buffers.
            unsafe {
                for _ in 0..24 {
                    a.list.CopyBufferRegion(&slow_to, 0, &slow_from, 0, 64 << 20);
                }
                a.list.CopyBufferRegion(&first.buffer, 4500, &upload, 0, 300);
                a.list
                    .ResourceBarrier(&[transition(&first.buffer, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COMMON)]);
            }
            a.close();
            host.execute_own(&a);
            // With the flight in the air, beside what it writes.
            for (i, b) in title[5300..5400].iter_mut().enumerate() {
                *b = seed(1300 + i) ^ 0x5c;
            }
            // Thousands of runs of bytes of its own.
            for b in title[1_700_000..1_708_000].iter_mut().step_by(2) {
                *b = 1 + round as u8;
            }
            // Into the second buffer, and within the first.
            let b = host.new_list().unwrap();
            b.defer_copy((start + HALF + 100) as *mut u8, (start + 4001) as *const u8, 1500);
            b.defer_copy((start + 900_001) as *mut u8, (start + 4400) as *const u8, 777);
            b.defer_copy((start + HALF + 10_000) as *mut u8, (start + 1_700_000) as *const u8, 8000);
            // What depends on them: a copy of the first copy, upload memory
            // filled from that, and the first one's bytes copied over.
            b.defer_copy((start + 1_500_000) as *mut u8, (start + HALF + 600) as *const u8, 700);
            let (staging, staged) = b.upload(host, 4096).unwrap();
            b.defer_fill_buffer(&staging, staged, (start + 1_500_100) as *const u8, 500);
            b.defer_copy((start + HALF + 300) as *mut u8, (start + 8000) as *const u8, 64);
            b.close();
            host.execute_own(&b);
            // What the first wrote, read by the next submission.
            let c = host.new_list().unwrap();
            c.defer_copy((start + 1_200_000) as *mut u8, (start + HALF + 100) as *const u8, 1500);
            c.close();
            let number = host.execute_own(&c);
            settle_now(WHY_SYNC);
            assert!(FINISHED.load(Ordering::Acquire) >= number);
            let wanted: Vec<u8> = (0..2000)
                .map(|i| match i {
                    500..800 => 0x80 | (round * 31 + i - 500) as u8,
                    1300..1400 => seed(i) ^ 0x5c,
                    _ => seed(i),
                })
                .collect();
            assert!(title[4000..6000] == wanted[..], "what the flight wrote, round {round}");
            // (The copy over the first one's bytes came last.)
            let mut over = wanted[1..1501].to_vec();
            over[200..264].fill(0);
            assert!(title[HALF + 100..HALF + 1600] == over[..], "the copy to the other buffer, round {round}");
            assert!(title[1_500_000..1_500_700] == wanted[501..1201], "the copy behind a copy, round {round}");
            // SAFETY: the mapping, which the flight wrote and has landed.
            let staged = unsafe { std::slice::from_raw_parts(staged, 500) };
            assert!(staged == &wanted[601..1101], "the fill behind it, round {round}");
            assert!(title[900_001..900_778] == wanted[400..1177], "the copy within the buffer, round {round}");
            assert!(title[1_200_000..1_201_500] == over[..], "the copy of the copy, round {round}");
            assert!(title[HALF..HALF + 100].iter().all(|&x| x == 0));
            assert!(title[HALF + 1600..HALF + 10_000].iter().all(|&x| x == 0));
            assert!(title[HALF + 18_000..].iter().all(|&x| x == 0));
            let runs = &title[HALF + 10_000..HALF + 18_000];
            assert!(runs.chunks(2).all(|b| b == [1 + round as u8, 0]), "the runs, round {round}");
            a.keep(&upload);
            lists.extend([a, b, c]);
        }
        assert_eq!(host.log_messages(), None);
        let done = DONE[1].load(Ordering::Relaxed) - before;
        eprintln!("{done} of 48 copies were done on the card, {} submissions waited", DONE[3].load(Ordering::Relaxed));
        eprintln!("settles for title memory under shader writes: {}", LATE_STATS[WHY_STALE].load(Ordering::Relaxed));
        assert!(done >= 20, "only {done} copies were done on the card");
    }

    #[test]
    fn fill_to_add_slot_promotes_and_dedups() {
        let mut target = FillTo::Slot(0x1000, 10);
        assert!(target.add_slot((0x1000, 10)));
        assert!(matches!(target, FillTo::Slot(0x1000, 10)));
        assert!(target.add_slot((0x1000, 11)));
        assert!(target.add_slot((0x1000, 11)));
        assert!(target.add_slot((0x2000, 3)));
        match target {
            FillTo::Slots(slots) => assert_eq!(slots, vec![(0x1000, 10), (0x1000, 11), (0x2000, 3)]),
            _ => panic!("expected FillTo::Slots"),
        }
        // Promoting past 16 unique slots switches to O(1) HashSet-backed `FillTo::Many`
        // while preserving exact insertion order and deduplicating both early and late slots.
        let mut many = FillTo::Slot(0x1000, 0);
        for i in 1..25u32 {
            assert!(many.add_slot((0x1000, i)));
        }
        assert!(many.add_slot((0x1000, 0)));
        assert!(many.add_slot((0x1000, 15)));
        assert!(many.add_slot((0x1000, 24)));
        match many {
            FillTo::Many(ref inner) => {
                let expected: Vec<(usize, u32)> = (0..25u32).map(|i| (0x1000, i)).collect();
                assert_eq!(inner.0, expected);
                assert_eq!(inner.1.len(), 25);
            }
            _ => panic!("expected FillTo::Many past 16 slots"),
        }
    }

    #[test]
    fn phase_grouped_lay_out_coalesces_unaligned_cbv_rings_with_256_alignment() {
        // Simulate 40 Xbox CBV fills packed every 64 bytes (4 distinct mod-256 phases:
        // 0x00, 0x40, 0x80, 0xc0). Previously only phase 0x00 coalesced (31 separate spans);
        // phase grouping collapses all 40 fills into exactly 4 spans while keeping every
        // CBV `at` strictly 256-byte aligned and mapping every byte identically.
        let mut places: Vec<Place> = (0..40)
            .map(|i| Place {
                from: 1,
                src: 0x1000 + i * 64,
                len: 48,
                level: 0,
                slot: true,
                at: 0,
            })
            .collect();
        let spans = lay_out(&mut places, 4096);
        assert_eq!(spans.len(), 4, "expected 1 coalesced span per mod-256 phase");
        for p in &places {
            assert!(p.at.is_multiple_of(256), "CBV offset {} must be 256-aligned", p.at);
            let covered = spans.iter().any(|s| {
                p.src >= s.src
                    && p.src + p.len <= s.src + s.len
                    && p.at == s.at + (p.src - s.src) as u64
            });
            assert!(covered, "place {p:?} not covered by spans {spans:?}");
        }
        // Verify bounded fallback steps down gap when coalesced layout exceeds `limit`.
        let mut wide: Vec<Place> = (0..16)
            .map(|i| Place {
                from: 1,
                src: 0x1000 + i * 2048 + (i % 4) * 64,
                len: 64,
                level: 0,
                slot: true,
                at: 0,
            })
            .collect();
        let (bounded_spans, bounded_end) = lay_out_bounded(&mut wide, 4096, 4096);
        assert!(bounded_end <= 4096, "bounded end {bounded_end} exceeded 4096");
        assert!(bounded_spans.len() >= 16);
        assert!(wide.iter().all(|p| p.at.is_multiple_of(256)));
    }
}

#[cfg(test)]
mod placed_wait_tests {
    use super::*;

    #[test]
    fn parse_placed_wait_modes() {
        assert_eq!(parse_placed_wait(None), PlacedWait::Narrow);
        assert_eq!(parse_placed_wait(Some("narrow")), PlacedWait::Narrow);
        assert_eq!(parse_placed_wait(Some("refuse")), PlacedWait::Refuse);
        assert_eq!(parse_placed_wait(Some("0")), PlacedWait::Off);
    }

    #[test]
    fn a_reader_behind_a_copy_whose_source_is_written_is_flagged() {
        let written = [(0x9000, 0x9200)];
        let does = vec![
            Does::Placed { dst: 0x1000, src: 0x9000, len: 0x200 },
            Does::Fill { src: 0x1080, len: 0x40, asked: false, to: false },
        ];
        assert!(placed_read_on_cpu(&does, &written));
        let on_card = vec![does[0], Does::Fill { src: 0x1080, len: 0x40, asked: true, to: true }];
        assert!(!placed_read_on_cpu(&on_card, &written));
        let ahead = vec![does[1], does[0]];
        assert!(!placed_read_on_cpu(&ahead, &written));
    }
}
