//! Hardware ray tracing on the host card (`VICTORY_HW_RT=1`, off by default): the platform
//! builder library's calls become host DXR structures, keyed by the console structure's address.
//! Step P1 (structures built beside the title's own library, which still runs) of the private plan.
//!
//! This module holds the rules that do not depend on what a run shows: whether the card can (DXR
//! tier 1.1 and shader model 6.5, said once with the reason), the structures' budget per card
//! tier and vendor, the sizes told to the title, the registry of host structures by console
//! address, and which may go when the budget is passed (never one a live top level names). The
//! builds themselves are recorded by the callers (the library's interposer), at the title's
//! place in its list.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Whether hardware ray tracing is asked for (`VICTORY_HW_RT=1`). Whether the card can do it is
/// [`card_can`].
pub fn asked() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HW_RT").is_some_and(|v| v == "1"))
}

/// What the card offers for it: its ray-tracing tier (10 for 1.0, 11 for 1.1) and highest shader
/// model (0x65 for 6.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CardCaps {
    pub tier: u32,
    pub shader_model: u32,
}

/// Whether a card with `caps` can take the route; else why not (said once at start, and the
/// route stays off: the title's own path runs).
pub fn card_can(caps: CardCaps) -> Result<(), &'static str> {
    if caps.tier < 11 {
        return Err("the card has no DXR tier 1.1 (inline ray queries)");
    }
    if caps.shader_model < 0x65 {
        return Err("the card's driver offers no shader model 6.5");
    }
    Ok(())
}

/// What [`start`] decided: whether the route runs, and the structures' budget in bytes.
static STARTED: std::sync::OnceLock<(bool, u64)> = std::sync::OnceLock::new();

/// At the host device's creation, with the route asked for: whether the card can take it
/// (`caps`: the ray-tracing tier as 10/11 and the shader model), and the budget from its maker and
/// memory of its own (`card`: PCI vendor id, bytes; `None` for a software adapter, which cannot).
/// Said once either way; a device made again later keeps the first decision.
pub(crate) fn start(caps: CardCaps, card: Option<(u32, u64)>) {
    let decided = match (card_can(caps), card) {
        (Ok(()), Some((vendor, own))) => {
            let vendor = vendor_of(vendor);
            // (Own memory stands for DXGI's local budget until the first memory line: about
            // 0.92 of it, so the tier comes out the same.)
            let budget = budget(own / 100 * 92, vendor);
            tracing::info!(?vendor, budget_mb = budget >> 20, "hardware ray tracing: on (VICTORY_HW_RT); structures' budget");
            (true, budget)
        }
        (Ok(()), None) => {
            tracing::warn!("hardware ray tracing asked for, but no card was chosen for the device: off");
            (false, 0)
        }
        (Err(why), _) => {
            tracing::warn!(tier = caps.tier, "hardware ray tracing asked for, but {why}: off, the title's own path runs");
            (false, 0)
        }
    };
    let _ = STARTED.set(decided);
}

/// Whether hardware ray tracing runs (asked for, and the card can).
pub fn enabled() -> bool {
    STARTED.get().is_some_and(|s| s.0)
}

/// The structures' budget in bytes (0 when the route does not run).
pub fn budget_bytes() -> u64 {
    STARTED.get().map_or(0, |s| s.1)
}

/// The maker of a PCI vendor id.
pub fn vendor_of(id: u32) -> Vendor {
    match id {
        0x10de => Vendor::Nvidia,
        0x1002 | 0x1022 => Vendor::Amd,
        0x8086 => Vendor::Intel,
        _ => Vendor::Other,
    }
}

/// The card's maker, for the structures' budget (AMD's take about twice the bytes per triangle).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Vendor {
    Nvidia,
    Amd,
    Intel,
    Other,
}

/// The structures' budget in bytes: structures, build scratch and compaction temporaries
/// together, inside the card's local budget `local` (bytes, DXGI). By tier: 6, 8, 12 and 16 GB
/// cards (the private plan's table), never more than 12% of the local budget.
pub fn budget(local: u64, vendor: Vendor) -> u64 {
    const MB: u64 = 1 << 20;
    const GB: u64 = 1 << 30;
    let (nvidia, amd) = match local {
        l if l < 7 * GB => (256 * MB, 384 * MB),
        l if l < 10 * GB => (384 * MB, 640 * MB),
        l if l < 14 * GB => (768 * MB, 1228 * MB),
        _ => (1536 * MB, 2048 * MB),
    };
    let tier = if vendor == Vendor::Amd { amd } else { nvidia };
    tier.min(local / 100 * 12)
}

/// What the title is told a structure takes (its prebuild's result size, or the compacted size
/// written at a build): the console's own size, at least 256 and a multiple of 256. Never the
/// host's: the title places its own memory by it, and the host structure lives in ours.
pub fn safe_size(console: u64) -> u64 {
    console.max(256).next_multiple_of(256)
}

/// A host structure's kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Top,
    Bottom,
}

/// What the registry keeps of a host structure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub kind: Kind,
    /// Bytes it holds of the budget (the structure; its scratch is counted while a build runs).
    pub bytes: u64,
    /// The frame a top level last named it (bottom levels), or it was built (top levels).
    pub named: u64,
    /// Of a top level: the bottom levels (console addresses) its instances name.
    pub names: BTreeSet<u64>,
    /// The build's place in the order of all builds recorded ([`next_build`]).
    pub seq: u64,
    /// Of a bottom level: the build that last rebuilt it (in place or in another buffer; 0:
    /// never since it came). A top level built before that is stale: it bakes its instances'
    /// bounds and may name the old address.
    pub moved: u64,
}

/// The order of the builds recorded: same-frame builds are told apart.
static BUILDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The next build's place in that order.
pub fn next_build() -> u64 {
    BUILDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
}

/// The host structures by console address, with the bytes they hold.
#[derive(Default, Debug)]
pub struct Registry {
    entries: BTreeMap<u64, Entry>,
    bytes: u64,
}

impl Registry {
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    pub fn get(&self, console: u64) -> Option<&Entry> {
        self.entries.get(&console)
    }

    /// A structure built (again) at `console`: it takes the place of what was there.
    pub fn built(&mut self, console: u64, kind: Kind, bytes: u64, frame: u64, seq: u64, names: BTreeSet<u64>) {
        let moved = match self.entries.remove(&console) {
            Some(old) => {
                self.bytes -= old.bytes;
                old.moved
            }
            None => 0,
        };
        if kind == Kind::Top {
            for b in &names {
                if let Some(e) = self.entries.get_mut(b) {
                    e.named = frame;
                }
            }
        }
        self.bytes += bytes;
        self.entries.insert(console, Entry { kind, bytes, named: frame, seq, names, moved });
    }

    /// The bottom level at `console` was rebuilt by build `seq` (in place or not): the top levels
    /// built before it are stale.
    pub fn moved(&mut self, console: u64, seq: u64) {
        if let Some(e) = self.entries.get_mut(&console) {
            e.moved = seq;
        }
    }

    /// The title let the memory at `console` go: its structure goes with it.
    pub fn gone(&mut self, console: u64) -> Option<Entry> {
        let e = self.entries.remove(&console)?;
        self.bytes -= e.bytes;
        Some(e)
    }

    /// Whether the top level at `console` names a bottom level the registry no longer holds
    /// (evicted, or its memory let go): such a top level is rebuilt, or its instances masked,
    /// before any query is bound to it.
    pub fn stale(&self, console: u64) -> bool {
        self.entries.get(&console).is_some_and(|top| {
            top.kind == Kind::Top
                && top.names.iter().any(|b| self.entries.get(b).is_none_or(|bottom| bottom.moved > top.seq))
        })
    }

    /// The structures whose console address lies in `[start, end)`.
    pub fn inside(&self, start: u64, end: u64) -> Vec<u64> {
        self.entries.range(start..end).map(|(&a, _)| a).collect()
    }

    /// A top level bound to a query in `frame`: live from then on (eviction spares what it names,
    /// [`LIVE_FRAMES`]), and its bottom levels' names; `None` if it is not registered or stale.
    pub fn bind(&mut self, console: u64, frame: u64) -> Option<Vec<u64>> {
        if self.stale(console) {
            return None;
        }
        let top = self.entries.get_mut(&console).filter(|e| e.kind == Kind::Top)?;
        top.named = frame;
        let names: Vec<u64> = top.names.iter().copied().collect();
        for b in &names {
            if let Some(e) = self.entries.get_mut(b) {
                e.named = frame;
            }
        }
        Some(names)
    }

    /// The top level built last (by build order) of those built or bound at or after `frame` and
    /// not stale: what a lifted query is bound to ([`bind_latest`]).
    pub fn latest_top(&self, frame: u64) -> Option<u64> {
        self.entries
            .iter()
            .filter(|(a, e)| e.kind == Kind::Top && e.named >= frame && !self.stale(**a))
            .max_by_key(|(_, e)| e.seq)
            .map(|(&a, _)| a)
    }

    /// The top levels built or bound at or after `frame` (what eviction counts as live).
    pub fn tops_built_since(&self, frame: u64) -> Vec<u64> {
        self.entries.iter().filter(|(_, e)| e.kind == Kind::Top && e.named >= frame).map(|(&a, _)| a).collect()
    }

    /// The bottom levels that may go to bring the registry under `budget`: never one a live top
    /// level names (`live`: the top levels built this frame or still in flight), least recently
    /// named first, down to 90% of the budget, at most `most` of them.
    pub fn to_evict(&self, budget: u64, live: &[u64], most: usize) -> Vec<u64> {
        if self.bytes <= budget {
            return Vec::new();
        }
        let named: BTreeSet<u64> = live.iter().filter_map(|t| self.entries.get(t)).flat_map(|e| e.names.iter().copied()).collect();
        let mut free: Vec<(u64, u64, u64)> = self
            .entries
            .iter()
            .filter(|(a, e)| e.kind == Kind::Bottom && !named.contains(a))
            .map(|(&a, e)| (e.named, a, e.bytes))
            .collect();
        free.sort_unstable();
        let target = budget / 10 * 9;
        let mut left = self.bytes;
        let mut out = Vec::new();
        for (_, a, bytes) in free {
            if left <= target || out.len() >= most {
                break;
            }
            left -= bytes;
            out.push(a);
        }
        out
    }
}

/// One triangle geometry of a bottom level, as the title gave it (console addresses).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Geometry {
    pub flags: u32,
    pub transform: u64,
    pub index_format: u32,
    pub vertex_format: u32,
    pub index_count: u32,
    pub vertex_count: u32,
    pub index_buffer: u64,
    pub vertex_buffer: u64,
    pub vertex_stride: u64,
}

/// What a build was asked with: a top level's instance descriptions (console address and count),
/// or a bottom level's geometries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Inputs {
    /// `layout` 0: `instances` is the array of descriptions; 1: an array of pointers to them.
    Top { instances: u64, count: u32, flags: u32, layout: u32 },
    Bottom { geometries: Vec<Geometry>, flags: u32 },
}

/// The DXR build flag a refit's source must have been built with.
pub const ALLOW_UPDATE: u32 = 0x1;
/// The DXR build flag of a refit.
pub const PERFORM_UPDATE: u32 = 0x20;

/// The builds asked for and their inputs, until their frame.
#[derive(Default)]
struct Asked {
    backlog: Backlog,
    inputs: BTreeMap<(u64, bool), Inputs>,
    /// Calls seen by kind: builds, refits, copies, rehydrates, dropped (inputs that cannot be read).
    seen: [u64; 5],
}

static ASKED: std::sync::Mutex<Option<Asked>> = std::sync::Mutex::new(None);

fn asked_state<T>(f: impl FnOnce(&mut Asked) -> T) -> T {
    let mut a = ASKED.lock().unwrap_or_else(|e| e.into_inner());
    f(a.get_or_insert_with(Asked::default))
}

/// The most builds that wait at once (past it the oldest go, counted as dropped).
const MOST_WAITING: usize = 16_384;

/// The title's library was asked to build `dest` from `inputs` (`postbuild`: it asked for
/// postbuild information too): kept for its frame. Only while the route runs.
pub fn asked_build(dest: u64, inputs: Inputs, postbuild: bool) {
    if !enabled() {
        return;
    }
    let (kind, flags, input_bytes) = match &inputs {
        Inputs::Top { count, flags, .. } => (Kind::Top, *flags, u64::from(*count) * 64),
        Inputs::Bottom { geometries, flags } => (
            Kind::Bottom,
            *flags,
            geometries
                .iter()
                .map(|g| u64::from(g.vertex_count) * g.vertex_stride + u64::from(g.index_count) * if g.index_format == 57 { 2 } else { 4 })
                .sum(),
        ),
    };
    let refit = flags & PERFORM_UPDATE != 0;
    asked_state(|a| {
        a.seen[usize::from(refit)] += 1;
        a.backlog.ask(Request { console: dest, kind, input_bytes, refit, postbuild });
        a.inputs.insert((dest, refit), inputs);
        // Bounded: a title building into recycled scratch addresses must not grow this for the
        // run; past the cap the oldest waiting requests go, with their inputs.
        while a.backlog.len() > MOST_WAITING {
            if let Some(old) = a.backlog.pop_oldest() {
                a.inputs.remove(&(old.console, old.refit));
                a.seen[4] += 1;
            }
        }
    });
}

/// The title's library was asked to copy `source` to `dest` (`mode` 1: compact).
pub fn asked_copy(dest: u64, source: u64, mode: u32) {
    if !enabled() {
        return;
    }
    let _ = (dest, source, mode);
    asked_state(|a| a.seen[2] += 1);
}

/// A shipped structure is to be unpacked at `dest` (its inputs follow from the census).
pub fn asked_rehydrate(dest: u64) {
    if !enabled() {
        return;
    }
    let _ = dest;
    asked_state(|a| a.seen[3] += 1);
}

/// A build's inputs could not be read (said in the five-second line).
pub fn dropped() {
    asked_state(|a| a.seen[4] += 1);
}

/// For the five-second line: builds, refits, copies, rehydrates and dropped calls so far, and the
/// builds waiting.
pub fn seen() -> ([u64; 5], usize) {
    asked_state(|a| (a.seen, a.backlog.len()))
}

/// Per-frame caps of what is recorded (the private plan's 2c: a submission well inside Windows'
/// 2 s limit).
const FRAME_BUILDS: usize = 256;
const FRAME_INPUT_BYTES: u64 = 64 << 20;
/// (A refit is an update in place where rule g allows, else built whole: its bytes count either way.)
const FRAME_REFITS: usize = 1024;

/// What this frame has recorded so far, against the caps.
#[derive(Default)]
struct FrameShare {
    frame: u64,
    builds: usize,
    bytes: u64,
    refits: usize,
}

static SHARE: std::sync::Mutex<FrameShare> = std::sync::Mutex::new(FrameShare { frame: 0, builds: 0, bytes: 0, refits: 0 });

/// At the title's list `list`, where it asked its library for a build: the waiting builds this
/// frame may still take are recorded there, on the host (P1: beside the title's own).
/// (`list`: the title's command list object, as its library was given it.)
#[cfg(windows)]
pub fn record_at(list: *const std::ffi::c_void) {
    let list: crate::object::This = list.cast();
    if !enabled() {
        return;
    }
    let _ = crate::list::external(
        list,
        Box::new(|host_list| {
            let frame = crate::frame::current();
            let take = {
                let mut share = SHARE.lock().unwrap_or_else(|e| e.into_inner());
                if share.frame != frame {
                    *share = FrameShare { frame, ..FrameShare::default() };
                }
                let (b, by, r) = (
                    FRAME_BUILDS.saturating_sub(share.builds),
                    FRAME_INPUT_BYTES.saturating_sub(share.bytes),
                    FRAME_REFITS.saturating_sub(share.refits),
                );
                let taken = asked_state(|a| {
                    a.backlog
                        .take(b, by, r)
                        .into_iter()
                        .filter_map(|req| a.inputs.remove(&(req.console, req.refit)).map(|i| (req, i)))
                        .collect::<Vec<_>>()
                });
                for (req, _) in &taken {
                    if req.refit {
                        share.refits += 1;
                    } else {
                        share.builds += 1;
                    }
                    share.bytes += req.input_bytes;
                }
                taken
            };
            // (The title's state is set again whenever anything was taken: the index pass may have
            // run for a build dropped after it.)
            let any = !take.is_empty();
            let full = || REGISTRY.lock().unwrap_or_else(|e| e.into_inner()).bytes() > structures_room();
            for (req, inputs) in take {
                let refit = req.refit;
                // Past the budget with nothing evictable: refused (counted), never past it; a
                // refit, built in its structure's buffer, takes no more.
                if !req.refit && full() {
                    dropped();
                    continue;
                }
                rec::build(host_list, req.console, &inputs, frame, refit);
            }
            evict(frame);
            #[cfg(windows)]
            rec::let_go_retired(frame);
            any
        }),
    );
}

/// Frames a top level counts as live after it was built: it may still be in flight (lists of up
/// to two frames ahead) and be traced.
const LIVE_FRAMES: u64 = 3;

/// Once a frame, past the budget: the bottom levels no live top level names go, least recently
/// named first (at most 512 a frame), from the registry and the host's lookup; the lists that
/// named them keep their buffers until they are reset. A top level that named one is stale from
/// then on ([`Registry::stale`]).
///
/// When queries are bound (P2), the binding stamps the top level's frame (live means bound or
/// traced within [`LIVE_FRAMES`], not only built) and keeps every bottom level it names alive with
/// the binding list; and the memory-gone hook removes top levels as well as bottom levels.
fn evict(frame: u64) {
    static DONE_IN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);
    if DONE_IN.swap(frame, std::sync::atomic::Ordering::Relaxed) == frame {
        return;
    }
    let mut registry = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    let live: Vec<u64> = registry.tops_built_since(frame.saturating_sub(LIVE_FRAMES));
    let gone = registry.to_evict(structures_room(), &live, 512);
    for console in &gone {
        registry.gone(*console);
        #[cfg(windows)]
        rec::drop_host(*console);
    }
    if !gone.is_empty() {
        EVICTED.fetch_add(gone.len() as u64, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The title released the buffer at `[start, start + len)`: every structure there goes (top and
/// bottom levels alike), with what waits to be built there; their buffers are retired for the
/// frames in flight.
pub(crate) fn released(start: u64, len: u64) {
    if !enabled() || len == 0 {
        return;
    }
    let end = start.saturating_add(len);
    let gone: Vec<u64> = {
        let mut registry = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
        let inside = registry.inside(start, end);
        for console in &inside {
            registry.gone(*console);
        }
        inside
    };
    if gone.is_empty() {
        return;
    }
    asked_state(|a| {
        for console in &gone {
            a.backlog.gone(*console);
            a.inputs.remove(&(*console, false));
            a.inputs.remove(&(*console, true));
        }
    });
    #[cfg(windows)]
    for console in &gone {
        rec::drop_host(*console);
    }
}

/// For a query that traces through the top level at console address `console` in host list
/// `list`: its host structure's GPU address, if built and not stale. Binding makes it live (bound
/// counts like built, so a structure built once and traced for many frames is not evicted) and
/// keeps every bottom level it names alive with `list` until the list is reset.
///
/// The registry is ahead of the card: a structure is bindable from the moment its build is
/// recorded, not when it has run. A binding in another list is right only when that list runs
/// after the building one, which holds where the title orders its own build and trace (queue
/// order or a fence) and our lists follow the title's.
#[cfg(windows)]
pub(crate) fn bind_top(list: &crate::host::HostList, console: u64) -> Option<u64> {
    if !enabled() {
        return None;
    }
    // The registry held across the keeping (lock order registry, then hosts, as eviction takes
    // them): nothing moves a named bottom level between "not stale" and its buffer kept.
    let mut registry = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    let names = registry.bind(console, crate::frame::current())?;
    let gpu = rec::keep_named(list, console, &names);
    drop(registry);
    gpu
}

/// For a dispatch of a program with a lifted query, in host list `list`: the top level built last
/// within [`LIVE_FRAMES`] ([`Registry::latest_top`]), bound as [`bind_top`] binds: its console address
/// and its host structure's GPU address. The program compares the console address with the
/// structure its own walk names and traces only where they are the same, so one binding a dispatch
/// serves every program whatever structure it walks.
#[cfg(windows)]
pub(crate) fn bind_latest(list: &crate::host::HostList) -> Option<(u64, u64)> {
    if !enabled() {
        return None;
    }
    let since = crate::frame::current().saturating_sub(LIVE_FRAMES);
    let console = REGISTRY.lock().unwrap_or_else(|e| e.into_inner()).latest_top(since)?;
    // (Bound under the lock again: a top level gone stale in between is not bound.)
    bind_top(list, console).map(|gpu| (console, gpu))
}

/// Dispatches of programs with the hardware structure's slot (lifted shadow walks, ray queries):
/// with a top level bound there, and without one (their walks answer as without the hardware
/// structure). For the five-second line, since the last.
static LIFTED: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// A dispatch of a program that traces with the hardware query, with a top level bound or not.
pub(crate) fn note_lifted(bound: bool) {
    LIFTED[usize::from(!bound)].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// Bottom levels evicted since the start (for the five-second line).
static EVICTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The host side of the builds: structures on the card, keyed by the console address.
#[cfg(windows)]
mod rec {
    use std::collections::{BTreeMap, BTreeSet};
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::*;
    use windows::core::Interface;

    use super::{Geometry, Inputs, Kind, REGISTRY};

    /// A host structure: its buffer, that buffer's GPU address and size, and the shape it was
    /// built with (kind, element count, build flags, and for a bottom level a signature of each
    /// geometry's form: a refit needs all of it the same, rule g).
    struct HostAs {
        buffer: ID3D12Resource,
        gpu: u64,
        size: u64,
        shape: (Kind, u32, u32, u64),
    }

    /// What of a bottom level's geometries an update must keep (DXR: all but the vertex positions
    /// and transform values): per geometry its flags, vertex format and count, whether indexed
    /// and its whole-triangle index count (32 bits after the index pass, whose output follows
    /// from the title's indices and the vertex count), whether it has a transform. FNV-1a.
    fn signature(geometries: &[Geometry]) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mut mix = |v: u64| {
            for b in v.to_le_bytes() {
                h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
            }
        };
        for g in geometries {
            mix(u64::from(g.flags & 0x3));
            mix(u64::from(g.vertex_format));
            mix(u64::from(g.vertex_count));
            mix(u64::from(g.index_count > 0));
            mix(u64::from(g.index_count / 3 * 3));
            mix(u64::from(g.transform != 0));
        }
        h
    }
    // SAFETY: D3D12 objects are free-threaded.
    unsafe impl Send for HostAs {}

    static HOSTS: std::sync::Mutex<BTreeMap<u64, HostAs>> = std::sync::Mutex::new(BTreeMap::new());

    /// Buffers of structures that moved or went, with the frame they did: kept for the frames in
    /// flight (a top level that named one is stale and never bound), then let go.
    static RETIRED: std::sync::Mutex<Vec<(u64, HostAs)>> = std::sync::Mutex::new(Vec::new());

    /// Lets go of the buffers retired more than [`super::LIVE_FRAMES`] frames before `frame`.
    pub(super) fn let_go_retired(frame: u64) {
        RETIRED.lock().unwrap_or_else(|e| e.into_inner()).retain(|(at, _)| at + super::LIVE_FRAMES >= frame);
    }

    /// The host structure for console address `console`, if one is built: its GPU address.
    pub(super) fn host_address(console: u64) -> Option<u64> {
        HOSTS.lock().unwrap_or_else(|e| e.into_inner()).get(&console).map(|h| h.gpu)
    }

    /// Keeps the host structures of `top` and its bottom levels `names` alive with `list`; the top
    /// level's GPU address, if all of them are there.
    pub(super) fn keep_named(list: &crate::host::HostList, top: u64, names: &[u64]) -> Option<u64> {
        let hosts = HOSTS.lock().unwrap_or_else(|e| e.into_inner());
        for b in names {
            list.keep(&hosts.get(b)?.buffer);
        }
        let t = hosts.get(&top)?;
        list.keep(&t.buffer);
        Some(t.gpu)
    }

    /// Drops the host structure of `console` (its memory went, or it was evicted). The lists that
    /// named it keep it alive until they are reset.
    pub(super) fn drop_host(console: u64) {
        if let Some(h) = HOSTS.lock().unwrap_or_else(|e| e.into_inner()).remove(&console) {
            RETIRED.lock().unwrap_or_else(|e| e.into_inner()).push((crate::frame::current(), h));
        }
    }

    /// A DXR vertex format for a console format code: the plain ones only (a packed encoding is
    /// not taken until the census shows what it is).
    fn vertex_format(code: u32) -> Option<DXGI_FORMAT> {
        match code {
            6 => Some(DXGI_FORMAT_R32G32B32_FLOAT),
            10 => Some(DXGI_FORMAT_R16G16B16A16_FLOAT),
            13 => Some(DXGI_FORMAT_R16G16B16A16_SNORM),
            34 => Some(DXGI_FORMAT_R16G16_FLOAT),
            _ => None,
        }
    }

    /// A DXR index format for a console format code (none without indices).
    fn index_format(code: u32, count: u32) -> Option<(DXGI_FORMAT, u64)> {
        match (code, count) {
            (_, 0) => Some((DXGI_FORMAT_UNKNOWN, 0)),
            (57, _) => Some((DXGI_FORMAT_R16_UINT, 2)),
            (42, _) => Some((DXGI_FORMAT_R32_UINT, 4)),
            _ => None,
        }
    }

    /// A buffer on the card for a structure (always in the structure state, rule f) or for
    /// scratch (unordered access).
    fn buffer(device: &ID3D12Device, size: u64, structure: bool) -> Option<ID3D12Resource> {
        let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size.max(256).next_multiple_of(256),
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        let state = if structure { D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE } else { D3D12_RESOURCE_STATE_UNORDERED_ACCESS };
        let mut made: Option<ID3D12Resource> = None;
        // SAFETY: plain creation of a device-local buffer.
        unsafe { device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut made) }.ok()?;
        made
    }

    /// A scratch buffer of at least `size` bytes, the host list's own (`HostList::rt_scratch`):
    /// grown as needed and used by that list's builds one after another (each build has UAV
    /// barriers before and after it, which order their scratch use inside the list). The scratch
    /// moves with the list when it is submitted and is used again only when that list is
    /// recorded again (after its fence); a buffer replaced by a larger one lives on in the
    /// submission that kept it. Its GPU address.
    fn scratch(list: &crate::host::HostList, device: &ID3D12Device, size: u64, _frame: u64) -> Option<u64> {
        let mut own = list.rt_scratch.lock().unwrap_or_else(|e| e.into_inner());
        if own.as_ref().is_none_or(|(_, have)| *have < size) {
            let size = size.max(1 << 20).next_power_of_two();
            let made = buffer(device, size, false)?;
            if let Some((old, old_size)) = own.replace((made, size)) {
                // (Still named by what this list recorded before: kept with it.)
                list.keep(&old);
                super::scratch_gone(old_size);
            }
            super::SCRATCH_BYTES.fetch_add(size, std::sync::atomic::Ordering::Relaxed);
        }
        let (buffer, _) = own.as_ref()?;
        list.keep(buffer);
        // SAFETY: a live buffer.
        Some(unsafe { buffer.GetGPUVirtualAddress() })
    }

    /// The host address of `len` bytes of title memory at `address`, brought up to date when the
    /// list is submitted and kept alive until it is reset.
    fn title_bytes(list: &crate::host::HostList, address: u64, len: u64) -> Option<u64> {
        title_bytes_left(list, address, len).map(|(gpu, _)| gpu)
    }

    /// As [`title_bytes`], with the bytes the copy holds from there to its end.
    fn title_bytes_left(list: &crate::host::HostList, address: u64, len: u64) -> Option<(u64, u64)> {
        let copy = crate::shadow::find(address, len)?;
        copy.refresh(list, address, len);
        Some((copy.gpu(address), copy.left(address)))
    }

    /// The index pass (rule c): each triangle's three indices read from the title's buffer (16 or
    /// 32 bits) and written as 32 bits; a triangle naming a vertex at or past the vertex count
    /// becomes 0, 0, 0 (degenerate: no hit), so no build reads past the vertices.
    const CLAMP_SOURCE: &str = crate::shader_sources::HWRT_CLAMP;

    struct ClampPass {
        root: ID3D12RootSignature,
        pipeline: ID3D12PipelineState,
    }
    // SAFETY: D3D12 objects are free-threaded.
    unsafe impl Send for ClampPass {}
    // SAFETY: as above.
    unsafe impl Sync for ClampPass {}

    fn clamp_pass() -> Option<&'static ClampPass> {
        static PASS: std::sync::OnceLock<Option<ClampPass>> = std::sync::OnceLock::new();
        PASS.get_or_init(|| {
            let host = crate::host::host()?;
            let code = crate::host::compile(CLAMP_SOURCE, windows::core::s!("clamp"), windows::core::s!("cs_5_1"))
                .inspect_err(|e| tracing::warn!(error = %e, "hardware ray tracing: the index pass did not compile"))
                .ok()?;
            // SAFETY: the root signature is inside the shader; plain creations.
            unsafe {
                let root: ID3D12RootSignature = host.device.CreateRootSignature(0, &code).ok()?;
                let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
                    ..Default::default()
                };
                let pipeline = host.device.CreateComputePipelineState(&desc).ok()?;
                Some(ClampPass { root, pipeline })
            }
        })
        .as_ref()
    }

    /// The title's `count` indices at host address `source` (`bytes` each) for `vertices`
    /// vertices, clamped into a buffer of 32-bit indices kept by the list, ready to be read by a
    /// build: its GPU address. Recorded at this place of `list` (the title's state is set again
    /// after, as for every external work).
    fn clamped_indices(
        list: &crate::host::HostList,
        out: &Clamped,
        source: u64,
        left: u64,
        count: u32,
        bytes: u64,
        vertices: u32,
    ) -> Option<u64> {
        let pass = clamp_pass()?;
        let triangles = count / 3;
        // No vertices: every triangle would name one that is not there.
        if triangles == 0 || vertices == 0 {
            return None;
        }
        // The pass reads whole dwords from a dword-aligned start; 32-bit indices must be aligned
        // (DXR asks it too).
        let (base, offset) = (source & !3, (source & 3) as u32);
        if bytes == 4 && offset != 0 {
            return None;
        }
        // How far the pass may read from the aligned base: the indices' end rounded up to a whole
        // dword (the dword holding the last 16-bit index), but never past what the copy holds.
        let end = (u64::from(offset) + u64::from(count) * bytes).next_multiple_of(4);
        let readable = u64::from(offset) + left;
        let Ok(limit) = u32::try_from(end.min(readable)) else { return None };
        let at = out.next.get();
        let Ok(base_word) = u32::try_from(at) else { return None };
        if at + u64::from(triangles) * 12 > out.size {
            return None;
        }
        out.next.set((at + u64::from(triangles) * 12).next_multiple_of(16));
        let words = [triangles, vertices, offset, u32::from(bytes == 4), limit, base_word];
        // SAFETY: an open list; the pass's objects live as long as the process; the source is a
        // copy brought up to date before the list runs; the output a buffer of ours in unordered
        // access, then made readable by the build.
        unsafe {
            list.list.SetComputeRootSignature(&pass.root);
            list.list.SetPipelineState(&pass.pipeline);
            list.list.SetComputeRoot32BitConstants(0, 6, words.as_ptr().cast(), 0);
            list.list.SetComputeRootShaderResourceView(1, base);
            list.list.SetComputeRootUnorderedAccessView(2, out.gpu);
            list.list.Dispatch(triangles.div_ceil(64), 1, 1);
        }
        Some(out.gpu + at)
    }

    /// One build's clamped indices: a buffer of ours, filled geometry by geometry, then made
    /// readable once for the build.
    struct Clamped {
        buffer: ID3D12Resource,
        gpu: u64,
        size: u64,
        next: std::cell::Cell<u64>,
    }

    impl Clamped {
        fn new(device: &ID3D12Device, size: u64) -> Option<Clamped> {
            let buffer = buffer(device, size, false)?;
            // SAFETY: a live buffer.
            let gpu = unsafe { buffer.GetGPUVirtualAddress() };
            Some(Clamped { buffer, gpu, size, next: std::cell::Cell::new(0) })
        }

        /// After the passes: the buffer readable by the build, and kept by the list.
        fn ready(&self, list: &crate::host::HostList) {
            // SAFETY: an open list; the buffer is ours, written by the passes just recorded.
            unsafe {
                let to_read = D3D12_RESOURCE_BARRIER {
                    Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                    Anonymous: D3D12_RESOURCE_BARRIER_0 {
                        Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                            pResource: std::mem::transmute_copy(&self.buffer),
                            Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                            StateBefore: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                            StateAfter: D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                        }),
                    },
                    ..Default::default()
                };
                list.list.ResourceBarrier(&[to_read]);
            }
            list.keep(&self.buffer);
        }
    }

    fn geometry(list: &crate::host::HostList, out: Option<&Clamped>, g: &Geometry) -> Option<D3D12_RAYTRACING_GEOMETRY_DESC> {
        let vertex_format = vertex_format(g.vertex_format)?;
        let (index_format, index_bytes) = index_format(g.index_format, g.index_count)?;
        let vertices = title_bytes(list, g.vertex_buffer, u64::from(g.vertex_count) * g.vertex_stride)?;
        // Indices through the index pass (rule c): 32 bits, every triangle within the vertices.
        let (index_format, index_count, indices) = if g.index_count > 0 {
            let (source, left) = title_bytes_left(list, g.index_buffer, u64::from(g.index_count) * index_bytes)?;
            let clamped = clamped_indices(list, out?, source, left, g.index_count, index_bytes, g.vertex_count)?;
            (DXGI_FORMAT_R32_UINT, g.index_count / 3 * 3, clamped)
        } else {
            (index_format, 0, 0)
        };
        let transform = if g.transform != 0 { title_bytes(list, g.transform, 48)? } else { 0 };
        Some(D3D12_RAYTRACING_GEOMETRY_DESC {
            Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
            // (DXR's two geometry flags only: OPAQUE, NO_DUPLICATE_ANYHIT_INVOCATION.)
            Flags: D3D12_RAYTRACING_GEOMETRY_FLAGS((g.flags & 0x3) as i32),
            Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                    Transform3x4: transform,
                    IndexFormat: index_format,
                    VertexFormat: vertex_format,
                    IndexCount: index_count,
                    VertexCount: g.vertex_count,
                    IndexBuffer: indices,
                    VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE { StartAddress: vertices, StrideInBytes: g.vertex_stride },
                },
            },
        })
    }

    /// `count` instance descriptions (64 bytes each) at title address `at`, with each one's
    /// bottom level remapped to the host structure (an instance whose bottom level is not built
    /// gets mask 0: rays pass it), put in an upload buffer kept by the list; its GPU address and
    /// the bottom levels named.
    /// DXR's build flags without PERFORM_UPDATE (refits are built whole for now): ALLOW_UPDATE,
    /// ALLOW_COMPACTION, PREFER_FAST_TRACE, PREFER_FAST_BUILD, MINIMIZE_MEMORY.
    const BUILD_FLAGS: u32 = 0x1f;

    /// The most instances a top level is taken with (64 MiB of descriptions); more: dropped.
    const MOST_INSTANCES: u32 = 1 << 20;

    fn instances(list: &crate::host::HostList, at: u64, count: u32, layout: u32) -> Option<(u64, BTreeSet<u64>)> {
        if count > MOST_INSTANCES {
            return None;
        }
        use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        // `len` bytes at `from`, read through the kernel (which fails where nothing can be read).
        let read = |from: u64, out: &mut [u8]| -> bool {
            // SAFETY: the kernel copies at most `out.len()` bytes into `out`.
            unsafe { ReadProcessMemory(GetCurrentProcess(), from as *const _, out.as_mut_ptr().cast(), out.len(), std::ptr::null_mut()) != 0 }
        };
        let host = crate::host::host()?;
        let len = u64::from(count) * 64;
        let mut bytes = vec![0u8; len as usize];
        if layout == 0 {
            if !read(at, &mut bytes) {
                return None;
            }
        } else {
            // An array of pointers to the descriptions: each read in turn.
            let mut pointers = vec![0u8; count as usize * 8];
            if !read(at, &mut pointers) {
                return None;
            }
            for (p, d) in pointers.chunks_exact(8).zip(bytes.chunks_exact_mut(64)) {
                if !read(u64::from_le_bytes(p.try_into().expect("8 bytes")), d) {
                    return None;
                }
            }
        }
        let mut names = BTreeSet::new();
        for d in bytes.chunks_exact_mut(64) {
            let console = u64::from_le_bytes(d[56..64].try_into().expect("8 bytes"));
            match host_address(console) {
                Some(gpu) => {
                    names.insert(console);
                    d[56..64].copy_from_slice(&gpu.to_le_bytes());
                }
                None => {
                    // InstanceMask (the high byte of the word at 48) 0, and no structure.
                    d[51] = 0;
                    d[56..64].fill(0);
                }
            }
        }
        let (buffer, data) = host.upload_buffer(len)?;
        // SAFETY: an upload buffer of `len` bytes, mapped at `data`.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), data, bytes.len()) };
        list.keep(&buffer);
        // SAFETY: a live buffer.
        Some((unsafe { buffer.GetGPUVirtualAddress() }, names))
    }

    /// Records the host build of `console` from `inputs` at this place of `list`; whether it was.
    pub(super) fn build(list: &crate::host::HostList, console: u64, inputs: &Inputs, frame: u64, refit: bool) -> bool {
        let Some(host) = crate::host::host() else { return false };
        let (Ok(device), Ok(cmd)) = (host.device.cast::<ID3D12Device5>(), list.list.cast::<ID3D12GraphicsCommandList4>()) else {
            return false;
        };
        let geometries: Vec<D3D12_RAYTRACING_GEOMETRY_DESC>;
        let (kind, flags, names, build_inputs) = match inputs {
            Inputs::Bottom { geometries: gs, flags } => {
                // One buffer for all of this build's clamped indices (16-byte aligned per geometry).
                let indexed: u64 = gs.iter().filter(|g| g.index_count > 0).map(|g| (u64::from(g.index_count / 3) * 12).next_multiple_of(16)).sum();
                let out = if indexed > 0 { Clamped::new(&host.device, indexed) } else { None };
                if indexed > 0 && out.is_none() {
                    super::dropped();
                    return false;
                }
                let made = gs.iter().map(|g| geometry(list, out.as_ref(), g)).collect::<Option<Vec<_>>>();
                if let Some(out) = &out {
                    out.ready(list);
                }
                let Some(gs) = made else {
                    super::dropped();
                    return false;
                };
                geometries = gs;
                let i = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
                    Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL,
                    Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS((*flags & BUILD_FLAGS) as i32),
                    NumDescs: geometries.len() as u32,
                    DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
                    Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 { pGeometryDescs: geometries.as_ptr() },
                };
                (Kind::Bottom, *flags, BTreeSet::new(), i)
            }
            Inputs::Top { instances: at, count, flags, layout } => {
                let Some((gpu, names)) = instances(list, *at, *count, *layout) else {
                    super::dropped();
                    return false;
                };
                let i = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
                    Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL,
                    Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS((*flags & BUILD_FLAGS) as i32),
                    NumDescs: *count,
                    DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
                    Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 { InstanceDescs: gpu },
                };
                (Kind::Top, *flags, names, i)
            }
        };
        let form = match inputs {
            Inputs::Bottom { geometries, .. } => signature(geometries),
            Inputs::Top { .. } => 0,
        };
        let shape = (kind, build_inputs.NumDescs, flags & BUILD_FLAGS, form);
        // A refit (rule g): an update of the structure in place, only where it was built with
        // ALLOW_UPDATE and has the same kind, element count and flags; else built whole.
        let update = refit.then(|| HOSTS.lock().unwrap_or_else(|e| e.into_inner()).get(&console).filter(|h| h.shape == shape && shape.2 & super::ALLOW_UPDATE != 0).map(|h| (h.buffer.clone(), h.gpu))).flatten();
        let mut info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
        // SAFETY: inputs whose geometry descriptions live through the call.
        unsafe { device.GetRaytracingAccelerationStructurePrebuildInfo(&build_inputs, &mut info) };
        if info.ResultDataMaxSizeInBytes == 0 {
            super::dropped();
            return false;
        }
        if let Some((buffer, gpu)) = update {
            return refit_in_place(list, &cmd, &device, &host.device, console, build_inputs, buffer, gpu, kind, frame);
        }
        // The structure's buffer: its previous one where the new one fits (the address stays, and
        // top levels that name it stay right), else a new one, the old retired and the top levels
        // built before stale.
        let reused = {
            let hosts = HOSTS.lock().unwrap_or_else(|e| e.into_inner());
            hosts.get(&console).filter(|h| h.size >= info.ResultDataMaxSizeInBytes).map(|h| (h.buffer.clone(), h.gpu, h.size))
        };
        let (result, size, moved) = match reused {
            Some((buffer, _, size)) => (Some(buffer), size, false),
            None => {
                // A new buffer is more of the budget: refused when it is full (a refit that grew
                // too, rare).
                let full = REGISTRY.lock().unwrap_or_else(|e| e.into_inner()).bytes() > super::structures_room();
                if full {
                    super::dropped();
                    return false;
                }
                (buffer(&host.device, info.ResultDataMaxSizeInBytes, true), info.ResultDataMaxSizeInBytes, true)
            }
        };
        let (Some(result), Some(scratch_gpu)) = (result, scratch(list, &host.device, info.ScratchDataSizeInBytes, frame)) else {
            super::dropped();
            return false;
        };
        // SAFETY: a live buffer.
        let result_gpu = unsafe { result.GetGPUVirtualAddress() };
        // The registry and the host lookup change together, under the registry (then hosts, the
        // order every nesting takes), before the build is recorded: a binding on another list sees
        // either the old structure, or this one with the top levels built before it stale.
        {
            let seq = super::next_build();
            let mut registry = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
            let had = registry.get(console).is_some();
            registry.built(console, kind, size, frame, seq, names);
            // Any rebuild of a bottom level (in place too: a top level bakes its instances'
            // bounds) makes the top levels built before it stale. (In-place reuse holds while host
            // builds and traces share one queue.)
            if had && kind == Kind::Bottom {
                registry.moved(console, seq);
            }
            if let Some(old) = HOSTS.lock().unwrap_or_else(|e| e.into_inner()).insert(console, HostAs { buffer: result.clone(), gpu: result_gpu, size, shape })
                && moved
            {
                RETIRED.lock().unwrap_or_else(|e| e.into_inner()).push((frame, old));
            }
        }
        let desc = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
            DestAccelerationStructureData: result_gpu,
            Inputs: build_inputs,
            SourceAccelerationStructureData: 0,
            ScratchAccelerationStructureData: scratch_gpu,
        };
        // SAFETY: an open list; buffers of the sizes the device gave, in their states; the
        // inputs' memory brought up to date before the list runs.
        unsafe {
            // A barrier before it too: a dispatch earlier in the list may have written its inputs
            // (skinned vertices), or the structure it rebuilds in place may still be read.
            let before = D3D12_RESOURCE_BARRIER { Type: D3D12_RESOURCE_BARRIER_TYPE_UAV, ..Default::default() };
            list.list.ResourceBarrier(&[before]);
            crate::host::prof::mark(list, crate::host::prof::HW_RT_BUILDS, 0, String::new);
            cmd.BuildRaytracingAccelerationStructure(&desc, None);
            // A barrier after it: a top level built later, or a query, reads it (rule e).
            let barrier = D3D12_RESOURCE_BARRIER { Type: D3D12_RESOURCE_BARRIER_TYPE_UAV, ..Default::default() };
            list.list.ResourceBarrier(&[barrier]);
        }
        list.keep(&result);
        true
    }

    /// A refit of `console` in its own buffer (`gpu`): source and destination the same, PERFORM_UPDATE,
    /// the update scratch; the structure is rebuilt as far as the top levels naming it are
    /// concerned (stale until they are built again).
    #[allow(clippy::too_many_arguments)]
    fn refit_in_place(
        list: &crate::host::HostList,
        cmd: &ID3D12GraphicsCommandList4,
        device: &ID3D12Device5,
        plain: &ID3D12Device,
        console: u64,
        mut inputs: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS,
        result: ID3D12Resource,
        gpu: u64,
        kind: Kind,
        frame: u64,
    ) -> bool {
        inputs.Flags = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS(inputs.Flags.0 | super::PERFORM_UPDATE as i32);
        let mut info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
        // SAFETY: inputs whose descriptions live through the call (the caller's).
        unsafe { device.GetRaytracingAccelerationStructurePrebuildInfo(&inputs, &mut info) };
        let Some(scratch_gpu) = scratch(list, plain, info.UpdateScratchDataSizeInBytes.max(256), frame) else {
            super::dropped();
            return false;
        };
        // Noted before the update is recorded (under the registry, as builds): bindings from here
        // on see the top levels built before it stale.
        {
            let seq = super::next_build();
            let mut registry = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(e) = registry.get(console).cloned() {
                registry.built(console, kind, e.bytes, frame, seq, e.names);
                if kind == Kind::Bottom {
                    registry.moved(console, seq);
                }
            }
        }
        let desc = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
            DestAccelerationStructureData: gpu,
            Inputs: inputs,
            SourceAccelerationStructureData: gpu,
            ScratchAccelerationStructureData: scratch_gpu,
        };
        // SAFETY: an open list; the structure's own buffer as source and destination (an update
        // in place, which DXR allows), barriers before and after (rule e).
        unsafe {
            let barrier = D3D12_RESOURCE_BARRIER { Type: D3D12_RESOURCE_BARRIER_TYPE_UAV, ..Default::default() };
            list.list.ResourceBarrier(std::slice::from_ref(&barrier));
            crate::host::prof::mark(list, crate::host::prof::HW_RT_BUILDS, 0, String::new);
            cmd.BuildRaytracingAccelerationStructure(&desc, None);
            list.list.ResourceBarrier(&[barrier]);
        }
        list.keep(&result);
        true
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_geometrys_form_changes_its_signature_and_its_positions_do_not() {
            let g = Geometry {
                flags: 1,
                transform: 0,
                index_format: 57,
                vertex_format: 6,
                index_count: 36,
                vertex_count: 8,
                index_buffer: 0x1000,
                vertex_buffer: 0x2000,
                vertex_stride: 12,
            };
            let moved = Geometry { vertex_buffer: 0x9000, index_buffer: 0x8000, ..g };
            assert_eq!(signature(&[g]), signature(&[moved]));
            assert_ne!(signature(&[g]), signature(&[Geometry { vertex_count: 9, ..g }]));
            assert_ne!(signature(&[g]), signature(&[Geometry { transform: 0x3000, ..g }]));
            assert_ne!(signature(&[g]), signature(&[Geometry { index_count: 39, ..g }]));
        }

        #[test]
        fn only_plain_formats_are_taken() {
            assert_eq!(vertex_format(6), Some(DXGI_FORMAT_R32G32B32_FLOAT));
            assert_eq!(vertex_format(16), None);
            assert_eq!(index_format(57, 3), Some((DXGI_FORMAT_R16_UINT, 2)));
            assert_eq!(index_format(53, 3), None);
            assert_eq!(index_format(53, 0), Some((DXGI_FORMAT_UNKNOWN, 0)));
        }
    }
}

/// The host structures' registry (bytes against the budget, what may be evicted).
static REGISTRY: std::sync::Mutex<Registry> = std::sync::Mutex::new(Registry { entries: BTreeMap::new(), bytes: 0 });

/// Build scratch held by the host lists, in bytes (inside the budget, [`budget`]: the structures
/// get what it leaves, [`structures_room`]).
static SCRATCH_BYTES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// What the budget leaves the structures: the budget less the build scratch held now (the
/// budget counts structures and scratch together, as its table was made).
pub(crate) fn structures_room() -> u64 {
    budget_bytes().saturating_sub(SCRATCH_BYTES.load(std::sync::atomic::Ordering::Relaxed))
}

/// A host list's scratch of `size` bytes went (the list dropped, or it grew).
pub(crate) fn scratch_gone(size: u64) {
    SCRATCH_BYTES.fetch_sub(size, std::sync::atomic::Ordering::Relaxed);
}

/// Build scratch held, in MiB.
fn scratch_mb() -> u64 {
    SCRATCH_BYTES.load(std::sync::atomic::Ordering::Relaxed) >> 20
}

/// The counts at the last line, to say what came since.
static LAST_SEEN: std::sync::Mutex<[u64; 5]> = std::sync::Mutex::new([0; 5]);

/// The five-second line while the route runs: the builder library's calls since the last line
/// (builds, refits, copies, rehydrates, dropped) and the builds waiting.
pub(crate) fn line() {
    if !enabled() {
        return;
    }
    let (now, waiting) = seen();
    let mut last = LAST_SEEN.lock().unwrap_or_else(|e| e.into_inner());
    let d: [u64; 5] = std::array::from_fn(|i| now[i] - last[i]);
    *last = now;
    let lifted = LIFTED.each_ref().map(|n| n.swap(0, std::sync::atomic::Ordering::Relaxed));
    if d.iter().all(|&n| n == 0) && waiting == 0 && lifted == [0, 0] {
        return;
    }
    tracing::info!(
        builds = d[0],
        refits = d[1],
        copies = d[2],
        rehydrates = d[3],
        dropped = d[4],
        waiting,
        evicted_since_start = EVICTED.load(std::sync::atomic::Ordering::Relaxed),
        held_mb = REGISTRY.lock().unwrap_or_else(|e| e.into_inner()).bytes() >> 20,
        scratch_mb = scratch_mb(),
        budget_mb = budget_bytes() >> 20,
        dispatches_with_slot_bound = lifted[0],
        dispatches_with_slot_unbound = lifted[1],
        "hardware ray tracing: the builder library's calls since the last line"
    );
}

/// A build asked for, waiting for its frame (the per-frame caps keep a submission well inside
/// Windows' 2 s limit).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub console: u64,
    pub kind: Kind,
    /// Bytes of its inputs (vertices and indices, or instances).
    pub input_bytes: u64,
    /// A refit of the structure there (same geometry count and flags, ALLOW_UPDATE on the source).
    pub refit: bool,
    /// The title asked for postbuild information: never deferred.
    pub postbuild: bool,
}

/// The builds waiting, in the order first asked; a newer request for the same structure takes
/// the older one's place.
#[derive(Default, Debug)]
pub struct Backlog {
    waiting: VecDeque<Request>,
}

impl Backlog {
    /// A refit depends on its structure built whole (ALLOW_UPDATE, the same geometry count and
    /// flags), so it never waits beside a full build of the same address: a refit asked while
    /// one waits is dropped (the build makes the structure current), and a newer full build drops
    /// a waiting refit there.
    pub fn ask(&mut self, r: Request) {
        if r.refit && self.waiting.iter().any(|w| w.console == r.console && !w.refit) {
            return;
        }
        if !r.refit {
            self.waiting.retain(|w| !(w.console == r.console && w.refit));
        }
        if let Some(old) = self.waiting.iter_mut().find(|w| w.console == r.console && w.refit == r.refit) {
            *old = r;
        } else {
            self.waiting.push_back(r);
        }
    }

    pub fn len(&self) -> usize {
        self.waiting.len()
    }

    /// The oldest waiting request, taken out.
    pub fn pop_oldest(&mut self) -> Option<Request> {
        self.waiting.pop_front()
    }

    pub fn is_empty(&self) -> bool {
        self.waiting.is_empty()
    }

    /// This frame's share: every request with postbuild information, then in order up to `builds`
    /// builds of at most `input_bytes` of inputs (one always goes, whatever its size) and
    /// `refits` refits. Requests with postbuild information count into the builds and bytes taken
    /// too (they go whatever the caps say).
    pub fn take(&mut self, builds: usize, input_bytes: u64, refits: usize) -> Vec<Request> {
        let mut out = Vec::new();
        let (mut nb, mut bytes, mut nr) = (0usize, 0u64, 0usize);
        let mut kept = VecDeque::with_capacity(self.waiting.len());
        while let Some(r) = self.waiting.pop_front() {
            let fits = if r.refit {
                nr < refits
            } else {
                nb < builds && (nb == 0 || bytes + r.input_bytes <= input_bytes)
            };
            if r.postbuild || fits {
                if r.refit {
                    nr += 1;
                } else {
                    nb += 1;
                    bytes += r.input_bytes;
                }
                out.push(r);
            } else {
                kept.push_back(r);
            }
        }
        self.waiting = kept;
        out
    }

    /// The memory at `console` went: what waits there goes too.
    pub fn gone(&mut self, console: u64) {
        self.waiting.retain(|w| w.console != console);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: u64 = 1 << 20;
    const GB: u64 = 1 << 30;

    #[test]
    fn the_card_needs_tier_1_1_and_shader_model_6_5() {
        assert!(card_can(CardCaps { tier: 11, shader_model: 0x66 }).is_ok());
        assert!(card_can(CardCaps { tier: 10, shader_model: 0x66 }).is_err());
        assert!(card_can(CardCaps { tier: 11, shader_model: 0x64 }).is_err());
    }

    #[test]
    fn vendors_by_pci_id() {
        assert_eq!(vendor_of(0x10de), Vendor::Nvidia);
        assert_eq!(vendor_of(0x1002), Vendor::Amd);
        assert_eq!(vendor_of(0x8086), Vendor::Intel);
        assert_eq!(vendor_of(0x1414), Vendor::Other);
    }

    #[test]
    fn budgets_by_tier_and_vendor() {
        // DXGI's local budgets of 6, 8, 12 and 16 GB cards (about 5.5, 7.3, 10.9 and 15 GiB).
        assert_eq!(budget(5632 * MB, Vendor::Nvidia), 256 * MB);
        assert_eq!(budget(7475 * MB, Vendor::Amd), 640 * MB);
        assert_eq!(budget(11162 * MB, Vendor::Nvidia), 768 * MB);
        assert_eq!(budget(15 * GB, Vendor::Nvidia), 1536 * MB);
        // The AMD top tier is held to 12% of the local budget.
        assert_eq!(budget(15 * GB, Vendor::Amd), 15 * GB / 100 * 12);
        // Never past 12% of the local budget.
        assert_eq!(budget(3 * GB, Vendor::Amd), 3 * GB / 100 * 12);
    }

    #[test]
    fn sizes_told_are_the_consoles_256_aligned() {
        assert_eq!(safe_size(0), 256);
        assert_eq!(safe_size(300), 512);
        assert_eq!(safe_size(1024), 1024);
    }

    #[test]
    fn eviction_spares_what_a_live_top_level_names() {
        let mut r = Registry::default();
        r.built(0x1000, Kind::Bottom, 100, 1, 1, BTreeSet::new());
        r.built(0x2000, Kind::Bottom, 100, 2, 2, BTreeSet::new());
        r.built(0x3000, Kind::Bottom, 100, 3, 3, BTreeSet::new());
        r.built(0x9000, Kind::Top, 10, 4, 4, BTreeSet::from([0x1000]));
        assert_eq!(r.bytes(), 310);
        // Over 250, down to 225: one goes. 0x1000 is named by the live top level (and was named
        // at frame 4), so the least recently named free one goes.
        assert_eq!(r.to_evict(250, &[0x9000], 8), [0x2000]);
        assert_eq!(r.to_evict(250, &[], 8), [0x2000]);
        // Down to 90 of 100: all three free ones, oldest first, 0x1000 last.
        assert_eq!(r.to_evict(100, &[], 8), [0x2000, 0x3000, 0x1000]);
        assert_eq!(r.to_evict(100, &[0x9000], 8), [0x2000, 0x3000]);
        assert_eq!(r.to_evict(100, &[], 1), [0x2000]);
        assert!(r.to_evict(400, &[], 8).is_empty());
        r.gone(0x2000);
        assert_eq!(r.bytes(), 210);
        // 0x2000 is gone: only what is still registered lies inside.
        assert_eq!(r.inside(0x1000, 0x4000), [0x1000, 0x3000]);
        // Binding a top level makes it and what it names live.
        assert_eq!(r.bind(0x9000, 9), Some(vec![0x1000]));
        assert_eq!(r.tops_built_since(9), [0x9000]);
        assert_eq!(r.get(0x1000).map(|e| e.named), Some(9));
        assert_eq!(r.bind(0x2000, 9), None);
        // Live from its building (frame 4) or its last binding (frame 9), whichever is later: a top
        // level traced for many frames stays live without being built again.
        assert_eq!(r.tops_built_since(4), [0x9000]);
        assert_eq!(r.tops_built_since(5), [0x9000]);
        assert!(r.tops_built_since(10).is_empty());
        // A top level naming a bottom level gone is stale.
        assert!(!r.stale(0x9000));
        // ... or names one rebuilt since it was built, in the same frame too (build order, not
        // frames).
        r.moved(0x1000, 5);
        assert!(r.stale(0x9000));
        r.built(0x9000, Kind::Top, 10, 4, 6, BTreeSet::from([0x1000]));
        assert!(!r.stale(0x9000));
        r.gone(0x1000);
        assert!(r.stale(0x9000));
    }

    #[test]
    fn the_latest_top_level_is_the_last_built_live_one_not_stale() {
        let mut r = Registry::default();
        assert_eq!(r.latest_top(0), None);
        r.built(0x1000, Kind::Bottom, 100, 1, 1, BTreeSet::new());
        r.built(0x9000, Kind::Top, 10, 1, 2, BTreeSet::from([0x1000]));
        r.built(0xa000, Kind::Top, 10, 2, 3, BTreeSet::from([0x1000]));
        // By build order, not address.
        assert_eq!(r.latest_top(0), Some(0xa000));
        // Built before the frame asked from: not live.
        assert_eq!(r.latest_top(3), None);
        // Bound since: live again, but the other was built later.
        assert_eq!(r.bind(0x9000, 5), Some(vec![0x1000]));
        assert_eq!(r.latest_top(3), Some(0x9000));
        assert_eq!(r.latest_top(0), Some(0xa000));
        // A bottom level rebuilt after both: both stale, none.
        r.moved(0x1000, 4);
        assert_eq!(r.latest_top(0), None);
        // One built again after it: that one.
        r.built(0x9000, Kind::Top, 10, 6, 5, BTreeSet::from([0x1000]));
        assert_eq!(r.latest_top(0), Some(0x9000));
    }

    #[test]
    fn the_backlog_keeps_order_caps_a_frame_and_never_defers_postbuild() {
        let req = |console, input_bytes, refit, postbuild| Request { console, kind: Kind::Bottom, input_bytes, refit, postbuild };
        let mut b = Backlog::default();
        b.ask(req(1, 50 * MB, false, false));
        b.ask(req(2, 50 * MB, false, false));
        b.ask(req(3, 10, false, true));
        b.ask(req(4, 10, true, false));
        b.ask(req(1, 60 * MB, false, false)); // takes the first one's place
        assert_eq!(b.len(), 4);
        let now = b.take(8, 64 * MB, 0);
        assert_eq!(now.iter().map(|r| r.console).collect::<Vec<_>>(), [1, 3]);
        assert_eq!(now[0].input_bytes, 60 * MB);
        assert_eq!(b.take(8, 64 * MB, 1).iter().map(|r| r.console).collect::<Vec<_>>(), [2, 4]);
        assert!(b.is_empty());
    }

    #[test]
    fn a_refit_never_waits_beside_a_full_build_of_its_address() {
        let req = |console, refit| Request { console, kind: Kind::Bottom, input_bytes: 10, refit, postbuild: false };
        // A refit asked while a build of its address waits is dropped.
        let mut b = Backlog::default();
        b.ask(req(7, false));
        b.ask(req(7, true));
        assert_eq!(b.len(), 1);
        // A newer full build drops a waiting refit of its address.
        let mut b = Backlog::default();
        b.ask(req(7, true));
        b.ask(req(8, true));
        b.ask(req(7, false));
        assert_eq!(b.take(8, 1 << 30, 8).iter().map(|r| (r.console, r.refit)).collect::<Vec<_>>(), [(8, true), (7, false)]);
        // So a build held back by the byte cap never lets its refit go first.
        let big = |console| Request { console, kind: Kind::Bottom, input_bytes: 100, refit: false, postbuild: false };
        let mut b = Backlog::default();
        b.ask(big(1));
        b.ask(big(9));
        b.ask(req(9, true));
        assert_eq!(b.take(8, 150, 8).iter().map(|r| (r.console, r.refit)).collect::<Vec<_>>(), [(1, false)]);
        assert_eq!(b.take(8, 150, 8).iter().map(|r| (r.console, r.refit)).collect::<Vec<_>>(), [(9, false)]);
    }
}
