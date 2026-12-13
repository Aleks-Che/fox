//! Draws on the host GPU (decision 0007, step 3). A list keeps the state
//! the title sets for its draws (pipeline, descriptor heaps, root
//! arguments, vertex and index buffers, targets); each draw then brings the
//! host list up to date: the host pipeline and our root signature, the
//! user data the translated shaders read, the host copies of the buffers
//! and descriptors they read, and the states of the textures involved.
//! State the host keeps across draws (viewports, scissors, blend factor,
//! stencil reference, topology, targets) is set on the host list as the
//! title sets it.

use std::sync::atomic::{AtomicU64, Ordering};

/// Direct dispatches of CS_DefragHeap_ComputeRelocations, the groups they named,
/// and indirect dispatches whose group count is not known here.
static DEFRAG_DISPATCHES: AtomicU64 = AtomicU64::new(0);
static DEFRAG_GROUPS: AtomicU64 = AtomicU64::new(0);
static DEFRAG_INDIRECT: AtomicU64 = AtomicU64::new(0);

const DEFRAG_HASH: &str = "02384a60fda6f2d0";

pub(crate) fn defrag_counts() -> (u64, u64, u64) {
    (
        DEFRAG_DISPATCHES.load(Ordering::Relaxed),
        DEFRAG_GROUPS.load(Ordering::Relaxed),
        DEFRAG_INDIRECT.load(Ordering::Relaxed),
    )
}

fn note_defrag(p: &HostPipeline, groups: Option<u64>) {
    let Some(stage) = p.stages.first() else {
        return;
    };
    if stage.shader.hash != DEFRAG_HASH {
        return;
    }
    if let Some(groups) = groups {
        DEFRAG_DISPATCHES.fetch_add(1, Ordering::Relaxed);
        DEFRAG_GROUPS.fetch_add(groups, Ordering::Relaxed);
    } else {
        DEFRAG_INDIRECT.fetch_add(1, Ordering::Relaxed);
    }
}

use victory_shader::resource::RootIndexedView;
use victory_shader::{ResourceType, RootType, UsedResource};

use crate::descriptor::View;
use crate::descriptor::host::TextureRecheck;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
use windows::core::Interface;

use crate::host::HostList;
use crate::object::This;
use crate::pipeline::host::HostPipeline;

/// Number of mutually exclusive draw/dispatch translation sub-timers harvested
/// per chunk by `crate::list::thin` when INFO profiling is active.
pub(crate) const THIN_PROF_BUCKETS: usize = 14;
const PROF_PIPE: usize = 0;
const PROF_TBL_HIT: usize = 1;
const PROF_TBL_DYN: usize = 2;
const PROF_TBL_MAKE: usize = 3;
const PROF_TBL_FLUSH: usize = 4;
const PROF_ROOTS: usize = 5;
const PROF_VBIB: usize = 6;
const PROF_CLAMP: usize = 7;
const PROF_API: usize = 8;
const PROF_MK_CBV: usize = 9;
const PROF_MK_LHIT: usize = 10;
const PROF_MK_LMISS: usize = 11;
const PROF_MK_READ: usize = 12;
const PROF_MK_NULL: usize = 13;

thread_local! {
    static THIN_PROF_NS: std::cell::Cell<[u64; THIN_PROF_BUCKETS]> =
        const { std::cell::Cell::new([0; THIN_PROF_BUCKETS]) };
}

#[inline]
fn prof_start() -> Option<std::time::Instant> {
    crate::list::thin::profiling().then(std::time::Instant::now)
}

#[inline]
fn prof_add_ns(bucket: usize, ns: u64) {
    THIN_PROF_NS.with(|c| {
        let mut arr = c.get();
        arr[bucket] = arr[bucket].saturating_add(ns);
        c.set(arr);
    });
}

#[inline]
fn prof_end(bucket: usize, started: Option<std::time::Instant>) {
    if let Some(t) = started {
        prof_add_ns(bucket, t.elapsed().as_nanos() as u64);
    }
}

/// Resets and returns this thread's accumulated draw-phase nanoseconds.
pub(crate) fn thin_prof_take() -> [u64; THIN_PROF_BUCKETS] {
    THIN_PROF_NS.with(|c| c.replace([0; THIN_PROF_BUCKETS]))
}

/// Shader interface metadata shared by every pipeline variant and draw.
pub(crate) struct TablePlan {
    groups: Vec<TableGroup>,
    // Direct entries can interleave slots. Preserve their declaration order
    // when recording resource reads, writes, and transitions.
    direct: Vec<(usize, usize)>,
}

struct TableGroup {
    slot: u8,
    has_cbv: bool,
    has_uav: bool,
    max_dword: u32,
    entries: Vec<UsedResource>,
    indexed: Vec<RootIndexedView>,
    // Descriptor number -> first declaration, matching the bind-time search.
    by_descriptor: Vec<(u32, usize)>,
}

impl TablePlan {
    pub(crate) fn new(used: &[UsedResource], indexed: &[RootIndexedView]) -> Self {
        let mut slots: Vec<_> = used
            .iter()
            .filter(|u| u.root == RootType::Table)
            .map(|u| u.slot)
            .collect();
        slots.sort_unstable();
        slots.dedup();
        let mut groups: Vec<_> = slots
            .iter()
            .map(|&slot| TableGroup {
                slot,
                has_cbv: false,
                has_uav: false,
                max_dword: 0,
                entries: Vec::new(),
                by_descriptor: Vec::new(),
                indexed: indexed.iter().filter(|v| v.table_slot == slot).copied().collect(),
            })
            .collect();
        let mut direct = Vec::new();
        for &u in used.iter().filter(|u| u.root == RootType::Table) {
            let i = slots
                .binary_search(&u.slot)
                .expect("table slot collected from these declarations");
            let group = &mut groups[i];
            group.has_cbv |= u.kind == ResourceType::Cbv;
            group.has_uav |= u.kind == ResourceType::Uav;
            group.max_dword = group.max_dword.max(u.table_offset_dwords);
            direct.push((i, group.entries.len()));
            group
                .by_descriptor
                .push((u.table_offset_dwords / 8, group.entries.len()));
            group.entries.push(u);
        }
        for group in &mut groups {
            group.by_descriptor.sort_unstable();
            group.by_descriptor.dedup_by_key(|item| item.0);
        }
        Self { groups, direct }
    }

    /// Whether a multi-stage pipeline needs per-draw `State::table_extents`:
    /// true only when at least two stages reference the same descriptor-table
    /// slot and either disagree on its static span (`max_dword / 8`) or use
    /// root-indexed views on that slot. Otherwise each stage's `own_count` is
    /// already the maximum across all stages sharing that slot.
    pub(crate) fn needs_extents<'a>(plans: impl IntoIterator<Item = &'a TablePlan>) -> bool {
        let mut seen: Few<(u8, u32, bool), 16> = Few::default();
        for plan in plans {
            for group in &plan.groups {
                let span = group.max_dword / 8;
                let indexed = !group.indexed.is_empty();
                if let Some((_, prev_span, prev_indexed)) =
                    seen.iter().find(|&&(slot, _, _)| slot == group.slot)
                {
                    if *prev_span != span || *prev_indexed || indexed {
                        return true;
                    }
                } else {
                    seen.push((group.slot, span, indexed));
                }
            }
        }
        false
    }
}

impl TableGroup {
    fn snapshot_required(&self, state: &State, compute: bool) -> bool {
        self.has_cbv
            || match state.roots_ref(compute).get(usize::from(self.slot)) {
                Some(&Root::Table(table)) => state.heap_of(table).is_some_and(|heap| {
                    heap.host().is_some_and(|host| self.needs_snapshot(heap, host.count(), table))
                }),
                _ => false,
            }
    }

    fn indexed_descriptor(&self, state: &State, compute: bool, index: &RootIndexedView) -> u32 {
        let constant = state.user_value(compute, index.constant_slot, RootType::Constants, index.constant_dword);
        // Match the shader's wrapping i32 byte offset and shift by five.
        index.byte_offset.wrapping_add(constant << index.shift) / 32
    }

    fn snapshot_count(&self, state: &State, compute: bool) -> u32 {
        self.indexed.iter().map(|index| self.indexed_descriptor(state, compute, index))
            .fold(self.max_dword / 8, u32::max) + 1
    }

    fn entry(&self, descriptor: u32) -> Option<&UsedResource> {
        let i = self
            .by_descriptor
            .binary_search_by_key(&descriptor, |item| item.0)
            .ok()?;
        Some(&self.entries[self.by_descriptor[i].1])
    }

    fn needs_snapshot(&self, heap: &crate::descriptor::Heap, host_count: u32, table: u64) -> bool {
        let index_at = |dword: u32| {
            table
                .checked_add(u64::from(dword) * 4)
                .and_then(|end| heap.index(end))
        };
        match index_at(self.max_dword) {
            Some(i) => i >= host_count,
            None => self
                .entries
                .iter()
                .any(|u| index_at(u.table_offset_dwords).is_some_and(|i| i >= host_count)),
        }
    }
}

/// A root argument as the title set it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum Root {
    #[default]
    None,
    /// A descriptor table's first descriptor (an address in a heap).
    Table(u64),
    Constants(Vec<u32>),
    /// A root view's GPU address.
    View(u64),
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct VertexView {
    address: u64,
    size: u32,
    stride: u32,
}

#[cfg(any(windows, test))]
fn rectangle_vertex_bounds(v: VertexView, count: u32, first: u32) -> Option<(u64, u64, u32)> {
    let stride = u64::from(v.stride);
    let offset = u64::from(first).checked_mul(stride)?;
    let from = v.address.checked_add(offset)?;
    let end = (u64::from(first) + u64::from(count)).checked_mul(stride)?;
    let src_bytes = u64::from(count / 3).checked_mul(3)?.checked_mul(stride)?;
    from.checked_add(src_bytes)?;
    if v.address == 0 || stride == 0 || end > u64::from(v.size) {
        return None;
    }
    let dst_bytes = u32::try_from(u64::from(count / 3).checked_mul(6)?.checked_mul(stride)?).ok()?;
    Some((from, src_bytes, dst_bytes))
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct IndexView {
    address: u64,
    size: u32,
    format: u32,
}

/// Host states of a depth target, and of a texture shaders read.
const DEPTH_WRITE: u32 = 0x10;
const DEPTH_READ: u32 = 0x20;
const SHADER_RESOURCE: u32 = 0x40 | 0x80;

thread_local! {
    /// While a draw is prepared (`State::bind`, then its targets' states):
    /// the depth target the draw only tests (0: none, or one it writes),
    /// and whether a view its shaders read is of that same texture.
    static TESTED_DEPTH: std::cell::Cell<(usize, bool)> =
        const { std::cell::Cell::new((0, false)) };
    /// While a stage's tables are walked (`State::tables`): whether that
    /// stage's shader can store to buffers (`Translated::stores`).
    static STORES: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
    /// While `State::early_textures` runs the texture pass: the
    /// milliseconds and the bytes that run may take, in place of the
    /// pass's own per frame.
    static PASS_BUDGET: std::cell::Cell<Option<(u64, u64, bool)>> = const { std::cell::Cell::new(None) };
}

/// The milliseconds of every frame the pass that uploads textures picked
/// by index takes before a shader that picks by index has asked for it
/// (`VICTORY_EARLY_TEXTURES_MS`, 12; 0: never, as before), and the
/// milliseconds it may take just before a draw of the title's decoration
/// bake (`VICTORY_BAKE_TEXTURES_MS`, 1500; 0: nothing special).
///
/// The pass ran only from the first world frame on, where it met some
/// 24,000 slots at once and needed 60-80 frames for them. The title bakes
/// its characters' skin and decorations into textures of its own while it
/// loads, 159-1,165 frames before that (runs 156-174), with a pixel shader
/// that picks its sources by index: whatever was not on the card then was
/// baked as nothing, once, for the run. On the console a texture is there
/// when its bytes are.
fn early_budgets() -> (u64, u64) {
    static MS: std::sync::OnceLock<(u64, u64)> = std::sync::OnceLock::new();
    *MS.get_or_init(|| {
        let ms = |name: &str, default: u64| {
            std::env::var(name).ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(default)
        };
        (ms("VICTORY_EARLY_TEXTURES_MS", 12), ms("VICTORY_BAKE_TEXTURES_MS", 1500))
    })
}

/// Whether the flights in the air are settled before a bake reads title
/// memory on the CPU (`VICTORY_BAKE_SETTLE=0`: no).
fn bake_settle() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_BAKE_SETTLE").is_none_or(|v| v != "0"))
}

/// Whether a draw of the title's bake finds the textures it picks by index
/// as title memory has them at that moment (`VICTORY_BAKE_EXACT=0`: as the
/// pass leaves them, as before). The pass looks at a slot whose memory was
/// written or mapped a frame or two later, by when the rest of it has
/// landed, and at one uploaded whole a few frames later again, for a title
/// that fills memory unnoticed: a bake in between took the bytes from before
/// (another texture's), and what it bakes stays: coloured specks all over
/// the waitress's face for the whole diner scene (run n01), none in other
/// runs. So the pass ahead of a bake takes those slots too, and its uploads
/// wait for title memory that is being remapped (`crate::texture` `BAKING`).
fn bake_exact() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_BAKE_EXACT").is_none_or(|v| v != "0"))
}

/// Whether `pipeline` is one of the title's decoration bake pipelines, checked
/// by shader hash at `SetPipelineState` before any host pipeline is compiled
/// (`crate::list::thin` `VICTORY_THIN_BAKE`).
pub(crate) fn bake_pipeline(pipeline: This) -> bool {
    early_budgets().1 > 0
        && crate::pipeline::shaders_any(pipeline, |h| {
            BAKE_PIXEL_SHADERS.contains(&h) || BAKE_GEOMETRY_SHADERS.contains(&h)
        })
}

/// Whether a texture found changed with nothing to tell of it is looked at
/// again in the next frame (`VICTORY_RECHECK_SOON=0`: after four, as
/// before).
fn recheck_soon() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_RECHECK_SOON").is_none_or(|v| v != "0"))
}

/// Frames ahead the pass before a bake takes slots from that are due only
/// then ([`bake_exact`]): those of notices (1 and 2), and the first look again
/// (`RECHECK_FRAMES[0] == 4`), while strictly excluding non-bindless table-slot
/// writes deferred by `TABLED_GRACE` (8 frames) so city mesh tables are not
/// synchronously uploaded during a ped/decoration bake.
const BAKE_AHEAD: [u64; 2] = [4, 2];

/// What [`crate::descriptor::host::HostHeap::texture_news`] said when the
/// pass before a bake last served all there was, plus one (0: it did not):
/// until something is new, the next bakes of the frame need no pass.
static BAKE_SERVED: AtomicU64 = AtomicU64::new(0);

/// Free-threaded wrapper around a reusable upload-only [`HostList`] protected
/// by [`BAKE_UPLOAD`]. D3D12 command allocators, lists, and retained COM
/// resources are free-threaded when externally synchronized.
struct BakeList(HostList);
// SAFETY: accessed exclusively under `BAKE_UPLOAD`'s mutex.
unsafe impl Send for BakeList {}

/// Serializes synchronous one-shot ped/decoration bake uploads across
/// concurrent `VICTORY_THIN=1` recording threads and owns the reusable
/// upload-only host command list.
static BAKE_UPLOAD: std::sync::Mutex<Option<BakeList>> = std::sync::Mutex::new(None);

/// Pending descriptor publications for a synchronous bake upload pass: slots
/// stay on `neutral()` (or their previous compatible view) until the dedicated
/// upload list has finished executing on the host GPU.
struct BakeSync {
    publish: Vec<(u32, u64, u64)>,
    keep: Vec<std::sync::Arc<crate::resource::HostTexture>>,
    /// True if any published slot's host texture is still being uploaded on an
    /// in-flight graphics-queue submission (not `texture::ahead` copy queue and
    /// not `bake_list`), requiring a graphics-queue fence settle before publish.
    needs_gpu_settle: bool,
}

/// The pixel shaders of the title's decoration bake (the title:
/// `PS_BakeDecorations_*`), by the first 16 hex digits of their hash as the
/// frame listings print it. They draw into a 256x256 corner of 2048x2048
/// targets and name no texture in a table.
pub(crate) const BAKE_PIXEL_SHADERS: [&str; 7] = [
    "c0a7fe77b1862e10",
    "0d1575a396dfe513",
    "b7cfd8dda91ebb6b",
    "280967ad158cee0b",
    "fa455c8a3c32577b",
    "d126bcae5d5d8d26",
    "fcee612943c008e0",
];

/// Geometry stages shared by every ped texture compositor / decoration bake
/// permutation (`vertex 089d6271be6650ef` fullscreen-triangle ped baker and
/// `mesh d4111a6e6ea49d91` decoration projection mesh), catching pixel-shader
/// permutations beyond `BAKE_PIXEL_SHADERS`.
pub(crate) const BAKE_GEOMETRY_SHADERS: [&str; 2] = ["089d6271be6650ef", "d4111a6e6ea49d91"];

/// Since the start: early runs of the texture pass, and those of them
/// made for a bake draw.
pub(crate) static EARLY_TEXTURE_PASSES: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

/// Whether a buffer range a shader names through an unordered access view
/// is given to shaders as written (snapshot before the submission, compare
/// and write back after) only if that shader's code can store to buffers.
/// The title binds buffers its shaders only read through such views, and
/// every range declared costs a snapshot and a compare of its bytes: 3.97
/// GB a frame in 31 submissions, 0.49 s of snapshots and 0.28 s of
/// comparing (run 28). On by default; `VICTORY_WRITE_SKIP=0` declares
/// every such range, as before.
fn write_skip() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_WRITE_SKIP").is_none_or(|v| v != "0"))
}

/// A run of indirect records clamped in one pass ([`windows`]): the host
/// copy they came from (its number), their kind and stride, the offset of
/// the first in that copy, how many, and the list's scratch buffer that
/// holds them clamped, record `i` at `i * step`.
#[derive(Clone)]
struct Window {
    copy: u64,
    kind: u32,
    stride: u32,
    /// How far apart the records are in the copy, and in the scratch
    /// buffer: what the title walks them by ([`windows`]).
    step: u32,
    base: u64,
    records: u32,
    scratch: ID3D12Resource,
}

/// The most records clamped in one pass ([`windows`]).
const WINDOW_MOST: u64 = 64;

/// Whether indirect draws that read record after record of one argument
/// buffer are clamped a window at a time (`VICTORY_INDIRECT_WINDOW=1`; off
/// by default).
///
/// The title issues its mesh draws one record per call, each from the next
/// slot of the same argument buffer: 3,460 a frame in gameplay, and before
/// each our clamp ran as a compute dispatch of its own between two waits,
/// so the card went from drawing to compute and back for every record. In
/// the timing run of the lit scene (run 79) a shadow draw of next to
/// nothing cost 14-16 microseconds, 4,126 records a frame.
///
/// With the switch, when a draw asks for a record a short step after the
/// one drawn before, the clamp takes that record and the ones that step
/// apart after it (16, then twice as many each time, [`WINDOW_MOST`] at
/// most, never past the buffer) into
/// the list's scratch buffer in one pass, and the draws that follow read
/// their record there with no pass of ours and no barrier (the scratch
/// buffer stays readable as arguments until the next clamp), until one of
/// these: a compute
/// dispatch, a direct draw, an indirect call with a count buffer or more
/// than one record, a draw whose shaders can store to buffers, a record
/// outside the window, another host list.
///
/// The step is the one the title is seen to take, not the stride its
/// command signature names: it draws one record a call, for which the
/// stride means nothing, and the title names 12 bytes (the three
/// words of a mesh dispatch) for records it keeps 32 bytes apart (2,173 of
/// a frame's 3,349 mesh records in run 87's listed frame; 283 are 16
/// apart, which ends a window). Walked by the named stride the window
/// never opened: run 87, with the switch, still clamped 5,068 records a
/// frame one at a time.
///
/// What it costs the guard against garbage records: nothing against a
/// hang (every record is bounded as before and charged to the list's
/// budget as before), but the budget is charged when a window is clamped,
/// so also for records of the window's tail that are never drawn. Those
/// hold garbage in this title (slots of all ones: run 93 spent lists'
/// budgets on them and emptied the draws after), so in a window a record
/// that asks for more than can run is left empty and charges nothing
/// (`crate::indirect::bound_ahead`); a tail record that looks real is
/// charged what it asks, a few thousand of 2^27. And arguments the title's CPU side changes are seen as
/// before, at the next submission.
fn windows() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_INDIRECT_WINDOW").is_some_and(|v| v == "1"))
}

/// Whether indirect executions whose arguments or count lie in title memory
/// the card reads in place (renderer port 1, `VICTORY_PORT_CONSTANTS=1`) are
/// clamped alone, right before they run (`VICTORY_PORT_CONSTANTS_ORDER`; `=0`:
/// in batches and windows as any other).
///
/// A batch or a window clamps records ahead: in the pass recorded where it
/// was opened, before the commands between it and the execution that reads
/// the record. For a host copy that is fine, its bytes are the title's of
/// the submission. Where the card reads the title's memory in place, the
/// records the title's culling passes write between the two are read before
/// they are written: the execution draws the records of an earlier frame,
/// or none. With port 1 on, palms and trees in the boat mission's cutscene
/// were missing for runs of frames while the camera moved (runs pop-5,
/// pop-11 to pop-13), and with ports 1 and 5 off they were not (pop-10;
/// POPIN.md).
fn in_place_order() -> bool {
    crate::toggled!("VICTORY_PORT_CONSTANTS_ORDER")
}

/// With [`in_place_order`]: such executions never in a batch (unset or
/// `VICTORY_PORT_CONSTANTS_ORDER_ALONE=1`: the palms stayed in every frame,
/// run pop-14). `=0`: in a batch opened after the last shader that may
/// write buffers; not enough, the palms still came and went (run pop-15).
fn in_place_alone() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PORT_CONSTANTS_ORDER_ALONE").is_none_or(|v| v != "0"))
}

/// Since the last line: indirect executions with arguments in place, those
/// clamped alone for it, and the 1 MiB ranges they came from (diagnostics).
static IN_PLACE_INDIRECT: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static IN_PLACE_RANGES: std::sync::Mutex<std::collections::BTreeMap<u64, [u64; 3]>> = std::sync::Mutex::new(std::collections::BTreeMap::new());

/// An indirect execution of `kind` with its arguments at `arguments` in place.
fn in_place_indirect(arguments: u64, kind: u32) {
    IN_PLACE_INDIRECT[0].fetch_add(1, Ordering::Relaxed);
    IN_PLACE_INDIRECT[1].fetch_add(u64::from(in_place_order()), Ordering::Relaxed);
    let slot = match kind {
        2 => 1,
        10 => 2,
        _ => 0,
    };
    let mut ranges = IN_PLACE_RANGES.lock().unwrap_or_else(|e| e.into_inner());
    ranges.entry(arguments >> 20).or_default()[slot] += 1;
}

/// With the frame line: indirect executions with arguments in place per
/// frame over `frames`, and the ranges most of them came from.
pub(crate) fn in_place_indirect_line(frames: f64) {
    let [all, alone] = [0, 1].map(|i| IN_PLACE_INDIRECT[i].swap(0, Ordering::Relaxed));
    if all == 0 {
        return;
    }
    let ranges = std::mem::take(&mut *IN_PLACE_RANGES.lock().unwrap_or_else(|e| e.into_inner()));
    let mut by: Vec<(u64, [u64; 3])> = ranges.into_iter().collect();
    by.sort_by_key(|(_, n)| std::cmp::Reverse(n.iter().sum::<u64>()));
    let top: Vec<String> = by
        .iter()
        .take(6)
        .map(|(mb, n)| format!("{:#x}+1MiB: {:.0} draws {:.0} dispatches {:.0} mesh", mb << 20, n[0] as f64 / frames, n[1] as f64 / frames, n[2] as f64 / frames))
        .collect();
    tracing::info!(
        "renderer port 1: indirect executions with arguments or count in place per frame: {:.0}, of them {:.0} clamped after every shader write before them (VICTORY_PORT_CONSTANTS_ORDER); from {} ranges of 1 MiB, the busiest: {}",
        all as f64 / frames,
        alone as f64 / frames,
        by.len(),
        top.join("; ")
    );
}

/// Whether indirect executions of one record are clamped in batches
/// (`crate::indirect::batch`; `VICTORY_INDIRECT_BATCH=0`: each on its own,
/// or in windows ([`windows`])).
///
/// A frame of gameplay has 4,809 indirect executions (a capture: 3,523 mesh
/// draws, 948 dispatches, 338 draws), and with the windows still 2,355
/// clamps: each a dispatch between two full waits, with the scratch buffer
/// moved twice. The replayed frame's 84.6 ms are 75.3 ms with the clamps in
/// 133 passes, and 77.7 ms in the 980 of this.
///
/// A batch is opened by the first execution after a point where arguments
/// may have changed, and all executions up to the next such point read
/// theirs from it, each exactly the record it asks for (windows guess which
/// are next, and clamp what they do not know). Arguments in buffers change
/// by dispatches and by draws whose shaders store to buffers; those end the
/// batch, so the record an execution reads is clamped after all that was
/// recorded before it, and the pass waits for all of it, exactly as the
/// clamp of its own did. Between two executions of a batch is no wait of
/// ours: there is nothing between them to wait for but draws that store to
/// no buffer.
///
/// `VICTORY_INDIRECT_BATCH=2`: a dispatch does not end the batch before the
/// title waits for it (a barrier, or a pipeline sync) or draws: what a
/// dispatch writes is not there for a later command without a wait, and
/// dispatches the title runs side by side (its tile classes, up to 92 at a
/// time) are not held up by waits of ours. Off: whether the title has ways
/// to wait that do not pass through its lists' methods is not known.
///
/// `VICTORY_INDIRECT_BATCH=3`: as 2, but neither the title's waits nor its
/// draws end the batch: an execution whose record lies in a range shaders
/// were declared to write since the pass ([`HostList::batch_written`])
/// opens a new one. After a shader that stores by address (it may write
/// anywhere) the batch ends as with 2.
fn batches() -> u8 {
    static ON: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *ON.get_or_init(|| match std::env::var("VICTORY_INDIRECT_BATCH").as_deref() {
        Ok("0") => 0,
        Ok("2") => 2,
        Ok("3") => 3,
        _ => 1,
    })
}

/// Whether a full wait (a title barrier on buffers, a pipeline sync or
/// barrier group, the wait before a clamp or a batch of clamps) is left out
/// when nothing that writes was recorded in the list since the last one
/// (`VICTORY_QUIET_WAITS=1`; off by default).
///
/// Every barrier group and clamp pass is a wait for every earlier shader
/// write, where the card drains its work. The title waits after each of its
/// compute passes, often two or three times in a row with nothing between,
/// and a batch opened after a title wait waits again. What writes: dispatches,
/// draws whose shaders store to buffers or textures, copies, clears and
/// resolves. Draws that only write render targets and depth are not waited
/// for by these (their textures move state at use). The first wait in each
/// host list is always kept.
pub(crate) fn quiet_waits() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_QUIET_WAITS").is_some_and(|v| v == "1"))
}

/// The records clamped by the pass opened last ([`batches`]).
struct Batch {
    table: crate::indirect::batch::Table,
    scratch: ID3D12Resource,
    /// Dispatches since, which may have written arguments
    /// (`VICTORY_INDIRECT_BATCH=2`).
    wrote: bool,
    /// A shader since that stores by address (`VICTORY_INDIRECT_BATCH=3`).
    anywhere: bool,
}

/// The host copies arguments were read from last: what a batch opens with,
/// as the executions after the first may read theirs from another one.
static ARGUMENT_COPIES: std::sync::Mutex<Vec<std::sync::Weak<crate::shadow::Shadow>>> = std::sync::Mutex::new(Vec::new());

/// [`ARGUMENT_COPIES`] that live, and `first` put in front of them.
fn argument_copies(first: &std::sync::Arc<crate::shadow::Shadow>) -> Vec<(u64, ID3D12Resource)> {
    let mut copies = ARGUMENT_COPIES.lock().unwrap_or_else(|e| e.into_inner());
    let live: Vec<_> = copies.iter().filter_map(std::sync::Weak::upgrade).filter(|s| s.id() != first.id()).collect();
    *copies = std::iter::once(first)
        .chain(&live)
        .take(crate::indirect::batch::SOURCES)
        .map(std::sync::Arc::downgrade)
        .collect();
    live.iter().map(|s| (s.id(), s.buffer.clone())).collect()
}

/// What one title list has set, and what its host list was last given.
#[derive(Default)]
pub(crate) struct State {
    pipeline: usize,
    /// View heap, sampler heap.
    heaps: [usize; 2],
    graphics: Vec<Root>,
    compute: Vec<Root>,
    vertex: [VertexView; 32],
    index: IndexView,
    /// Bound render target and depth resources, for their host states.
    targets: Vec<usize>,
    depth: usize,
    /// The host state the bound depth view needs ([`depth_state`]).
    depth_state: u32,
    /// The title's primitive topology (the host's may differ).
    topology: u32,
    /// What the title set that goes straight onto the host list, kept for
    /// the host list that continues this one after a cut ([`State::replay`]):
    /// whether a topology was set, the render target and depth handles, the
    /// viewports, the scissors, the blend factor and the stencil reference.
    topology_set: bool,
    target_handles: Vec<u64>,
    depth_handle: u64,
    targets_set: bool,
    /// The render target views and the depth view the host list has, once
    /// it has any ([`State::set_targets`]): per view the host texture (0:
    /// a null view) and what its descriptor says.
    host_targets: Option<([TargetKey; 8], u8, Option<TargetKey>)>,
    viewports: Vec<D3D12_VIEWPORT>,
    scissors: Vec<RECT>,
    /// Tracks whether HUD draws belong to the radar stencil group (`hud_layout`).
    hud_radar_group: u8,
    /// Scratch buffer for HUD-mapped scissor rects, reused across draws (`hud_layout`).
    hud_scissors: Vec<RECT>,
    blend: Option<[f32; 4]>,
    stencil: Option<u32>,
    depth_bounds: Option<[f32; 2]>,
    /// The indirect records clamped last, if later draws may still read
    /// them ([`windows`]).
    window: Option<Window>,
    /// The records clamped in a batch, if later executions may still read
    /// them ([`batches`]).
    batch: Option<Batch>,
    /// Nothing that writes through shaders, copies or clears was recorded
    /// in this host list since its last full wait ([`quiet_waits`]).
    quiet: bool,
    /// A graphics draw whose shaders can store to buffers ran since the last
    /// sync/barrier (used to narrow indirect clamp `SyncBefore` to `COMPUTE_SHADING`
    /// when only compute dispatches wrote argument buffers).
    graphics_stored: bool,
    /// The user data bound last, of the last stage that has some (for the
    /// report of a removed device, `crate::host::indirects`).
    #[cfg(feature = "diagnostics")]
    user: Vec<u32>,
    /// The tables the last bind made afresh for a program the stand-in for
    /// the indirect light follows (`crate::ambient`): root parameter, bytes
    /// into the view heap.
    ambient_tables: Vec<(u8, u32)>,
    /// What the host list has: pipeline, root signature, heaps.
    host_pipeline: usize,
    /// Small MRU ring of COM `ID3D12PipelineState` raw pointers already kept by
    /// this `HostList` via `list.bind_pipeline`, skipping its `deferred` mutex
    /// on repeated PSO switches within the same list.
    bound_psos: [usize; 16],
    bound_pso_next: u8,
    /// Graphics, compute.
    host_roots: [usize; 2],
    host_heaps: [usize; 2],
    host_heaps_set: bool,
    /// Bound host vertex-buffer slots matching `self.vertex` at `host_vb_epoch`.
    host_vb_mask: u32,
    host_vb_epoch: u64,
    /// Epoch at which `self.index` was bound on the host list (0: unbound/dirty).
    host_ib_epoch: u64,
    /// List epoch and depth target state at which `self.targets` and `self.depth`
    /// were last verified in `RENDER_TARGET` / depth state by `prepare_for_pipeline`.
    host_targets_ready_epoch: u64,
    host_depth_ready_state: u32,
    /// Root descriptors / descriptor tables currently bound per bind point
    /// (0 = graphics, 1 = compute), indexed by root parameter `< 32`:
    /// `host_root_kind` is 0 = unset, 1 = CBV, 2 = SRV, 3 = UAV, 4 = Table.
    host_root_kind: [[u8; 32]; 2],
    host_root_gpu: [[u64; 32]; 2],
    /// Root 32-bit constant parameters currently bound per bind point
    /// (0 = graphics, 1 = compute); up to 4 inline stage slots, cleared on
    /// root signature change or replay.
    host_root_consts: [[RootConstSlot; 4]; 2],
    /// Cached `root_view(list, address, srv)` GPU addresses for `root_view_epoch`:
    /// `(address | (u64::from(srv) << 63)) -> gpu`.
    root_views: std::collections::HashMap<u64, u64, std::hash::BuildHasherDefault<crate::host::AddressHash>>,
    root_view_epoch: u64,
    /// Lowest address already refreshed to the end of each `Shadow` in this
    /// list epoch (`VICTORY_ROOT_TAILS=1`, `shadow_ptr -> (epoch, low_addr)`).
    root_tails: std::collections::HashMap<usize, (u64, u64), std::hash::BuildHasherDefault<crate::host::AddressHash>>,
    /// Tables made afresh in this list: (table, slot count, contents) → first
    /// dynamic slot.
    fresh_tables: std::collections::HashMap<(u64, u32, u64), FreshTable, std::hash::BuildHasherDefault<crate::host::AddressHash>>,
    /// With [`table_dedupe`]: tables made afresh in this list by (title heap,
    /// slot count, contents) → (first dynamic slot, title table address), so a
    /// table of identical records at another address reuses those slots.
    fresh_by_content: std::collections::HashMap<(usize, u32, u64), (u32, u64), std::hash::BuildHasherDefault<crate::host::AddressHash>>,
    /// The dynamic slots the list holds: title heap, first, count; given
    /// back when the list has run, is reset or released.
    dynamic: Vec<(usize, u32, u32)>,
    /// Per-list bump slab of private dynamic descriptor slots:
    /// `(title_heap, next_slot, remaining, dynamic_entry_idx)` so private CBV
    /// tables and 1-slot root SRVs/UAVs allocate lock-free without fragmenting
    /// `HostHeap::next`. Unused tail is returned immediately on `Close` via
    /// [`State::trim_slab`].
    slab: Option<(usize, u32, u32, usize)>,
    /// Next slab chunk size for this list (`64 -> 128 -> 256 -> 512`).
    slab_next: u32,
    /// Cached per-list metadata SRV GPU addresses `(list_ptr, reset_gen, view_heap)`
    /// avoiding `list.first_use` (`deferred` mutex) on every draw for
    /// `SLOT_STRIDES`, `SLOT_TABLE_STRIDES`, and `SLOT_VIEW_ADDRESSES`.
    host_meta_key: (usize, u64, usize),
    host_strides_gpu: u64,
    host_table_strides_gpu: u64,
    host_addresses_gpu: u64,
    /// Cross-list shared dynamic tables held by this list (`VICTORY_SHARED_TABLES=1`):
    /// `(title heap, host heap id, first dynamic slot)`.
    shared: Vec<(usize, u64, u32)>,
    /// Root SRVs bound as one-view tables in this list: (title heap, title
    /// address; 0 for none) → dynamic slot, and the host copy the slot
    /// shows: later draws of the list bring that one up to date, whatever
    /// copy the address would find by then (`shadow.rs` `tails`).
    root_srv_slots: std::collections::HashMap<(usize, u64), RootSlot, std::hash::BuildHasherDefault<crate::host::AddressHash>>,
    /// Root UAVs bound as one-view tables in this list, likewise.
    root_uav_slots: std::collections::HashMap<(usize, u64), RootSlot, std::hash::BuildHasherDefault<crate::host::AddressHash>>,
    /// The list ran and its dynamic slots were given back.
    tables_gone: bool,
    /// This recording, for [`crate::descriptor::host::HostHeap::make_listed`]
    /// (0: it has none yet).
    recording: u64,
    /// See [`State::rebinds`].
    rebinds: [u64; 2],
}

impl Drop for State {
    fn drop(&mut self) {
        self.slab = None;
        if !self.dynamic.is_empty() {
            crate::descriptor::release_dynamic_many(&self.dynamic);
        }
        for (heap, id, first) in self.shared.drain(..) {
            SharedTables::let_go(heap, id, first);
        }
    }
}

const ROOT_CBV: u8 = 1;
const ROOT_SRV: u8 = 2;
const ROOT_UAV: u8 = 3;
const ROOT_TABLE: u8 = 4;

#[derive(Clone, Copy)]
struct RootConstSlot {
    param: u32,
    len: u8,
    values: [u32; 64],
}

impl Default for RootConstSlot {
    fn default() -> Self {
        Self {
            param: 0,
            len: 0,
            values: [0; 64],
        }
    }
}

fn bind_cache() -> bool {
    static CACHE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CACHE.get_or_init(|| std::env::var("VICTORY_BIND_CACHE").map_or(true, |v| v != "0"))
}

impl State {
    /// Returns any unused tail of this list's private dynamic descriptor slab
    /// back to its host heap immediately (called at `Close` so in-flight lists
    /// hold zero wasted dynamic slots).
    pub(crate) fn trim_slab(&mut self) {
        if let Some((heap, next, rem, dyn_idx)) = self.slab.take()
            && rem > 0
        {
            if let Some(entry) = self.dynamic.get_mut(dyn_idx)
                && entry.0 == heap
                && entry.2 >= rem
            {
                entry.2 -= rem;
                if entry.2 == 0 {
                    self.dynamic.swap_remove(dyn_idx);
                }
            }
            crate::descriptor::release_dynamic(heap, next, rem);
        }
    }

    /// Allocates `n` consecutive private dynamic descriptor slots owned by this
    /// list (released together in [`State::tables_done`]), bump-allocating
    /// lock-free from a per-list slab to eliminate `HostHeap::next` contention
    /// and 1-slot fragmentation.
    fn take_private_slots(&mut self, heap: usize, host: &crate::descriptor::host::HostHeap, n: u32) -> Option<u32> {
        if n == 0 {
            return None;
        }
        if let Some((slab_heap, next, rem, dyn_idx)) = self.slab
            && slab_heap == heap
            && rem >= n
        {
            let first = next;
            if rem == n {
                self.slab = None;
            } else {
                self.slab = Some((slab_heap, next + n, rem - n, dyn_idx));
            }
            return Some(first);
        }
        // Only sub-allocate via slabs for small/medium requests while ample
        // dynamic headroom exists; under high slot pressure fall back to
        // exact-size allocation so no unused tail is held.
        const MAX_SLAB_REQ: u32 = 128;
        const SLAB_FREE_HEADROOM: u32 = 16_384;
        if n <= MAX_SLAB_REQ {
            // Release any leftover tail from the old slab before requesting a new one.
            self.trim_slab();
            let want = self.slab_next.clamp(64, 512).max(n.next_power_of_two().min(512));
            if host.dynamic_free() >= want + SLAB_FREE_HEADROOM
                && let Some(base) = host.dynamic_try(want)
            {
                let dyn_idx = self.dynamic.len();
                self.dynamic.push((heap, base, want));
                self.slab_next = (want * 2).min(512);
                if want > n {
                    self.slab = Some((heap, base + n, want - n, dyn_idx));
                }
                return Some(base);
            }
        }
        if let Some(first) = host.dynamic_try(n) {
            self.dynamic.push((heap, first, n));
            return Some(first);
        }
        self.trim_slab();
        let first = take_dynamic_slots(heap, host, n)?;
        self.dynamic.push((heap, first, n));
        Some(first)
    }

    /// The list's submission has run (submissions are waited for): the
    /// dynamic slots its tables were made in are given back, not kept
    /// until the title resets the list. A frame of the opening cutscene
    /// asks for 12,500 tables; held until the resets they ran the 131,072
    /// slots out, and up to 4,900 draws a frame went without their tables.
    /// shortcut: a list the title runs a second time without a reset then
    /// reads slots others may have taken (logged once).
    pub(crate) fn tables_done(&mut self) {
        self.slab = None;
        self.slab_next = 0;
        if self.tables_gone && self.dynamic.is_empty() && self.shared.is_empty() {
            return;
        }
        if self.tables_gone {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| tracing::warn!("a list ran again after its descriptor tables were given back"));
        }
        if !self.dynamic.is_empty() {
            crate::descriptor::release_dynamic_many(&self.dynamic);
            self.dynamic.clear();
        }
        if !self.shared.is_empty() {
            for (heap, id, first) in self.shared.drain(..) {
                SharedTables::let_go(heap, id, first);
            }
        }
        self.fresh_tables.clear();
        self.fresh_by_content.clear();
        self.root_tails.clear();
        self.recording = 0;
        self.root_srv_slots.clear();
        self.root_uav_slots.clear();
        self.tables_gone = true;
    }
}

/// An experiment on the title's scissor rectangles (`VICTORY_SCISSOR_TEST=full`):
/// they are all widened to the whole target. The title's room at
/// the start of the prologue lost its walls in five runs of seven, and in
/// those runs the player's body and the world outside were cut by one
/// rectangle around the window (run 85, frame 2046): one run with this on
/// says whether the walls are drawn and cut away by such a rectangle, or
/// not drawn at all. Off by default: a rectangle the title sets is part of
/// its picture.
fn scissor_test() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_SCISSOR_TEST").as_deref() == Ok("full"))
}

/// An experiment on mesh draws (`VICTORY_MESH_TEST`): 1 for `skip` (none
/// is issued), 2 for `scissor` (each runs its shaders but rasterises one
/// pixel), 0 otherwise. It tells a card hung by a mesh shader from one hung
/// by what the shader's triangles cover.
fn mesh_test() -> u8 {
    static ON: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *ON.get_or_init(|| match std::env::var("VICTORY_MESH_TEST").as_deref() {
        Ok("skip") => 1,
        Ok("scissor") => 2,
        _ => 0,
    })
}

/// `VICTORY_MESH_TEST=keep:<hex digits>[:<hex digits>]`: only the mesh
/// draws whose mesh shader's hash ends in one of the first digits (and
/// whose digit before it is one of the second, if given) are issued: a
/// search for the shaders that stop the card.
fn mesh_kept(pipeline: usize) -> bool {
    static KEEP: std::sync::OnceLock<Option<(String, String)>> = std::sync::OnceLock::new();
    let Some((last, before)) = KEEP.get_or_init(|| {
        let value = std::env::var("VICTORY_MESH_TEST").ok()?;
        let mut parts = value.strip_prefix("keep:")?.split(':');
        Some((parts.next()?.to_owned(), parts.next().unwrap_or("").to_owned()))
    }) else {
        return true;
    };
    let Some(p) = crate::pipeline::host_pipeline(pipeline as This) else {
        return true;
    };
    let Some(at) = p.name.find("mesh ") else {
        return true;
    };
    let hash = p.name[at + 5..].as_bytes();
    if hash.len() < 16 {
        return true;
    }
    last.as_bytes().contains(&hash[15]) && (before.is_empty() || before.as_bytes().contains(&hash[14]))
}

/// Draws recorded on the host GPU since the last frame line.
static DRAWN: AtomicU64 = AtomicU64::new(0);

/// Draws run on the host so far.
pub(crate) fn drawn() -> u64 {
    DRAWN.load(Ordering::Relaxed)
}

/// The draws traced since the last present (diagnostics builds, with
/// debug logging for this module): logged when the frame comes out black.
#[cfg(feature = "diagnostics")]
static FRAME: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// The draws traced since the last call.
#[cfg(feature = "diagnostics")]
pub(crate) fn take_frame() -> Vec<String> {
    std::mem::take(&mut *FRAME.lock().unwrap_or_else(|e| e.into_inner()))
}

/// The draws dropped since [`take_dropped`].
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
pub(crate) fn dropped_now() -> u64 {
    DROPPED.load(Ordering::Relaxed)
}

/// Draws, mesh dispatches and dispatches recorded but not run on the host
/// (no host pipeline) since the last call.
pub(crate) fn take_dropped() -> u64 {
    DROPPED.swap(0, Ordering::Relaxed)
}
/// A root SRV's dynamic slot in a list, and the host copy it shows.
type RootSlot = (u32, Option<std::sync::Arc<crate::shadow::Shadow>>);

/// Buffer views of the heap whose slot showed another host buffer than
/// the copy the pass brought up to date for them, since the start
/// (diagnostics; for the memory line). It stays 0 while the pass and the
/// slots agree; with `VICTORY_VIEW_EXTENT=0` it counts the views that were
/// read stale.
#[cfg(feature = "diagnostics")]
pub(crate) static HEAP_VIEWS_ELSEWHERE: AtomicU64 = AtomicU64::new(0);
/// Passes over the view heap's buffer views for shaders that pick them by
/// index ([`State::heap_buffers`]), and the microseconds they took.
pub(crate) static HEAP_BUFFER_PASSES: AtomicU64 = AtomicU64::new(0);
pub(crate) static HEAP_BUFFER_MICROS: AtomicU64 = AtomicU64::new(0);
/// Of the passes, nanoseconds since the last frame line: looking at slots,
/// the spans and refreshes of their copies, the texture side.
pub(crate) static HEAP_SPLIT: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Passes after which every buffer slot of the heap was looked at again.
const HEAP_ROUND: u64 = 16;

/// Whether the slots looked at again for no write are a part of them at
/// every pass, each slot at every sixteenth (`VICTORY_HEAP_SPREAD=0`: all of
/// them at every sixteenth pass, as before).
///
/// All at once was some 115 ms on a thread that records the frame, every
/// sixteenth frame (72,000 slots; run record-1: 11 ms a pass in the lines
/// without such a pass, 22 in those of ten frames with one). A slot is
/// looked at as often as before.
fn heap_spread() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HEAP_SPREAD").is_none_or(|v| v != "0"))
}

/// The host copy and range the buffer view of each of a heap's slots reads
/// ([`State::heap_buffers`]), by slot.
struct HeapRanges<T> {
    /// Index into `dense` per slot (`u32::MAX` = empty).
    index: Vec<u32>,
    /// Tightly packed `(slot, (T, from, to))` for active slots only.
    dense: Vec<(u32, (T, u64, u64))>,
}

impl<T> Default for HeapRanges<T> {
    fn default() -> Self {
        Self {
            index: Vec::new(),
            dense: Vec::new(),
        }
    }
}

/// Descriptor-derived references belong to the heap that produced them.
#[derive(Default)]
pub(crate) struct BufferSweep {
    passes: u64,
    ranges: HeapRanges<std::sync::Arc<crate::shadow::Shadow>>,
    // Last refresh frame and covered interval for throttled, unwatched copies.
    unwatched: std::collections::HashMap<u64, (u64, u64, u64)>,
    last_spans: usize,
}

impl<T> HeapRanges<T> {
    fn clear(&mut self) {
        self.index.fill(u32::MAX);
        self.dense.clear();
    }

    fn remove(&mut self, slot: usize) {
        if slot >= self.index.len() {
            return;
        }
        let idx = self.index[slot];
        if idx == u32::MAX {
            return;
        }
        self.index[slot] = u32::MAX;
        let idx = idx as usize;
        self.dense.swap_remove(idx);
        if let Some((moved_slot, _)) = self.dense.get(idx) {
            self.index[*moved_slot as usize] = idx as u32;
        }
    }

    fn set(&mut self, slot: u32, range: Option<(T, u64, u64)>) {
        let slot_idx = slot as usize;
        let Some(range) = range else {
            self.remove(slot_idx);
            return;
        };
        if slot_idx >= self.index.len() {
            self.index.resize(slot_idx + 1, u32::MAX);
        }
        let idx = self.index[slot_idx];
        if idx == u32::MAX {
            self.index[slot_idx] = self.dense.len() as u32;
            self.dense.push((slot, range));
        } else {
            self.dense[idx as usize].1 = range;
        }
    }

    /// Forgets the slots of one of `parts` parts
    /// (`HostHeap::buffer_slots_of`).
    fn forget_part(&mut self, part: u32, parts: u32) {
        let mut slot = part as usize;
        let step = parts as usize;
        while slot < self.index.len() {
            self.remove(slot);
            slot += step;
        }
    }

    fn ranges(&self) -> impl Iterator<Item = &(T, u64, u64)> {
        self.dense.iter().map(|(_, r)| r)
    }

    #[cfg(test)]
    fn is_none(&self, slot: u32) -> bool {
        self.index.get(slot as usize).is_none_or(|&idx| idx == u32::MAX)
    }
}

#[cfg(test)]
mod heap_range_tests {
    use super::{HEAP_ROUND, HeapRanges};

    /// Round by round every slot is looked at again once, whatever was
    /// written between, and what a slot holds is what was found last.
    #[test]
    fn every_slot_is_looked_at_again_in_a_round() {
        const SLOTS: u32 = 1000;
        let mut ranges = HeapRanges::default();
        ranges.set(7, None);
        assert_eq!(ranges.ranges().count(), 0);
        for slot in (0..SLOTS).step_by(3) {
            ranges.set(slot, Some(((), 0, 1)));
        }
        let parts = HEAP_ROUND as u32;
        for pass in 1..=HEAP_ROUND {
            let part = (pass % HEAP_ROUND) as u32;
            ranges.forget_part(part, parts);
            for slot in (0..SLOTS).step_by(3).filter(|slot| slot % parts == part) {
                assert!(ranges.is_none(slot), "slot {slot} not forgotten");
                ranges.set(slot, Some(((), pass, pass)));
            }
            assert_eq!(ranges.ranges().count(), SLOTS.div_ceil(3) as usize);
        }
        assert!(ranges.ranges().all(|r| r.1 != 0), "a slot not looked at in a round");
        ranges.set(3, None);
        assert_eq!(ranges.ranges().count(), SLOTS.div_ceil(3) as usize - 1);
    }

    /// The spans of 4,400 copies from the ranges of 72,000 slots, as a pass
    /// makes them, by slot and from the table they were in. Run with
    /// `--ignored --nocapture`.
    #[test]
    #[ignore]
    fn spans_of_a_pass() {
        use std::collections::HashMap;
        use std::sync::Arc;
        let copies: Vec<Arc<u64>> = (0..4400).map(Arc::new).collect();
        let (mut table, mut slots) = (HashMap::new(), HeapRanges::default());
        for slot in 0..72_000u32 {
            let copy = &copies[slot as usize * 7919 % 4400];
            table.insert(slot, (copy.clone(), u64::from(slot), u64::from(slot) + 64));
            slots.set(slot, Some((copy.clone(), u64::from(slot), u64::from(slot) + 64)));
        }
        fn join<S: std::hash::BuildHasher + Default>(ranges: &mut dyn Iterator<Item = &(Arc<u64>, u64, u64)>) -> usize {
            let mut spans: HashMap<usize, (Arc<u64>, u64, u64), S> = HashMap::default();
            for (copy, from, to) in ranges {
                let span = spans.entry(Arc::as_ptr(copy) as usize).or_insert_with(|| (copy.clone(), *from, *to));
                span.1 = span.1.min(*from);
                span.2 = span.2.max(*to);
            }
            spans.len()
        }
        let best = |f: &mut dyn FnMut() -> usize| {
            (0..30)
                .map(|_| {
                    let t = std::time::Instant::now();
                    assert_eq!(f(), 4400);
                    t.elapsed().as_secs_f64() * 1e3
                })
                .fold(f64::MAX, f64::min)
        };
        println!(
            "{:.2} ms from the table, {:.2} ms by slot",
            best(&mut || join::<std::hash::RandomState>(&mut table.values())),
            best(&mut || join::<std::hash::BuildHasherDefault<crate::host::AddressHash>>(&mut slots.ranges())),
        );
    }
}

/// Whether the pass over textures picked by index tells the queue what came
/// of its slots a batch at a time ([`Tells`]), and takes what the queue
/// knows of a slot looked at again with the slots due
/// (`HostHeap::texture_slots_due_known`; `VICTORY_QUEUE_BATCH=0`: each told
/// and asked at its turn, a take of the queue's lock each, as before).
fn queue_batch() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_QUEUE_BATCH").is_none_or(|v| v != "0"))
}

/// What the pass over textures picked by index found of its slots, told to
/// the queue [`Tells::BATCH`] slots at a time and when the pass ends
/// (`HostHeap::texture_slots_told`).
struct Tells<'a> {
    host: &'a crate::descriptor::host::HostHeap,
    told: Vec<(u32, u64, crate::descriptor::host::Told)>,
}

impl Tells<'_> {
    const BATCH: usize = 64;

    fn tell(&mut self, index: u32, write: u64, what: crate::descriptor::host::Told) {
        use crate::descriptor::host::Told;
        let host = self.host;
        if !queue_batch() {
            match what {
                Told::Done(again) => host.texture_slot_done(index, write, again),
                Told::Recheck(due, checked) => host.texture_slot_recheck(index, write, due, checked),
                Told::Later(frame, most) => host.texture_slot_later(index, write, frame, most),
                Told::Held(due) => host.texture_slot_held(index, write, due),
            }
            return;
        }
        self.told.push((index, write, what));
        if self.told.len() >= Self::BATCH {
            self.flush();
        }
    }

    fn flush(&mut self) {
        if !self.told.is_empty() {
            self.host.texture_slots_told(&mut self.told);
        }
    }
}

impl Drop for Tells<'_> {
    fn drop(&mut self) {
        self.flush();
    }
}

/// Textures brought up to date for shaders that pick them by index
/// ([`State::heap_textures`]), the bytes of their memory, and the slots
/// still waiting.
pub(crate) static HEAP_TEXTURES: AtomicU64 = AtomicU64::new(0);
pub(crate) static HEAP_TEXTURE_BYTES: AtomicU64 = AtomicU64::new(0);
pub(crate) static HEAP_TEXTURES_WAITING: AtomicU64 = AtomicU64::new(0);
/// Passes that made no texture because the card had no room
/// (`crate::resource::room`), for the memory line.
pub(crate) static HEAP_TEXTURES_FULL: AtomicU64 = AtomicU64::new(0);

/// Textures a pass makes from their small levels for want of room at most
/// (`crate::resource::make_small`; 256 KiB each at most by default).
const SMALL_PER_PASS: u32 = 512;

/// Bytes (whole console layouts) of textures made small that a pass with room
/// lets grow to their levels at most (`crate::resource::grow_small`).
const GROW_PER_PASS: u64 = 64 << 20;

/// Free bytes of the texture pool kept when copies made small grow there with
/// the card short of room (`grow_small`).
const GROW_KEEP_FREE: u64 = 512 << 20;

/// Textures picked by index made in free pieces of the blocks while the
/// card had no room for new ones, since the start.
static HEAP_TEXTURES_IN_FREE_PIECES: AtomicU64 = AtomicU64::new(0);

/// Of those, the ones whose piece was gone when the texture was made: held back.
static HEAP_TEXTURES_IN_FREE_PIECES_MISSED: AtomicU64 = AtomicU64::new(0);

/// Whether a texture picked by index that fits in a free piece of the
/// texture blocks is made while the card has no room
/// (`VICTORY_FILL_FREE_PIECES=0`: not, as before).
fn fill_free_pieces() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_FILL_FREE_PIECES").is_none_or(|v| v != "0"))
}

/// Since the last line: reads of views the title placed, in another format,
/// in the memory of a texture the host writes; those read as views of that
/// texture itself (`crate::resource::alias_view`), and the others (`texture::alias`).
static ALIAS_READS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// With the frame line: [`ALIAS_READS`] per frame over `frames`.
#[allow(dead_code)]
pub(crate) fn alias_reads_line(frames: f64) {
    let [through, copied] = [0, 1].map(|i| ALIAS_READS[i].swap(0, Ordering::Relaxed));
    if through + copied == 0 {
        return;
    }
    tracing::info!(
        "views placed in the memory of textures the host writes, reads per frame: {:.1} of the texture itself in the view's format (VICTORY_ALIAS_VIEW=1), {:.1} of a copy of it",
        through as f64 / frames,
        copied as f64 / frames
    );
}

/// Frames after a whole upload of a texture picked by index at which its
/// memory is looked at again, each counted from the look before.
const RECHECK_FRAMES: [u64; 5] = [4, 12, 40, 120, 400];

fn next_texture_recheck(unchanged_looks: u8, changed_in_place: bool) -> Option<(u8, u64)> {
    let next = usize::from(unchanged_looks) + 1;
    if let Some(&wait) = RECHECK_FRAMES.get(next) {
        Some((next as u8, wait))
    } else {
        changed_in_place.then_some((unchanged_looks, RECHECK_FRAMES[RECHECK_FRAMES.len() - 1]))
    }
}

/// Looks at uploaded textures picked by index that found the memory as it
/// was, and that found it changed (uploaded again), since the start.
pub(crate) static HEAP_TEXTURES_RECHECKED: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

/// Uploads of textures already on the card made while it had no room for
/// new ones, since the start.
pub(crate) static HEAP_TEXTURES_REUPLOADED_FULL: AtomicU64 = AtomicU64::new(0);

/// Whether a pass over the textures picked by index on a full card holds
/// back the slots that need a new host copy (`VICTORY_FULL_CARD_PASS=0`:
/// no, as before: they stay due, each pass looks at the same ones again
/// and stops at the 257th). Held back, such a slot is looked at again
/// after about four seconds or as soon as the card has room, and the pass
/// goes on to the slots behind it: the ones whose host copy exists and
/// only wants bringing up to date, and the ones whose memory went (letting
/// their host copies go is what makes room). What is uploaded while the
/// card has room is the same either way.
fn full_card_pass() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_FULL_CARD_PASS").is_none_or(|v| v != "0"))
}

/// Whether a texture that has its host copy is still brought up to date
/// while the card has no room for new ones (`VICTORY_REUPLOAD_WHEN_FULL=0`:
/// no).
fn reupload_when_full() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_REUPLOAD_WHEN_FULL").is_none_or(|v| v != "0"))
}

/// Whether textures picked by index are looked at again after their upload
/// (`VICTORY_HEAP_RECHECK=0`: no).
fn heap_recheck() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HEAP_RECHECK").is_none_or(|v| v != "0"))
}
/// Times a placed texture's slot was passed over because its memory is not
/// mapped.
pub(crate) static HEAP_TEXTURES_SAME: AtomicU64 = AtomicU64::new(0);
pub(crate) static HEAP_TEXTURES_AWAY: AtomicU64 = AtomicU64::new(0);
/// Slots the pass found up to date already: their texture is uploaded by
/// the draws that read it through a table (it has a staging buffer).
pub(crate) static HEAP_TEXTURES_TABLED: AtomicU64 = AtomicU64::new(0);
/// The queue of textures picked by index at the last pass
/// (`TextureQueue::census`): slots in it, due, waiting for their memory,
/// uploaded in part, and the frames the oldest due one has waited.
pub(crate) static HEAP_TEXTURES_QUEUE: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
/// Since the start: looks at a slot uploaded in part that found no more of
/// its memory mapped; uploads of textures not all mapped; and of those,
/// the ones whose first page was not there (asked by the first page alone,
/// as before, they counted as not there at all).
pub(crate) static HEAP_TEXTURES_PARTLY: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
static DROPPED: AtomicU64 = AtomicU64::new(0);

/// Marks the last traced draw as not run on the host.
#[cfg(feature = "diagnostics")]
fn dropped(pipeline: usize) {
    crate::pipeline::note_drop(pipeline as This);
    if let Some(last) = FRAME.lock().unwrap_or_else(|e| e.into_inner()).last_mut() {
        last.push_str(" DROPPED");
    }
}

/// Dispatches run on the host so far.
static DISPATCHED: AtomicU64 = AtomicU64::new(0);

pub(crate) fn dispatched() -> u64 {
    DISPATCHED.load(Ordering::Relaxed)
}

/// What a render target or depth view of the host is made from: the host
/// texture, and [`crate::descriptor::RtvRecord::key`].
type TargetKey = (usize, (usize, [u32; 7]));

/// The host address of a root view: its buffer's host copy, or for a
/// constant buffer not 256-byte aligned there (the console needs 16) a
/// copy in upload memory.
/// shortcut: a root view has no size; constant buffers are taken as 64 KiB
/// (cut at their buffer's end), other views as all that is left of their
/// buffer. (They were taken as 1 MiB: 1,452 of the 2,021 mesh vertex
/// streams of a cutscene frame reach further, and what lay past the first
/// megabyte was never brought up to date - meshes without bodies, exploded
/// triangles. `VICTORY_ROOT_VIEW_MB` sets a limit again.)
type ViewAddresses = Few<((u8, u32), u64), 8>;

/// Resolve each descriptor once per stage. Use the same address for page
/// preparation and both words bound to the shader, including split pairs.
fn snapshot_view_addresses(
    user_data: &[victory_shader::emit::UserData],
    mut resolve: impl FnMut(u8, u32) -> u64,
) -> ViewAddresses {
    use victory_shader::emit::USER_VIEW_ADDRESS;
    let mut addresses = ViewAddresses::default();
    for u in user_data {
        let RootType::Other(kind) = u.root else { continue };
        if !(USER_VIEW_ADDRESS..=USER_VIEW_ADDRESS + 1).contains(&kind) {
            continue;
        }
        let key = (u.slot, u.dword);
        if !addresses.iter().any(|&(found, _)| found == key) {
            addresses.push((key, resolve(u.slot, u.dword)));
        }
    }
    addresses
}

fn root_view(list: &HostList, address: u64, srv: bool) -> Option<u64> {
    static LIMIT: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let limit = *LIMIT.get_or_init(|| {
        std::env::var("VICTORY_ROOT_VIEW_MB")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map_or(u64::MAX, |mb| mb << 20)
    });
    let (shadow, len) = if srv {
        let shadow = crate::shadow::find(address, 1)?;
        let len = shadow.left(address).min(limit);
        (Some(shadow), len)
    } else {
        match crate::shadow::find_root_cbv(address, 1 << 16)? {
            crate::shadow::RootCbv::Copy(shadow) => {
                let len = shadow.left(address).min(1 << 16);
                (Some(shadow), len)
            }
            crate::shadow::RootCbv::Scratch(len) => (None, len),
        }
    };
    if let Some(shadow) = shadow {
        let gpu = shadow.gpu(address);
        if srv || gpu % 256 == 0 {
            shadow.refresh(list, address, len);
            #[cfg(feature = "diagnostics")]
            crate::book::root(gpu, len);
            return Some(gpu);
        }
    }
    list.fill_scratch(address as *const u8, len)
}

macro_rules! once {
    ($($arg:tt)*) => {{
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!($($arg)*));
    }};
}

fn set(roots: &mut Vec<Root>, slot: u32, root: Root) -> bool {
    let slot = slot as usize;
    if roots.len() <= slot {
        roots.resize(slot + 1, Root::None);
    }
    let changed = roots[slot] != root;
    roots[slot] = root;
    changed
}

/// [`State::rebinds`]'s counts: of root constants, of the rest.
const CONSTANTS: usize = 0;
const OTHERS: usize = 1;

/// The pass over the buffer views of `heap` that shaders pick by index
/// ([`State::heap_buffers`]): their host slots are made, and the host copies
/// they show are to be refreshed.
fn heap_buffer_pass(heap: &crate::descriptor::Heap, host: &crate::descriptor::host::HostHeap, frame: u64) -> Vec<crate::host::aside::Refresh> {
    let started = std::time::Instant::now();
    // Per host heap: the host copy and range each slot's buffer view
    // reads, kept from pass to pass. Only the slots written since the
    // last pass are looked at again (83,000 slots a pass otherwise, 0.1 s
    // at best); all of them every 16 passes, because a view of a
    // released resource goes stale without a write, and a slot written
    // before its memory had a host copy is only made then.
    let mut kept = host.buffer_sweep.lock().unwrap_or_else(|e| e.into_inner());
    let BufferSweep { passes, ranges, unwatched, last_spans } = &mut *kept;
    let changed = host.buffer_changes();
    let all = *passes == 0 || (*passes % HEAP_ROUND == 0 && !heap_spread());
    let slots = if all {
        ranges.clear();
        host.buffer_slots()
    } else if heap_spread() {
        // The written ones, and this pass's part of the others.
        let (part, parts) = ((*passes % HEAP_ROUND) as u32, HEAP_ROUND as u32);
        ranges.forget_part(part, parts);
        let mut slots = host.buffer_slots_of(part, parts);
        slots.extend(changed);
        slots
    } else {
        changed
    };
    *passes += 1;
    // Whether the device was there before the pass: a view that removes
    // it is named below.
    static GONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let alive = !GONE.load(Ordering::Relaxed) && crate::descriptor::host::device_removed().is_none();
    let mut unordered = Vec::new();
    /// The title's heap, for the threads that look.
    struct Shared<'a>(&'a crate::descriptor::Heap);
    // SAFETY: a heap is free-threaded (its methods are called by any thread of
    // the title's), and it lives until all of them have looked.
    unsafe impl Sync for Shared<'_> {}
    impl Shared<'_> {
        fn handle(&self, index: u32) -> Option<u64> {
            self.0.handle(index)
        }
    }
    let heap = Shared(heap);
    // What a slot of the title's shows: its copy and range, and whether it is
    // an unordered view.
    let look = |index: u32| {
        // A draw's table's: the draw brings what it reads up to date.
        if host.copied_tabled(index, frame) {
            return None;
        }
        let view = host.mirror(index, heap.handle(index)?, true)?;
        // The copy the slot shows (`buffer_copy`), not the one the
        // view's range alone would find.
        let (shadow, address, len) = crate::descriptor::host::buffer_copy(&view)?;
        #[cfg(feature = "diagnostics")]
        if host.shows(index, &shadow.buffer) == Some(false) {
            HEAP_VIEWS_ELSEWHERE.fetch_add(1, Ordering::Relaxed);
        }
        let written = crate::picked::on() && view_kind(&view) == Some(ResourceType::Uav);
        Some(((shadow, address, address + len), written))
    };
    // Some slots at a time, on several threads.
    const AT_A_TIME: usize = 256;
    let parts: Vec<&[u32]> = slots.chunks(AT_A_TIME).collect();
    let found: Vec<std::sync::OnceLock<Vec<_>>> = parts.iter().map(|_| Default::default()).collect();
    crate::land::each_view(false, parts.len(), &|n| {
        let looked: Vec<_> = parts[n].iter().map(|&index| (index, look(index))).collect();
        // (After each piece while the device lives: a cheap query.)
        if alive
            && let Some(why) = crate::descriptor::host::device_removed()
            && !GONE.swap(true, Ordering::Relaxed)
        {
            let last: Vec<String> = parts[n]
                .iter()
                .filter_map(|&i| crate::descriptor::view(heap.handle(i)?).map(|v| format!("{i}: {v:?}")))
                .map(|s| s.chars().take(200).collect())
                .collect();
            tracing::error!(why, "the host device went while buffer views of the heap were made; perhaps one of: {last:#?}");
            crate::host::log_removal_context();
        }
        let _ = found[n].set(looked);
    });
    for (index, shows) in found.into_iter().filter_map(std::sync::OnceLock::into_inner).flatten() {
        let range = shows.map(|(range, written)| {
            if written {
                unordered.push(range.clone());
            }
            range
        });
        ranges.set(index, range);
    }
    if crate::picked::on() {
        crate::picked::shown(unordered, all);
    }
    let looked = std::time::Instant::now();
    // Per host copy, the span its picked views cover.
    let mut spans: crate::host::ByCopy<(std::sync::Arc<crate::shadow::Shadow>, u64, u64)> =
        std::collections::HashMap::with_capacity_and_hasher(*last_spans, Default::default());
    let mut views = 0u32;
    for (shadow, from, to) in ranges.ranges() {
        views += 1;
        let key = std::sync::Arc::as_ptr(shadow) as usize;
        let span = spans.entry(key).or_insert_with(|| (shadow.clone(), *from, *to));
        span.1 = span.1.min(*from);
        span.2 = span.2.max(*to);
    }
    *last_spans = spans.len();
    let bytes: u64 = spans.values().map(|s| s.2 - s.1).sum();
    // Memory that is not write-watched is copied whole by every refresh.
    // It was once refreshed only every 120 frames (unmapped pages read
    // one by one cost 14 GB a frame in run 11, before they were
    // remembered): streamed geometry then drew from stale buffers, and
    // the garbage ended runs (the card stopped answering 14-90 frames
    // into the opening cutscene; with every frame it ran on). The pass
    // costs some 30 ms a frame this way.
    static EVERY: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let every = *EVERY.get_or_init(|| {
        std::env::var("VICTORY_UNWATCHED_FRAMES").ok().and_then(|v| v.parse().ok()).unwrap_or(1)
    });
    let mut found = Vec::with_capacity(spans.len());
    let mut next_unwatched = std::collections::HashMap::new();
    for (shadow, from, to) in spans.values() {
        if every > 1 && shadow.unwatched() {
            let id = shadow.id();
            if let Some(&(last, low, high)) = unwatched.get(&id)
                && frame >= last && frame - last < every && low <= *from && *to <= high
            {
                next_unwatched.insert(id, (last, low, high));
                continue;
            }
            next_unwatched.insert(id, (frame, *from, *to));
        }
        found.push((shadow.clone(), *from, (*to).min(*from + shadow.left(*from))));
    }
    *unwatched = next_unwatched;
    drop(kept);
    let refreshed = std::time::Instant::now();
    crate::watch::look_at_holes();
    for (sum, time) in HEAP_SPLIT.iter().zip([looked - started, refreshed - looked]) {
        sum.fetch_add(time.as_nanos() as u64, Ordering::Relaxed);
    }
    static LOGGED: AtomicU64 = AtomicU64::new(0);
    // The first pass and every growth of the set by half.
    let seen = LOGGED.load(Ordering::Relaxed);
    if u64::from(views) > seen + seen / 2 {
        LOGGED.store(u64::from(views), Ordering::Relaxed);
        tracing::info!(
            slots = slots.len(),
            views,
            copies = spans.len(),
            mb = bytes >> 20,
            ms = started.elapsed().as_millis(),
            "buffer views of the heap made ready for shaders that pick them by index"
        );
    }
    found
}

impl State {
    pub(crate) fn reset(&mut self, pipeline: This) {
        *self = State::default();
        self.pipeline = pipeline as usize;
    }

    /// What dropping this state and taking [`State::default`] did, keeping the
    /// capacity of its vectors and maps so a recycled state does not grow them
    /// again every recording (`crate::list::SPARE_STATES`, `VICTORY_STATE_POOL`).
    /// The dynamic descriptor slots and shared tables are given back first, as
    /// [`Drop`] does (the submission path has usually done this already through
    /// [`State::tables_done`]); then every field is reset to its default value,
    /// in declaration order. Unlike [`State::reset`], no allocation is thrown
    /// away: the maps and vectors are cleared, not replaced.
    pub(crate) fn recycle_clear(&mut self) {
        // Give back any descriptor slots still held, as dropping it would.
        self.tables_done();
        self.pipeline = 0;
        self.heaps = [0; 2];
        self.graphics.clear();
        self.compute.clear();
        self.vertex = [VertexView::default(); 32];
        self.index = IndexView::default();
        self.targets.clear();
        self.depth = 0;
        self.depth_state = 0;
        self.topology = 0;
        self.topology_set = false;
        self.target_handles.clear();
        self.depth_handle = 0;
        self.targets_set = false;
        self.host_targets = None;
        self.viewports.clear();
        self.scissors.clear();
        self.hud_radar_group = 0;
        self.hud_scissors.clear();
        self.blend = None;
        self.stencil = None;
        self.depth_bounds = None;
        self.window = None;
        self.batch = None;
        self.quiet = false;
        self.graphics_stored = false;
        #[cfg(feature = "diagnostics")]
        self.user.clear();
        self.ambient_tables.clear();
        self.host_pipeline = 0;
        self.bound_psos = [0; 16];
        self.bound_pso_next = 0;
        self.host_roots = [0; 2];
        self.host_heaps = [0; 2];
        self.host_heaps_set = false;
        self.host_vb_mask = 0;
        self.host_vb_epoch = 0;
        self.host_ib_epoch = 0;
        self.host_targets_ready_epoch = 0;
        self.host_depth_ready_state = 0;
        self.host_root_kind = [[0; 32]; 2];
        self.host_root_gpu = [[0; 32]; 2];
        self.host_root_consts = Default::default();
        self.root_views.clear();
        self.root_view_epoch = 0;
        self.root_tails.clear();
        self.fresh_tables.clear();
        self.fresh_by_content.clear();
        self.dynamic.clear();
        self.slab = None;
        self.slab_next = 0;
        self.host_meta_key = (0, 0, 0);
        self.host_strides_gpu = 0;
        self.host_table_strides_gpu = 0;
        self.host_addresses_gpu = 0;
        self.shared.clear();
        self.root_srv_slots.clear();
        self.root_uav_slots.clear();
        self.tables_gone = false;
        self.recording = 0;
        self.rebinds = [0; 2];
    }

    /// Clears guest and cached host bindings within an open recording
    /// (`ID3D12GraphicsCommandList::ClearState`), retaining dynamic descriptor
    /// allocations and tables needed by previously recorded commands.
    pub(crate) fn clear_state(&mut self, pipeline: This) {
        self.pipeline = pipeline as usize;
        self.heaps = [0; 2];
        self.graphics.clear();
        self.compute.clear();
        self.vertex = Default::default();
        self.index = IndexView::default();
        self.targets.clear();
        self.depth = 0;
        self.depth_state = 0;
        self.topology = 0;
        self.topology_set = false;
        self.target_handles.clear();
        self.depth_handle = 0;
        self.targets_set = false;
        self.host_targets = None;
        self.viewports.clear();
        self.scissors.clear();
        self.hud_radar_group = 0;
        self.hud_scissors.clear();
        self.blend = None;
        self.stencil = None;
        self.depth_bounds = None;
        self.window = None;
        self.batch = None;
        #[cfg(feature = "diagnostics")]
        self.user.clear();
        self.ambient_tables.clear();
        self.host_pipeline = 0;
        self.host_roots = [0; 2];
        self.host_heaps = [0; 2];
        self.host_heaps_set = false;
        self.host_vb_mask = 0;
        self.host_vb_epoch = 0;
        self.host_ib_epoch = 0;
        self.host_targets_ready_epoch = 0;
        self.host_depth_ready_state = 0;
        self.clear_root_bindings(false);
        self.clear_root_bindings(true);
        self.host_meta_key = (0, 0, 0);
        self.host_strides_gpu = 0;
        self.host_table_strides_gpu = 0;
        self.host_addresses_gpu = 0;
    }

    /// The title's topology; console-only ones become host lists (see
    /// [`crate::primitive`]).
    pub(crate) fn set_topology(&mut self, list: &HostList, topology: u32) {
        if bind_cache() && self.topology_set && self.topology == topology {
            return;
        }
        self.topology = topology;
        self.topology_set = true;
        let host = match topology {
            RECTANGLES => 4,
            TRIANGLE_FAN | LINE_LOOP | QUADS | QUAD_STRIP => {
                once!(topology, "console topology drawn as a triangle list");
                4
            }
            t => t,
        };
        // SAFETY: an open list.
        unsafe {
            list.list
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY(host as i32))
        };
    }

    pub(crate) fn set_pipeline(&mut self, pipeline: This) {
        let next = pipeline as usize;
        if self.pipeline != next {
            self.rebound(OTHERS, true);
            self.pipeline = next;
        }
    }

    /// Resolves `self.pipeline` via the lock-free `OnceLock` lookup in
    /// [`crate::pipeline::host_pipeline`], so a released and reused title
    /// pipeline address can never produce a stale pointer or bypass
    /// [`crate::pipeline::is_skipped`].
    #[inline]
    fn current_pipeline<'a>(&self) -> Option<&'a HostPipeline> {
        crate::pipeline::host_pipeline(self.pipeline as This)
    }

    pub(crate) fn set_heaps(&mut self, heaps: &[This]) {
        let was = std::mem::take(&mut self.heaps);
        for &h in heaps {
            if !h.is_null() {
                let samplers = crate::descriptor::heap(h).samplers();
                self.heaps[usize::from(samplers)] = h as usize;
            }
        }
        self.rebound(OTHERS, was != self.heaps);
    }

    /// The title changed (`changed`) what the next draw or dispatch binds:
    /// root constants ([`CONSTANTS`]) or the rest ([`OTHERS`]).
    fn rebound(&mut self, what: usize, changed: bool) {
        self.rebinds[what] += u64::from(changed);
    }

    /// Changes to the binding so far: `[root constants, the rest]`
    /// ([`crate::indirect::merge`]).
    pub(crate) fn rebinds(&self) -> [u64; 2] {
        self.rebinds
    }

    fn roots(&mut self, compute: bool) -> &mut Vec<Root> {
        if compute {
            &mut self.compute
        } else {
            &mut self.graphics
        }
    }

    pub(crate) fn set_table(&mut self, compute: bool, slot: u32, handle: u64) {
        let changed = set(self.roots(compute), slot, Root::Table(handle));
        self.rebound(OTHERS, changed);
    }

    pub(crate) fn set_view(&mut self, compute: bool, slot: u32, address: u64) {
        let changed = set(self.roots(compute), slot, Root::View(address));
        self.rebound(OTHERS, changed);
    }

    pub(crate) fn set_constants(&mut self, compute: bool, slot: u32, values: &[u32], offset: u32) {
        let roots = self.roots(compute);
        let s = slot as usize;
        let mut changed = false;
        if !matches!(roots.get(s), Some(Root::Constants(_))) {
            changed = set(roots, slot, Root::Constants(Vec::new()));
        }
        if let Root::Constants(c) = &mut roots[s] {
            let end = offset as usize + values.len();
            if c.len() < end {
                c.resize(end, 0);
                changed = true;
            }
            changed |= c[offset as usize..end] != *values;
            c[offset as usize..end].copy_from_slice(values);
        }
        self.rebound(CONSTANTS, changed);
    }

    pub(crate) fn set_vertex_buffers(&mut self, start: u32, views: &[VertexView]) {
        let mut changed = false;
        for (i, v) in views.iter().enumerate() {
            let idx = start as usize + i;
            if let Some(slot) = self.vertex.get_mut(idx)
                && *slot != *v
            {
                changed = true;
                *slot = *v;
                self.host_vb_mask &= !(1u32 << idx);
            }
        }
        self.rebound(OTHERS, changed);
    }

    pub(crate) fn clear_vertex_buffers(&mut self, start: u32, count: u32) {
        let mut changed = false;
        for (idx, slot) in self.vertex.iter_mut().enumerate().skip(start as usize).take(count as usize) {
            if *slot != VertexView::default() {
                changed = true;
                *slot = VertexView::default();
                self.host_vb_mask &= !(1u32 << idx);
            }
        }
        self.rebound(OTHERS, changed);
    }

    pub(crate) fn set_index_buffer(&mut self, view: Option<&IndexView>) {
        let next = view.copied().unwrap_or_default();
        let changed = self.index != next;
        self.rebound(OTHERS, changed);
        if changed {
            self.index = next;
            self.host_ib_epoch = 0;
        }
    }

    /// Render targets and depth, set on the host list at once, unless it has
    /// the same ones already: the title sets the same targets again and
    /// again, each time a host view per target and a call of the driver
    /// (25,662 times in a frame of another fork). `VICTORY_BIND_CACHE=0`
    /// sets them every time.
    pub(crate) fn set_targets(&mut self, list: &HostList, handles: &[u64], depth: u64) {
        let Some(host) = crate::host::host() else {
            return;
        };
        self.target_handles.clear();
        self.target_handles.extend_from_slice(handles);
        self.depth_handle = depth;
        self.targets_set = true;
        self.targets.clear();
        let collect_rr = crate::rr::gbuffer::active(handles.len().min(8), depth != 0);
        let mut gb_slots = [(0usize, 0u32); 8];
        let mut gb_len = 0usize;
        let mut views: [(Option<&ID3D12Resource>, Option<D3D12_RENDER_TARGET_VIEW_DESC>); 8] =
            [(None, None); 8];
        let mut keys = [TargetKey::default(); 8];
        let mut view_len = 0usize;
        for &h in handles.iter().take(8) {
            let Some(record) = crate::descriptor::rtv_record(h) else {
                once!(
                    handle = format_args!("{h:#x}"),
                    "render target without a recorded view"
                );
                continue;
            };
            let Some(texture) = crate::resource::host_resource(record.resource) else {
                if collect_rr && gb_len < 8 {
                    gb_slots[gb_len] = (0, 0);
                    gb_len += 1;
                }
                // A typed null view (or a target without a host copy) still
                // takes its slot: left out, the next live target would move
                // into it and the pixel shader's outputs reach the wrong
                // targets.
                // shortcut: a view without a description or a format has no
                // null view to stand for it and is left out, as before.
                let null = record
                    .desc()
                    .filter(|d| d.Format.0 != 0 && d.ViewDimension.0 != 0);
                if let Some(desc) = null {
                    views[view_len] = (None, Some(desc));
                    keys[view_len] = (0, record.key());
                    view_len += 1;
                }
                continue;
            };
            if collect_rr && gb_len < 8 {
                let fmt = record.desc().map_or(0, |d| d.Format.0 as u32);
                gb_slots[gb_len] = (record.resource as usize, fmt);
                gb_len += 1;
            }
            self.targets.push(record.resource as usize);
            #[cfg(feature = "diagnostics")]
            crate::capture::note_target(record.resource);
            views[view_len] = (Some(texture), record.desc());
            keys[view_len] = (texture.as_raw() as usize, record.key());
            view_len += 1;
        }
        self.depth = 0;
        self.depth_state = DEPTH_WRITE;
        let mut gb_depth_fmt = 0u32;
        let dsv = crate::descriptor::dsv_record(depth).and_then(|record| {
            let texture = crate::resource::host_resource(record.resource)?;
            self.depth = record.resource as usize;
            let dd = record.depth_desc();
            gb_depth_fmt = dd.as_ref().map_or(0, |d| d.Format.0 as u32);
            self.depth_state = depth_state(texture, dd.as_ref());
            if crate::resource::depth_and_unordered(record.resource) {
                crate::resource::DEPTH_UNORDERED[1].fetch_add(1, Ordering::Relaxed);
            }
            #[cfg(feature = "diagnostics")]
            crate::capture::note_target(record.resource);
            Some((texture, record))
        });
        if collect_rr {
            // Missing records and unrepresentable null views shift host slots.
            // Still show the binding to a probe, but never use it as a mapped pass.
            let complete = view_len == handles.len().min(8);
            crate::rr::gbuffer::bound(&gb_slots[..gb_len], self.depth, gb_depth_fmt, complete);
        }
        let now = (
            keys,
            view_len as u8,
            dsv.as_ref().map(|(texture, record)| (texture.as_raw() as usize, record.key())),
        );
        if bind_cache() && self.host_targets == Some(now) {
            return;
        }
        self.host_targets = Some(now);
        self.host_targets_ready_epoch = 0;
        self.host_depth_ready_state = 0;
        let mut rtvs = [D3D12_CPU_DESCRIPTOR_HANDLE::default(); 8];
        for (dst, (texture, desc)) in rtvs[..view_len].iter_mut().zip(&views[..view_len]) {
            *dst = host.rtv(*texture, desc.as_ref());
        }
        let dsv = dsv.map(|(texture, record)| host.dsv(texture, record.depth_desc().as_ref()));
        // SAFETY: an open list; the views were just made.
        unsafe {
            list.list.OMSetRenderTargets(
                view_len as u32,
                (view_len > 0).then_some(rtvs.as_ptr()),
                false,
                dsv.as_ref().map(std::ptr::from_ref),
            )
        };
    }

    /// Viewports, scissors, the blend factor and the stencil reference: set
    /// on the host list at once, and kept for [`State::replay`].
    pub(crate) fn set_viewports(&mut self, list: &HostList, viewports: &[D3D12_VIEWPORT]) {
        if bind_cache() && !self.viewports.is_empty() && self.viewports.as_slice() == viewports {
            return;
        }
        #[cfg(feature = "diagnostics")]
        if let Some(v) = viewports.first() {
            crate::host::spans::viewport(v.Width as u32, v.Height as u32);
        }
        self.viewports.clear();
        self.viewports.extend_from_slice(viewports);
        crate::draw::viewports(list, viewports);
    }

    pub(crate) fn set_scissors(&mut self, list: &HostList, rects: &[RECT]) {
        if bind_cache() && !self.scissors.is_empty() && self.scissors.as_slice() == rects {
            return;
        }
        self.scissors.clear();
        self.scissors.extend_from_slice(rects);
        if scissor_test() {
            // The experiment: every rectangle the title sets is widened to
            // the largest target there is, so nothing is cut by one. What
            // the listing shows (`op_text`) stays the title's own.
            let full = RECT {
                left: 0,
                top: 0,
                right: 16384,
                bottom: 16384,
            };
            crate::draw::scissors(list, &vec![full; rects.len()]);
            return;
        }
        crate::draw::scissors(list, rects);
    }

    pub(crate) fn set_blend_factor(&mut self, list: &HostList, factor: Option<&[f32; 4]>) {
        let next = factor.copied();
        if bind_cache() && self.blend.is_some() && self.blend == next {
            return;
        }
        self.blend = next;
        crate::draw::blend_factor(list, factor);
    }

    pub(crate) fn set_stencil_ref(&mut self, list: &HostList, reference: u32) {
        if bind_cache() && self.stencil == Some(reference) {
            return;
        }
        self.stencil = Some(reference);
        crate::draw::stencil_ref(list, reference);
    }

    pub(crate) fn set_depth_bounds(&mut self, list: &HostList, min: f32, max: f32) {
        let next = Some([min, max]);
        if bind_cache() && self.depth_bounds == next {
            return;
        }
        self.depth_bounds = next;
        crate::draw::depth_bounds(list, min, max);
    }

    /// `list` is a new host list that continues the title's list (it was
    /// cut at a wait for a memory value, `crate::list::cut`): a new host
    /// list has nothing set, so what the title set so far is set again.
    /// The pipeline, the root signatures and the heaps are set by the next
    /// draw or dispatch (`bind`, which is told here that the host list has
    /// none); root arguments, vertex and index buffers are re-bound on the
    /// next draw after clearing their host bind caches here. The dynamic
    /// descriptor slots and the tables made in them stay: the parts before
    /// the cut have not run yet, and they are given back when the title's
    /// list is reset.
    /// shortcut: the render target views are made again from the handles'
    /// descriptors as they are now, not as they were when the title set
    /// the targets (a descriptor rewritten in between names another view).
    pub(crate) fn replay(&mut self, list: &HostList) {
        self.host_pipeline = 0;
        self.bound_psos = [0; 16];
        self.bound_pso_next = 0;
        self.host_roots = [0; 2];
        self.clear_root_bindings(false);
        self.clear_root_bindings(true);
        self.host_heaps = [0; 2];
        self.host_heaps_set = false;
        self.host_vb_mask = 0;
        self.host_vb_epoch = 0;
        self.host_ib_epoch = 0;
        self.host_targets_ready_epoch = 0;
        self.host_depth_ready_state = 0;
        self.root_views.clear();
        self.root_view_epoch = 0;
        if self.topology_set {
            self.topology_set = false;
            self.set_topology(list, self.topology);
        }
        self.host_targets = None;
        if self.targets_set {
            let handles = std::mem::take(&mut self.target_handles);
            self.set_targets(list, &handles, self.depth_handle);
        }
        if !self.viewports.is_empty() {
            crate::draw::viewports(list, &self.viewports);
        }
        if !self.scissors.is_empty() {
            let rects = std::mem::take(&mut self.scissors);
            self.set_scissors(list, &rects);
        }
        if let Some(factor) = self.blend {
            crate::draw::blend_factor(list, Some(&factor));
        }
        if let Some(reference) = self.stencil {
            crate::draw::stencil_ref(list, reference);
        }
        if let Some([min, max]) = self.depth_bounds {
            crate::draw::depth_bounds(list, min, max);
        }
    }

    /// The user-data value of a root argument, as translated shaders read
    /// it: a table's byte offset in its heap, a constant's value.
    fn user_value(&self, compute: bool, slot: u8, root: RootType, dword: u32) -> u32 {
        match (self.roots_ref(compute).get(usize::from(slot)), root) {
            (Some(Root::Table(handle)), RootType::Table) => match self.heap_of(*handle) {
                Some(heap) => (handle - heap.start) as u32,
                None => {
                    once!(
                        handle = format_args!("{handle:#x}"),
                        "descriptor table outside the bound heaps"
                    );
                    0
                }
            },
            (Some(Root::Constants(c)), RootType::Constants) => {
                c.get(dword as usize).copied().unwrap_or(0)
            }
            // The host's own ([`Self::host_word`]): no root argument.
            (_, RootType::Other(_)) => 0,
            _ => {
                once!(
                    slot,
                    ?root,
                    "a shader reads a root argument the title did not set"
                );
                0
            }
        }
    }

    /// A user-data dword the host computes for a translated shader
    /// (`victory_shader::emit::USER_MEMORY_BASE`, `USER_VIEW_ADDRESS`).
    fn host_word(
        &self,
        compute: bool,
        kind: u32,
        slot: u8,
        dword: u32,
        memory: Option<&crate::memory::Ready>,
    ) -> u32 {
        use victory_shader::emit::{USER_MEMORY_BASE, USER_ROOT_ADDRESS, USER_VIEW_ADDRESS, USER_VIEW_BIAS};
        if kind == USER_MEMORY_BASE {
            return memory.map_or(0, |m| m.base);
        }
        if kind == victory_shader::emit::USER_PIXEL_MASK {
            return 0xf;
        }
        // All of every group, unless the dispatch says otherwise (and USER_ZERO
        // supplies a constant 0 root word for mesh/shader fallback paths).
        if kind == victory_shader::emit::USER_DISPATCH_THREADS_X
            || kind == victory_shader::emit::USER_GROUPS_X
            || kind == victory_shader::emit::USER_GROUPS_Y
            || kind == victory_shader::emit::USER_ZERO
        {
            return 0;
        }
        if kind == USER_ROOT_ADDRESS || kind == USER_ROOT_ADDRESS + 1 {
            return match self.roots_ref(compute).get(usize::from(slot)) {
                Some(&Root::View(address)) if kind == USER_ROOT_ADDRESS => address as u32,
                Some(&Root::View(address)) => (address >> 32) as u32,
                _ => 0,
            };
        }
        if kind == USER_VIEW_BIAS {
            // The view begins on 16 bytes of the copy the address finds
            // (`root_uav`, `root_srv_table`).
            // shortcut: found again here, not taken from the list's slot.
            return match self.roots_ref(compute).get(usize::from(slot)) {
                Some(&Root::View(address)) => crate::shadow::find(address, 1)
                    .map_or(0, |s| ((s.gpu(address) - s.base_gpu()) & 15) as u32),
                _ => 0,
            };
        }
        if kind.wrapping_sub(victory_shader::emit::USER_RTAS) < u32::from(victory_shader::emit::RTAS_VIEWS) {
            // Host TLAS view marker for inline ray queries (`bind_grid` binds `t<SLOT_RTAS + k>`);
            // the shader does not read this user-data dword.
            return 0;
        }
        if kind != USER_VIEW_ADDRESS && kind != USER_VIEW_ADDRESS + 1 {
            once!(kind, "a shader reads a host value this build does not know");
            return 0;
        }
        let address = self.view_address(compute, slot, dword);
        if address == 0 {
            self.note_missing_view_address(compute, slot, dword);
        }
        if kind == USER_VIEW_ADDRESS {
            address as u32
        } else {
            (address >> 32) as u32
        }
    }

    fn note_missing_view_address(&self, compute: bool, slot: u8, dword: u32) {
        static SAID: AtomicU64 = AtomicU64::new(0);
        if SAID.fetch_add(1, Ordering::Relaxed) < 8 {
            let view = match self.roots_ref(compute).get(usize::from(slot)) {
                Some(&Root::Table(table)) => crate::descriptor::view(table + u64::from(dword) * 4),
                _ => None,
            };
            tracing::warn!(slot, dword, ?view, "a shader takes the address of a buffer view that is not there: it reads 0");
        }
    }

    /// The title address the view at dword `dword` of the table in root
    /// slot `slot` starts at, 0 without one.
    fn view_address(&self, compute: bool, slot: u8, dword: u32) -> u64 {
        match self.roots_ref(compute).get(usize::from(slot)) {
            Some(&Root::Table(table)) => crate::descriptor::view(table + u64::from(dword) * 4)
                .and_then(|view| crate::descriptor::host::view_address(&view))
                .unwrap_or(0),
            _ => 0,
        }
    }

    /// The title address of the ray-tracing acceleration structure named by the
    /// SRV at dword `dword` of the descriptor table in root slot `slot`.
    fn structure_view_address(&self, compute: bool, slot: u8, dword: u32) -> Option<u64> {
        let Some(&Root::Table(table)) = self.roots_ref(compute).get(usize::from(slot)) else {
            return None;
        };
        crate::descriptor::view(table + u64::from(dword) * 4)
            .as_ref()
            .and_then(crate::bvh::structure_view)
    }

    /// For a shader that reads title memory by address
    /// ([`crate::memory`]): its directory, fault notes and view slots,
    /// with the pages made ready of the root views the list has set and of
    /// the views whose addresses it takes (`t`: the ray-tracing structures
    /// it walks).
    fn memory_ready(
        &self,
        list: &HostList,
        t: &crate::pipeline::Translated,
        compute: bool,
        use_: crate::memory::Use,
        view_addresses: &ViewAddresses,
    ) -> Option<crate::memory::Ready> {
        let heap = match self.heaps[0] {
            0 => None,
            h => crate::descriptor::heap(h as This).host(),
        }?;
        let (mut addresses, mut constants) = (Vec::new(), Vec::new());
        // (What it may write: its root views of unordered access.)
        let written: Vec<u64> = t
            .used
            .iter()
            .filter(|u| u.kind == ResourceType::Uav && u.root == RootType::Descriptor)
            .filter_map(|u| match self.roots_ref(compute).get(usize::from(u.slot)) {
                Some(&Root::View(address)) => Some(address),
                _ => None,
            })
            .collect();
        for root in self.roots_ref(compute) {
            match root {
                // (Of a program that only walks structures, the structures'
                // views below: its root views are constants and tables.)
                Root::View(address) if use_ != crate::memory::Use::Reads => addresses.push(*address),
                Root::Constants(values) => constants.extend_from_slice(values),
                _ => {}
            }
        }
        addresses.extend(view_addresses.iter().map(|&(_, address)| address));
        crate::memory::ready(list, heap, &addresses, &written, &constants, use_, t.threads)
    }

    /// The bound heap holding `handle`.
    #[inline]
    fn heap_of(&self, handle: u64) -> Option<&'static crate::descriptor::Heap> {
        let h0 = self.heaps[0];
        if h0 != 0 {
            let heap = crate::descriptor::heap(h0 as This);
            if heap.index(handle).is_some() {
                return Some(heap);
            }
        }
        let h1 = self.heaps[1];
        if h1 != 0 {
            let heap = crate::descriptor::heap(h1 as This);
            if heap.index(handle).is_some() {
                return Some(heap);
            }
        }
        None
    }

    #[inline]
    fn clear_root_bindings(&mut self, compute: bool) {
        let side = usize::from(compute);
        self.host_root_kind[side] = [0; 32];
        for slot in &mut self.host_root_consts[side] {
            slot.len = 0;
        }
    }

    #[inline]
    fn invalidate_root_consts(&mut self, compute: bool, param: u32) {
        for slot in &mut self.host_root_consts[usize::from(compute)] {
            if slot.len != 0 && slot.param == param {
                slot.len = 0;
            }
        }
    }

    #[inline]
    fn root_consts_unchanged(&mut self, compute: bool, param: u32, values: &[u32]) -> bool {
        if !bind_cache() || values.is_empty() || values.len() > 64 {
            return false;
        }
        let side = usize::from(compute);
        let slots = &mut self.host_root_consts[side];
        let mut empty = None;
        for (i, slot) in slots.iter_mut().enumerate() {
            if slot.len != 0 && slot.param == param {
                if slot.len as usize == values.len() && &slot.values[..values.len()] == values {
                    return true;
                }
                slot.len = values.len() as u8;
                slot.values[..values.len()].copy_from_slice(values);
                return false;
            }
            if slot.len == 0 && empty.is_none() {
                empty = Some(i);
            }
        }
        let target = empty.unwrap_or(0);
        let slot = &mut slots[target];
        slot.param = param;
        slot.len = values.len() as u8;
        slot.values[..values.len()].copy_from_slice(values);
        false
    }

    #[inline]
    fn set_root_consts(&mut self, l: &ID3D12GraphicsCommandList, compute: bool, param: u32, values: &[u32]) {
        if self.root_consts_unchanged(compute, param, values) {
            return;
        }
        // SAFETY: an open list; `values` covers the parameter.
        unsafe {
            if compute {
                l.SetComputeRoot32BitConstants(param, values.len() as u32, values.as_ptr().cast(), 0);
            } else {
                l.SetGraphicsRoot32BitConstants(param, values.len() as u32, values.as_ptr().cast(), 0);
            }
        }
    }

    #[inline]
    fn root_param_unchanged(&mut self, compute: bool, param: u32, kind: u8, value: u64) -> bool {
        if !bind_cache() || param >= 32 {
            return false;
        }
        let side = usize::from(compute);
        let p = param as usize;
        if self.host_root_kind[side][p] == kind && self.host_root_gpu[side][p] == value {
            return true;
        }
        self.host_root_kind[side][p] = kind;
        self.host_root_gpu[side][p] = value;
        false
    }

    #[inline]
    fn set_root_srv(&mut self, l: &ID3D12GraphicsCommandList, compute: bool, param: u32, gpu: u64) {
        if self.root_param_unchanged(compute, param, ROOT_SRV, gpu) {
            return;
        }
        // SAFETY: an open list and a live host GPU address.
        unsafe {
            if compute {
                l.SetComputeRootShaderResourceView(param, gpu);
            } else {
                l.SetGraphicsRootShaderResourceView(param, gpu);
            }
        }
    }

    #[inline]
    fn set_root_cbv(&mut self, l: &ID3D12GraphicsCommandList, compute: bool, param: u32, gpu: u64) {
        if self.root_param_unchanged(compute, param, ROOT_CBV, gpu) {
            return;
        }
        // SAFETY: an open list and a live host GPU address.
        unsafe {
            if compute {
                l.SetComputeRootConstantBufferView(param, gpu);
            } else {
                l.SetGraphicsRootConstantBufferView(param, gpu);
            }
        }
    }

    #[inline]
    fn set_root_uav(&mut self, l: &ID3D12GraphicsCommandList, compute: bool, param: u32, gpu: u64) {
        if self.root_param_unchanged(compute, param, ROOT_UAV, gpu) {
            return;
        }
        // SAFETY: an open list and a live host GPU address.
        unsafe {
            if compute {
                l.SetComputeRootUnorderedAccessView(param, gpu);
            } else {
                l.SetGraphicsRootUnorderedAccessView(param, gpu);
            }
        }
    }

    #[inline]
    fn set_root_table(
        &mut self,
        l: &ID3D12GraphicsCommandList,
        compute: bool,
        param: u32,
        handle: D3D12_GPU_DESCRIPTOR_HANDLE,
    ) {
        if self.root_param_unchanged(compute, param, ROOT_TABLE, handle.ptr) {
            return;
        }
        // SAFETY: an open list and a handle in the bound descriptor heap.
        unsafe {
            if compute {
                l.SetComputeRootDescriptorTable(param, handle);
            } else {
                l.SetGraphicsRootDescriptorTable(param, handle);
            }
        }
    }

    fn cached_root_view(&mut self, list: &HostList, address: u64, srv: bool) -> Option<u64> {
        if !bind_cache() {
            return root_view(list, address, srv);
        }
        let epoch = list.buf_epoch();
        if self.root_view_epoch != epoch {
            self.root_views.clear();
            self.root_view_epoch = epoch;
        }
        let key = address | (u64::from(srv) << 63);
        if let Some(&gpu) = self.root_views.get(&key) {
            return Some(gpu);
        }
        let gpu = root_view(list, address, srv)?;
        self.root_views.insert(key, gpu);
        Some(gpu)
    }

    /// Brings the host list up to date for a draw using an already-resolved
    /// pipeline `p`; false if the draw cannot run on the host.
    fn prepare_for_pipeline(&mut self, list: &HostList, p: &HostPipeline, indexed: bool, mesh: bool) -> bool {
        if p.compute || p.mesh != mesh {
            once!(mesh, "a draw or mesh dispatch with another kind of pipeline");
            return false;
        }
        if p.rects && self.topology != RECTANGLES {
            // Its geometry stage would turn each triangle into a rectangle.
            once!("a rectangle pipeline drawn with another topology");
        }
        if !self.bind(list, p, false) {
            return false;
        }
        let t_vbib = prof_start();
        let l = &list.list;
        let epoch = list.buf_epoch();
        let cache = bind_cache();
        if !cache || self.host_vb_epoch != epoch {
            self.host_vb_mask = 0;
            self.host_vb_epoch = epoch;
        }
        // Vertex buffers the input layout reads, skipping slots already bound
        // at the same list epoch and batching contiguous dirty runs.
        let mut dirty = p.slots & !self.host_vb_mask;
        while dirty != 0 {
            let start = dirty.trailing_zeros();
            let mut views = [D3D12_VERTEX_BUFFER_VIEW::default(); 32];
            let mut len = 0usize;
            let mut slot = start;
            while slot < 32 && (dirty & (1u32 << slot)) != 0 {
                dirty &= !(1u32 << slot);
                let v = self.vertex[slot as usize];
                if v.address == 0 || v.size == 0 {
                    self.host_vb_mask |= 1u32 << slot;
                } else if let Some(shadow) = crate::shadow::find_any(v.address, u64::from(v.size)) {
                    shadow.refresh(list, v.address, u64::from(v.size));
                    views[len] = D3D12_VERTEX_BUFFER_VIEW {
                        BufferLocation: shadow.gpu(v.address),
                        SizeInBytes: v.size.min(u32::try_from(shadow.left(v.address)).unwrap_or(u32::MAX)),
                        StrideInBytes: v.stride,
                    };
                    self.host_vb_mask |= 1u32 << slot;
                }
                len += 1;
                slot += 1;
            }
            // SAFETY: an open list; the views name live host buffers.
            unsafe { l.IASetVertexBuffers(start, Some(&views[..len])) };
        }
        if indexed && (!cache || self.host_ib_epoch != epoch) {
            let v = self.index;
            let Some(shadow) = crate::shadow::find_any(v.address, u64::from(v.size)) else {
                prof_end(PROF_VBIB, t_vbib);
                return false;
            };
            shadow.refresh(list, v.address, u64::from(v.size));
            let view = D3D12_INDEX_BUFFER_VIEW {
                BufferLocation: shadow.gpu(v.address),
                SizeInBytes: v.size.min(u32::try_from(shadow.left(v.address)).unwrap_or(u32::MAX)),
                Format: DXGI_FORMAT(v.format as i32),
            };
            // SAFETY: an open list; the view names a live host buffer.
            unsafe { l.IASetIndexBuffer(Some(&view)) };
            self.host_ib_epoch = epoch;
        }
        const RENDER_TARGET: u32 = 0x4;
        let depth_state = if self.depth != 0 {
            if self.depth_state == DEPTH_READ {
                let (tested, read) = TESTED_DEPTH.get();
                if read && tested == self.depth {
                    DEPTH_READ | SHADER_RESOURCE
                } else {
                    DEPTH_READ
                }
            } else {
                DEPTH_WRITE
            }
        } else {
            0
        };
        let target_epoch = list.epoch();
        if !cache
            || self.host_targets_ready_epoch != target_epoch
            || self.host_depth_ready_state != depth_state
        {
            let mut barriers: Vec<D3D12_RESOURCE_BARRIER> =
                Vec::with_capacity(self.targets.len() + usize::from(self.depth != 0));
            for &t in &self.targets {
                if let Some((texture, before)) = list.transition(t as This, RENDER_TARGET) {
                    let after = crate::host::legal_state(texture, RENDER_TARGET);
                    if before != after {
                        barriers.push(crate::host::transition(
                            texture,
                            D3D12_RESOURCE_STATES(before as i32),
                            D3D12_RESOURCE_STATES(after as i32),
                        ));
                    }
                }
            }
            if self.depth != 0 {
                // A depth texture shaders also write: what they wrote, first.
                list.twin_use(self.depth as This, false, true);
                if let Some((texture, before)) = list.transition(self.depth as This, depth_state) {
                    let after = crate::host::legal_state(texture, depth_state);
                    if before != after {
                        barriers.push(crate::host::transition(
                            texture,
                            D3D12_RESOURCE_STATES(before as i32),
                            D3D12_RESOURCE_STATES(after as i32),
                        ));
                    }
                }
            }
            if !barriers.is_empty() {
                // SAFETY: an open list and live host textures tracked by `list.states`.
                unsafe { list.list.ResourceBarrier(&barriers) };
            }
            self.host_targets_ready_epoch = list.epoch();
            self.host_depth_ready_state = depth_state;
        }
        prof_end(PROF_VBIB, t_vbib);
        true
    }

    /// A descriptor a shader reads through a table: its host slot made if
    /// it changed, constant data copied, textures made readable.
    /// What draws and dispatches share: heaps, our root signature, the
    /// pipeline, and per stage the user data, root views and the
    /// descriptors its tables hold.
    /// False if the draw or dispatch must not run: a root SRV it reads
    /// could not be given a view.
    pub(crate) fn bind(&mut self, list: &HostList, p: &HostPipeline, compute: bool) -> bool {
        self.bind_grid(list, p, compute, None)
    }

    fn bind_grid(&mut self, list: &HostList, p: &HostPipeline, compute: bool, grid: Option<[u32; 3]>) -> bool {
        let t_pipe = prof_start();
        let l = &list.list;
        // Textures picked by index, before anything asks for them.
        self.early_textures(list, p, compute);
        if crate::host::walls_trace() {
            self.walls_census(p, compute);
        }
        // A list without a view heap: one of the title's for the views the
        // host itself puts into heap slots.
        if self.heaps[0] == 0
            && p.stages.iter().any(|s| !s.root_uavs.is_empty() || !s.root_srvs.is_empty())
            && let Some(heap) = crate::descriptor::lent_heap()
        {
            once!("a dispatch without a view heap that needs one gets the title's");
            self.heaps[0] = heap;
        }
        // Heaps first: a root signature with directly indexed heaps must be
        // set after them, with both a view heap and a sampler heap bound.
        if !self.host_heaps_set || self.host_heaps != self.heaps {
            let mut view_heap: Option<ID3D12DescriptorHeap> = None;
            let mut sampler_heap: Option<ID3D12DescriptorHeap> = None;
            for &h in &self.heaps {
                if h == 0 {
                    continue;
                }
                let title_heap = crate::descriptor::heap(h as This);
                if let Some(host_heap) = title_heap.host() {
                    if title_heap.samplers() {
                        sampler_heap = Some(host_heap.heap.clone());
                    } else {
                        view_heap = Some(host_heap.heap.clone());
                    }
                }
            }
            if view_heap.is_none() {
                view_heap = crate::host::host().and_then(|h| h.fallback_view_heap().cloned());
            }
            if sampler_heap.is_none() {
                sampler_heap = crate::host::host().and_then(|h| h.fallback_sampler_heap().cloned());
            }
            let mut heaps: Vec<Option<ID3D12DescriptorHeap>> = Vec::with_capacity(2);
            if let Some(h) = view_heap {
                list.keep(&h);
                heaps.push(Some(h));
            }
            if let Some(h) = sampler_heap {
                list.keep(&h);
                heaps.push(Some(h));
            }
            if !heaps.is_empty() {
                // SAFETY: an open list and shader-visible heaps.
                unsafe { l.SetDescriptorHeaps(&heaps) };
            }
            self.host_heaps = self.heaps;
            self.host_heaps_set = true;
            self.host_roots = [0; 2];
            self.host_root_kind = [[0; 32]; 2];
        }
        // The depth target a draw only tests, for the views of it that the
        // draw's shaders read (`readable`).
        let tested = if !compute && self.depth_state == DEPTH_READ {
            self.depth
        } else {
            0
        };
        TESTED_DEPTH.set((tested, false));
        let root = p.root.as_raw() as usize;
        if self.host_roots[usize::from(compute)] != root {
            // SAFETY: an open list and a live root signature.
            unsafe {
                if compute {
                    l.SetComputeRootSignature(&p.root);
                } else {
                    l.SetGraphicsRootSignature(&p.root);
                }
            }
            self.host_roots[usize::from(compute)] = root;
            self.clear_root_bindings(compute);
        }
        // By host object: a title pipeline released and another made at its
        // address is another host pipeline (the list keeps the old one).
        let pso_raw = p.pso.as_raw() as usize;
        if self.host_pipeline != pso_raw {
            // SAFETY: an open list and a live pipeline.
            unsafe { l.SetPipelineState(&p.pso) };
            self.host_pipeline = pso_raw;
            // The title may release the pipeline before it submits the list.
            // Skip `list.bind_pipeline`'s `deferred` mutex when this exact COM
            // PSO pointer is already retained on this list (and pipeline metering
            // is off).
            if crate::cardmeter::pipelines() || !self.bound_psos.contains(&pso_raw) {
                list.bind_pipeline(&p.name, &p.pso, &p.root);
                let slot = usize::from(self.bound_pso_next) % self.bound_psos.len();
                self.bound_psos[slot] = pso_raw;
                self.bound_pso_next = ((slot + 1) % self.bound_psos.len()) as u8;
            }
        }
        // Stages reading different lengths of the same native table share
        // its largest snapshot. Resource readiness remains stage-specific.
        let extents = if p.needs_table_extents {
            self.table_extents(p.stages.iter().map(|stage| &stage.translated().tables), compute)
        } else {
            Few::default()
        };
        prof_end(PROF_PIPE, t_pipe);
        for stage in &p.stages {
            let t = stage.translated();
            if crate::bvh::active() {
                #[cfg(feature = "diagnostics")]
                if stage.uses_memory || stage.uses_rtas {
                    crate::bvh::walker_bound(&stage.shader.hash);
                }
                if stage.walks_listed {
                    crate::rt::walks_bound(&stage.shader.hash);
                }
                if stage.uses_memory && !stage.uses_rtas {
                    crate::rt::walks_unbuilt(&stage.shader.hash);
                }
            }
            STORES.set(t.stores);
            if t.stores && crate::picked::on() && crate::picked::picks(&stage.shader, &t.picks) {
                crate::picked::runs_in(list);
            }
            let made = self.tables_with_extents(list, &t.tables, compute, &extents);
            STORES.set(true);
            if made.iter().any(|m| m.1 == u32::MAX) {
                once!("a draw whose descriptor table found no free slots is dropped");
                return false;
            }
            let t_roots = prof_start();
            if stage.shader.ambient.is_some() {
                self.ambient_tables.clear();
                self.ambient_tables.extend(made.iter().copied());
            }
            // What the shader stores through root views and raw addresses is
            // copied back into title memory afterwards.
            let writes = (t.stores || !write_skip())
                && !crate::pipeline::builder_quarantined(self.pipeline as This);
            // Title memory by address: what the shader finds it by.
            let mut view_addresses = stage.uses_memory.then(|| {
                snapshot_view_addresses(&t.host.user_data, |slot, dword| {
                    self.view_address(compute, slot, dword)
                })
            });
            let memory = if let Some(view_addresses) = &view_addresses {
                // Only through a store by address: what it stores through
                // views is declared with them.
                let use_ = if crate::pipeline::is_builder(self.pipeline as This) || writes && t.stores_by_address {
                    if let Some(b) = &mut self.batch {
                        b.anywhere = true;
                    }
                    crate::memory::Use::Builds { back: writes }
                } else {
                    crate::memory::Use::Reads
                };
                let Some(ready) = self.memory_ready(list, t, compute, use_, view_addresses) else {
                    once!("a shader that reads title memory by address without a view heap to hold its views: the draw is dropped");
                    prof_end(PROF_ROOTS, t_roots);
                    return false;
                };
                Some(ready)
            } else {
                None
            };
            if let Some((param, dwords)) = stage.user_data {
                // (A root signature holds 64 dwords.)
                let mut room = [0u32; 64];
                let mut more = Vec::new();
                let values: &mut [u32] = match room.get_mut(..dwords as usize) {
                    Some(values) => values,
                    None => {
                        more.resize(dwords as usize, 0);
                        &mut more
                    }
                };
                for u in &t.host.user_data {
                    values[u.index as usize] = match u.root {
                        RootType::Other(kind) => {
                            if kind == victory_shader::emit::USER_VIEW_ADDRESS
                                || kind == victory_shader::emit::USER_VIEW_ADDRESS + 1
                            {
                                let addresses = view_addresses.get_or_insert_with(|| {
                                    snapshot_view_addresses(&t.host.user_data, |slot, dword| {
                                        self.view_address(compute, slot, dword)
                                    })
                                });
                                let address = addresses
                                    .iter()
                                    .find(|&&(key, _)| key == (u.slot, u.dword))
                                    .map_or(0, |&(_, address)| address);
                                if address == 0 {
                                    self.note_missing_view_address(compute, u.slot, u.dword);
                                }
                                if kind == victory_shader::emit::USER_VIEW_ADDRESS {
                                    address as u32
                                } else {
                                    (address >> 32) as u32
                                }
                            } else {
                                self.host_word(compute, kind, u.slot, u.dword, memory.as_ref())
                            }
                        }
                        RootType::Table => match made.iter().find(|m| m.0 == u.slot) {
                            Some(&(_, offset)) => offset,
                            None => self.user_value(compute, u.slot, RootType::Table, u.dword),
                        },
                        RootType::Constants => match self.roots_ref(compute).get(usize::from(u.slot)) {
                            Some(Root::Constants(c)) => c.get(u.dword as usize).copied().unwrap_or(0),
                            _ => self.user_value(compute, u.slot, RootType::Constants, u.dword),
                        },
                        other => self.user_value(compute, u.slot, other, u.dword),
                    };
                }
                #[cfg(feature = "diagnostics")]
                {
                    self.user.clear();
                    self.user.extend_from_slice(values);
                }
                self.set_root_consts(l, compute, param, values);
            }
            for (views, srv) in [(&stage.root_cbvs, false), (&stage.root_srvs, true)] {
                for &(slot, param) in views {
                    if srv && slot == victory_shader::emit::SLOT_MEMORY {
                        // Ours: the directory of title memory by address.
                        if let Some(m) = &memory {
                            self.set_root_srv(l, compute, param, m.directory);
                        }
                        continue;
                    }
                    if srv && victory_shader::emit::is_rtas_slot(slot) {
                        // Ours: host TLAS GPU virtual address for inline hardware ray queries.
                        let k = u32::from(slot - victory_shader::emit::SLOT_RTAS);
                        let title = stage.structure_user[k as usize]
                            .and_then(|(slot, dword)| self.structure_view_address(compute, slot, dword));
                        let Some(gpu) = crate::rt::structure(list, title, &stage.shader.hash, k) else {
                            prof_end(PROF_ROOTS, t_roots);
                            return false;
                        };
                        self.set_root_srv(l, compute, param, gpu);
                        continue;
                    }
                    if srv && slot == victory_shader::emit::SLOT_CODE_TABLE {
                        // Ours: the program's constant table, uploaded with the
                        // pipeline and kept for the process.
                        self.set_root_srv(l, compute, param, stage.code_table);
                        continue;
                    }
                    if srv && slot == victory_shader::emit::SLOT_STRIDES {
                        // Ours, not the title's: the shader picks buffers
                        // from the view heap by an index it computes.
                        match self.heap_buffers(list) {
                            Some(gpu) => self.set_root_srv(l, compute, param, gpu),
                            None => once!("a shader picks buffers from a view heap that is not set"),
                        }
                        continue;
                    }
                    if srv && slot == victory_shader::emit::SLOT_TABLE_STRIDES {
                        // Ours: the shader inspects typed view kinds for its
                        // descriptor tables only (already mirrored by `tables`),
                        // so bind the strides buffer without sweeping the heap.
                        match self.heap_strides(list) {
                            Some(gpu) => self.set_root_srv(l, compute, param, gpu),
                            None => once!("a shader inspects table view kinds without a view heap set"),
                        }
                        continue;
                    }
                    if srv && slot == victory_shader::emit::SLOT_VIEW_ADDRESSES {
                        match self.heap_addresses(list) {
                            Some(gpu) => self.set_root_srv(l, compute, param, gpu),
                            None => {
                                once!("a shader reads dynamic view addresses without a view heap set")
                            }
                        }
                        continue;
                    }
                    let tabled = srv && crate::pipeline::host::bounded_root_srvs();
                    let Some(&Root::View(address)) = self.roots_ref(compute).get(usize::from(slot))
                    else {
                        once!(slot, "a shader reads a root view the title did not set");
                        // A table left unset is undefined: a null view.
                        if tabled && !self.root_srv_table(list, None, param, compute, false) {
                            prof_end(PROF_ROOTS, t_roots);
                            return false;
                        }
                        continue;
                    };
                    // The shader adds the bytes a raw view begins early by.
                    let biased = srv && stage.srv_biased(slot);
                    if tabled {
                        if !self.root_srv_table(list, Some(address), param, compute, biased) {
                            prof_end(PROF_ROOTS, t_roots);
                            return false;
                        }
                        continue;
                    }
                    let Some(mut gpu) = self.cached_root_view(list, address, srv) else {
                        continue;
                    };
                    if biased {
                        gpu -= u64::from(self.host_word(
                            compute,
                            victory_shader::emit::USER_VIEW_BIAS,
                            slot,
                            0,
                            None,
                        ));
                    }
                    if srv {
                        self.set_root_srv(l, compute, param, gpu);
                    } else {
                        self.set_root_cbv(l, compute, param, gpu);
                    }
                }
            }
            for &(slot, param) in &stage.root_uavs {
                if slot == victory_shader::emit::SLOT_WAVE_SCRATCH {
                    let Some([width, height, depth]) = grid else {
                        once!("cannot size wave scratch for an indirect dispatch");
                        prof_end(PROF_ROOTS, t_roots);
                        return false;
                    };
                    let Some(bytes) = wave_scratch_bytes([width, height, depth]) else {
                        once!(width, height, depth, "wave scratch exceeds the per-dispatch limit");
                        prof_end(PROF_ROOTS, t_roots);
                        return false;
                    };
                    let Some(buffer) = crate::host::host().and_then(|host| host.uav_buffer(bytes.max(4))) else {
                        prof_end(PROF_ROOTS, t_roots);
                        return false;
                    };
                    let Some((rx, ix)) = compute_word(p, victory_shader::emit::USER_GROUPS_X) else {
                        prof_end(PROF_ROOTS, t_roots);
                        return false;
                    };
                    let Some((ry, iy)) = compute_word(p, victory_shader::emit::USER_GROUPS_Y) else {
                        prof_end(PROF_ROOTS, t_roots);
                        return false;
                    };
                    // SAFETY: live UAV buffer allocated for this dispatch.
                    let gpu = unsafe { buffer.GetGPUVirtualAddress() };
                    list.keep(&buffer);
                    self.set_root_uav(l, true, param, gpu);
                    // SAFETY: an open compute list; root signature holds both group-count words.
                    unsafe {
                        l.SetComputeRoot32BitConstant(rx, width, ix);
                        l.SetComputeRoot32BitConstant(ry, height, iy);
                    }
                    self.invalidate_root_consts(true, rx);
                    self.invalidate_root_consts(true, ry);
                    continue;
                }
                if slot == victory_shader::emit::SLOT_PAIR_MISSES {
                    // Ours: where a console wave's halves note a meeting that ran out.
                    if let Some(gpu) = crate::pairmiss::address() {
                        self.set_root_uav(l, compute, param, gpu);
                    }
                    continue;
                }
                if slot == victory_shader::emit::SLOT_MEET {
                    if compute
                        && let Some(gpu) = crate::host::bind_defrag_counter(&list.list)
                    {
                        self.set_root_uav(l, true, param, gpu);
                    }
                    continue;
                }
                if slot == victory_shader::emit::SLOT_RT_COUNTS {
                    // Ours: hardware ray-query diagnostic counters & hit samples (`crate::rt`).
                    let Some(gpu) = crate::rt::counters(list) else {
                        prof_end(PROF_ROOTS, t_roots);
                        return false;
                    };
                    self.set_root_uav(l, compute, param, gpu);
                    continue;
                }
                if slot == victory_shader::emit::SLOT_FAULTS {
                    // Ours: where shaders note the pages they found empty.
                    if let Some(m) = &memory {
                        self.set_root_uav(l, compute, param, m.faults);
                    }
                    continue;
                }
                let address = match self.roots_ref(compute).get(usize::from(slot)) {
                    Some(&Root::View(address)) => Some(address),
                    _ => {
                        once!(slot, "a shader writes through a root view the title did not set");
                        None
                    }
                };
                if !self.root_uav(list, address, param, compute, writes) {
                    prof_end(PROF_ROOTS, t_roots);
                    return false;
                }
            }
            prof_end(PROF_ROOTS, t_roots);
        }
        // Depth textures it writes through unordered access: their colour
        // twins hold what they lack from here on.
        list.twins_written();
        true
    }

    /// Binds a root UAV: a raw unordered access view of the title buffer's
    /// host copy from `address` on, as a one-view table (a null view
    /// without an address, without a host copy shaders can write, or at an
    /// address not on 16 bytes), or as a root descriptor with
    /// `VICTORY_ROOT_SRV_DIRECT=1` (the dispatch is dropped then if there
    /// is nothing to bind). With `writes`, what the shader stored is copied
    /// back into title memory when the list has run. False if the draw
    /// must be dropped.
    /// shortcut: a root view has no size: the view, the refresh and the
    /// copy back cover all that is left of the title's buffer
    /// (`VICTORY_ROOT_UAV_MB` sets a limit for all three).
    fn root_uav(
        &mut self,
        list: &HostList,
        address: Option<u64>,
        param: u32,
        compute: bool,
        writes: bool,
    ) -> bool {
        static LIMIT: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        let limit = *LIMIT.get_or_init(|| {
            std::env::var("VICTORY_ROOT_UAV_MB")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .map_or(u64::MAX, |mb| mb << 20)
        });
        let find = |a: u64| {
            let s = crate::shadow::find(a, 1)?;
            if !s.uav_allowed() {
                once!("a root UAV of a buffer whose host copy shaders cannot write");
                return None;
            }
            Some(s)
        };
        let pipeline = self.pipeline;
        let ready = |root_tails: &mut std::collections::HashMap<
            usize,
            (u64, u64),
            std::hash::BuildHasherDefault<crate::host::AddressHash>,
        >,
                     a: u64,
                     s: &std::sync::Arc<crate::shadow::Shadow>| {
            if !writes && s.left(a) <= limit {
                Self::refresh_tail_in(root_tails, list, s, a);
                return;
            }
            let len = s.left(a).min(limit);
            s.refresh(list, a, len);
            if writes {
                s.shader_writes(list, a, len, pipeline);
            }
        };
        if !crate::pipeline::host::bounded_root_srvs() {
            let Some((a, s)) = address.and_then(|a| Some((a, find(a)?))) else {
                once!("a root UAV with nothing to bind: the draw is dropped");
                return false;
            };
            ready(&mut self.root_tails, a, &s);
            // From the 16 bytes below: the shader adds the rest.
            let base = s.base_gpu();
            let gpu = base + ((s.gpu(a) - base) & !15);
            self.set_root_uav(&list.list, compute, param, gpu);
            return true;
        }
        let heap = match self.heaps[0] {
            0 => None,
            h => Some(crate::descriptor::heap(h as This)),
        };
        let Some((heap, host)) = heap.and_then(|h| Some((h, h.host()?))) else {
            once!("a root UAV without a bound view heap: the draw is dropped");
            return false;
        };
        let key = (std::ptr::from_ref(heap) as usize, address.unwrap_or(0));
        let index = if let Some(&(index, ref shadow)) = self.root_uav_slots.get(&key) {
            if let (Some(a), Some(s)) = (address, shadow.as_ref()) {
                ready(&mut self.root_tails, a, s);
            }
            index
        } else {
            let shadow = address.and_then(|a| find(a).map(|s| (a, s)));
            let Some(index) = self.take_private_slots(key.0, host, 1) else {
                return false;
            };
            if let Some((a, s)) = &shadow {
                let base = s.base_gpu();
                let offset = s.gpu(*a) - base;
                // Raw views start on 16 bytes: from the 16 bytes
                // below, and the shader adds the rest to its offsets
                // (`victory_shader::emit::USER_VIEW_BIAS`). (An address
                // not on 16 bytes got a null view at first: the
                // builder's counters are at such addresses.)
                let bias = offset & 15;
                host.raw_uav_at_gpu(index, &s.buffer, base, s.width(), offset - bias, s.left(*a).min(limit) + bias);
                ready(&mut self.root_tails, *a, s);
            } else {
                host.null_raw_uav_at(index);
            }
            self.root_uav_slots
                .insert(key, (index, shadow.map(|(_, s)| s)));
            index
        };
        let handle = host.gpu_handle(index);
        self.set_root_table(&list.list, compute, param, handle);
        true
    }

    /// Binds a root SRV as a one-view table
    /// ([`crate::pipeline::host::bounded_root_srvs`]): a raw view of the
    /// title buffer's host copy from `address` to the copy's end, or a null
    /// view (no address, no host copy, or an address not on 16 bytes). One
    /// dynamic slot per address per list, given back with the list's
    /// others. False if no slot could be had or no view heap is bound.
    fn root_srv_table(
        &mut self,
        list: &HostList,
        address: Option<u64>,
        param: u32,
        compute: bool,
        biased: bool,
    ) -> bool {
        let heap = match self.heaps[0] {
            0 => None,
            h => Some(crate::descriptor::heap(h as This)),
        };
        let Some((heap, host)) = heap.and_then(|h| Some((h, h.host()?))) else {
            once!("a root SRV without a bound view heap: the draw is dropped");
            return false;
        };
        // A view that begins early is another view than one that does not
        // (title addresses stay below bit 63).
        let key = (
            std::ptr::from_ref(heap) as usize,
            address.unwrap_or(0) | u64::from(biased) << 63,
        );
        let index = if let Some(&(index, ref shadow)) = self.root_srv_slots.get(&key) {
            // As for root descriptors (`root_view`): all that is left of the
            // buffer is brought up to date, skipping tail ranges already covered
            // by an earlier root SRV in the same list epoch (`VICTORY_ROOT_TAILS=1`).
            if let (Some(a), Some(s)) = (address, shadow.as_ref()) {
                Self::refresh_tail_in(&mut self.root_tails, list, s, a);
            }
            index
        } else {
            let shadow = address.and_then(|a| crate::shadow::find(a, 1).map(|s| (a, s)));
            let Some(index) = self.take_private_slots(key.0, host, 1) else {
                return false;
            };
            match &shadow {
                Some((a, s)) => {
                    let base = s.base_gpu();
                    let offset = s.gpu(*a) - base;
                    if biased {
                        // From the 16 bytes below; the shader adds the
                        // rest (`victory_shader::emit::USER_VIEW_BIAS`).
                        let bias = offset & 15;
                        host.raw_at_gpu(index, &s.buffer, base, s.width(), offset - bias, s.left(*a) + bias);
                    } else if offset.is_multiple_of(16) {
                        host.raw_at_gpu(index, &s.buffer, base, s.width(), offset, s.left(*a));
                    } else {
                        // Raw views start on 16 bytes; one from the
                        // aligned start would shift every read.
                        once!(
                            address = format_args!("{a:#x}"),
                            "a root SRV not on 16 bytes reads zeros"
                        );
                        host.null_raw_at(index);
                    }
                    Self::refresh_tail_in(&mut self.root_tails, list, s, *a);
                }
                None => host.null_raw_at(index),
            }
            self.root_srv_slots
                .insert(key, (index, shadow.map(|(_, s)| s)));
            index
        };
        let handle = host.gpu_handle(index);
        self.set_root_table(&list.list, compute, param, handle);
        true
    }

    /// Brings a host copy up to date from `address` to its end for a root SRV
    /// table, subtracting any tail already requested in this list epoch
    /// (`VICTORY_ROOT_TAILS=1`).
    fn refresh_tail_in(
        root_tails: &mut std::collections::HashMap<
            usize,
            (u64, u64),
            std::hash::BuildHasherDefault<crate::host::AddressHash>,
        >,
        list: &HostList,
        s: &std::sync::Arc<crate::shadow::Shadow>,
        address: u64,
    ) {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let left = s.left(address);
        if !*ON.get_or_init(|| std::env::var_os("VICTORY_ROOT_TAILS").is_some_and(|v| v == "1")) {
            s.refresh(list, address, left);
            return;
        }
        let epoch = list.buf_epoch();
        let key = std::sync::Arc::as_ptr(s) as usize;
        let low = match root_tails.get(&key) {
            Some(&(e, low)) if e == epoch => low,
            _ => u64::MAX,
        };
        let len = left.min(low.saturating_sub(address));
        if len > 0 {
            s.refresh(list, address, len);
            root_tails.insert(key, (epoch, address));
        }
    }

    #[inline]
    fn sync_meta_cache(&mut self, list: &HostList) {
        let key = (std::ptr::from_ref(list) as usize, list.reset_gen(), self.heaps[0]);
        if self.host_meta_key != key {
            self.host_meta_key = key;
            self.host_strides_gpu = 0;
            self.host_table_strides_gpu = 0;
            self.host_addresses_gpu = 0;
        }
    }

    /// For a shader that picks buffers from the view heap by an index it
    /// computes (SM 6.6 dynamic resources): the GPU address of the heap's
    /// table of element strides, with every buffer view of the heap given
    /// its host slot and its memory brought up to date when `list` is
    /// submitted. Tables tell us which views a draw reads; nothing tells
    /// us which of the heap's a computed index names, so all of them are
    /// made ready, once per list.
    /// shortcut: the buffers are read, not written: what such a shader
    /// writes through a picked unordered access view stays in the host
    /// copy. A list refreshes them where it first runs such a shader;
    /// title writes recorded later in the same list are not seen.
    fn heap_buffers(&mut self, list: &HostList) -> Option<u64> {
        self.sync_meta_cache(list);
        if self.host_strides_gpu != 0 {
            return Some(self.host_strides_gpu);
        }
        let h = self.heaps[0];
        if h == 0 {
            return None;
        }
        let heap = crate::descriptor::heap(h as This);
        let host = heap.host()?;
        let gpu = host.strides_gpu()?;
        // Stride buffers have aligned GPU addresses. Tag the list key so it
        // is distinct from aligned guest resource pointers.
        if !list.first_use(gpu as usize | 1) {
            self.host_strides_gpu = gpu;
            return Some(gpu);
        }
        // The list may outlive the title's heap object, which owns the table.
        if let Some(buffer) = host.strides_buffer() {
            list.keep(buffer);
        }
        // The pass itself once per frame: per list it ran up to 51 times a
        // frame over 81,000 views and 4,100 host copies, 18 s of every
        // frame (2026-11-24, run 11).
        // shortcut: what the title writes into such buffers between lists
        // of one frame is seen a frame late.
        let frame = crate::frame::current();
        if host.buffer_frame.swap(frame, Ordering::Relaxed) == frame {
            self.host_strides_gpu = gpu;
            return Some(gpu);
        }
        let started = std::time::Instant::now();
        let mut stage = crate::timeline::span("the heap pass: begun, or done here");
        if crate::host::aside::on() {
            let at = std::ptr::from_ref(heap) as usize;
            list.refreshes_coming(move || {
                crate::descriptor::with_heap(at, |heap| {
                    // The list retains the original stride buffer. A newly
                    // allocated heap at the same CPU address has another one.
                    heap.host().filter(|h| h.strides_gpu() == Some(gpu)).map(|h| heap_buffer_pass(heap, h, frame))
                })
                    .flatten()
                    .unwrap_or_default()
            });
        } else {
            for (shadow, from, to) in heap_buffer_pass(heap, host, frame) {
                shadow.refresh(list, from, to - from);
            }
        }
        let refreshed = std::time::Instant::now();
        stage.next("the heap pass: textures");
        let heap_addr = std::ptr::from_ref(heap) as usize;
        if heap_tex_aside() && wake_heap_tex_worker(heap_addr, gpu) {
            host.texture_views_remade();
            host.texture_slots_flip();
            let fallback = take_heap_tex_fallbacks(heap_addr, 32);
            if !fallback.is_empty() {
                let mut unserved = Vec::new();
                let _ = Self::heap_textures_run(
                    Some(list),
                    heap,
                    host,
                    None,
                    Some((fallback.clone(), &mut unserved)),
                    None,
                );
                finish_heap_tex_fallbacks(heap_addr, &fallback, &unserved);
            }
        } else {
            let _ = self.heap_textures(list, heap, host, None);
        }
        stage.end();
        HEAP_SPLIT[2].fetch_add(refreshed.elapsed().as_nanos() as u64, Ordering::Relaxed);
        HEAP_BUFFER_PASSES.fetch_add(1, Ordering::Relaxed);
        HEAP_BUFFER_MICROS.fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
        self.host_strides_gpu = gpu;
        Some(gpu)
    }

    /// The GPU address of the bound view heap's stride/kind table without
    /// running the bindless heap buffer/texture sweep (for shaders that only
    /// inspect descriptors already mirrored via their descriptor tables).
    fn heap_strides(&mut self, list: &HostList) -> Option<u64> {
        self.sync_meta_cache(list);
        if self.host_table_strides_gpu != 0 {
            return Some(self.host_table_strides_gpu);
        }
        let h = self.heaps[0];
        if h == 0 {
            return None;
        }
        let heap = crate::descriptor::heap(h as This);
        let host = heap.host()?;
        let gpu = host.strides_gpu()?;
        // Tag bit 1 (distinct from `heap_buffers`'s `| 1` and aligned guest pointers).
        if list.first_use(gpu as usize | 2)
            && let Some(buffer) = host.strides_buffer()
        {
            list.keep(buffer);
        }
        self.host_table_strides_gpu = gpu;
        Some(gpu)
    }

    /// The GPU address of the bound view heap's title-view addresses.
    fn heap_addresses(&mut self, list: &HostList) -> Option<u64> {
        self.sync_meta_cache(list);
        if self.host_addresses_gpu != 0 {
            return Some(self.host_addresses_gpu);
        }
        let h = self.heaps[0];
        if h == 0 {
            return None;
        }
        let heap = crate::descriptor::heap(h as This);
        let host = heap.host()?;
        let gpu = host.addresses_gpu()?;
        if list.first_use(gpu as usize | 4)
            && let Some(buffer) = host.addresses_buffer()
        {
            list.keep(buffer);
        }
        self.host_addresses_gpu = gpu;
        Some(gpu)
    }

    /// Ensures textures claimed by background copy-queue uploads
    /// (`VICTORY_UPLOAD_AHEAD=1`) or deferred behind the `neutral()` gray
    /// stand-in (`VICTORY_SHOW_AFTER=1` / `shows_other`) have finished
    /// uploading and flipped to their real descriptors before a one-shot
    /// decoration bake draw samples them.
    fn flush_for_bake(
        &self,
        list: &HostList,
        host: &crate::descriptor::host::HostHeap,
        mut sync: Option<&mut BakeSync>,
    ) {
        static RESCUED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
        let drained = crate::texture::ahead::drain();
        let mut settled = false;
        let mut flipped = 0usize;
        for _ in 0..4 {
            let need_settle = host.needs_gpu_settle_for_bake();
            if need_settle {
                settled = true;
                crate::host::settle_for_fence();
            }
            flipped += host.texture_views_remade();
            flipped += host.texture_slots_flip();
            if !need_settle || !host.needs_gpu_settle_for_bake() {
                break;
            }
        }
        let pending = host.take_pending_list_flips();
        let mut promoted = 0usize;
        if !pending.is_empty() {
            let this_list = (std::ptr::from_ref(list) as usize, list.epoch());
            let sampled = UsedResource {
                kind: ResourceType::Srv,
                root: RootType::Table,
                table_offset_dwords: 0,
                lower_bound: 0,
                stride: 0,
                dwords: 8,
                user_data: 0,
                slot: 0,
            };
            for item in pending {
                let (origin, index, handle, key) = (item.origin, item.index(), item.handle(), item.key());
                if !host.slot_still_at(handle, key) {
                    continue;
                }
                let Some(view) = crate::descriptor::view(handle) else {
                    continue;
                };
                if let View::Placed(_, resource, desc) = &view {
                    let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
                    let len = crate::resource::placed_bytes(resource).unwrap_or(1);
                    if crate::texture::mapped_bytes(address as *const u8, len as usize) == 0 {
                        host.restore_pending_list_flip(item);
                        continue;
                    }
                }
                if sync.is_some() || origin != this_list {
                    let placed = crate::descriptor::host::placed_texture(&view);
                    if let Some(&View::Shader(resource, _)) = placed.as_ref().or(Some(&view)) {
                        let resource = resource as This;
                        let texture = crate::resource::host_resource(resource);
                        let title_fills = texture.is_some_and(crate::texture::title_written);
                        let first = match (&placed, &view) {
                            (Some(_), View::Placed(_, _, desc)) => crate::resource::first_mip(desc),
                            _ => 0,
                        };
                        if let (Some(sync), Some(copy)) = (sync.as_deref_mut(), crate::resource::host_copy(resource)) {
                            sync.keep.push(copy);
                        }
                        if title_fills
                            && !crate::texture::ahead::there(resource)
                            && (sync.is_some() || !crate::texture::unchanged(resource, first))
                        {
                            let was_staged = crate::texture::is_staged(resource);
                            let _ = crate::residency::take_staging_deferred();
                            readable(list, sampled.kind, &view);
                            let failed = crate::residency::take_staging_deferred() || crate::residency::upload_refused();
                            if !was_staged {
                                crate::texture::unstage(resource);
                            }
                            if failed {
                                host.restore_pending_list_flip(item);
                                continue;
                            }
                        } else if let Some(sync) = sync.as_deref_mut()
                            && title_fills
                            && texture.is_some_and(crate::pool::fresh)
                            && !crate::texture::ahead::there(resource)
                        {
                            sync.needs_gpu_settle = true;
                        }
                    }
                }
                if let Some(sync) = sync.as_deref_mut() {
                    sync.publish.push((index, handle, key));
                } else {
                    let _ = host.mirror(index, handle, true);
                }
                promoted += 1;
            }
        }
        if drained > 0 || settled || flipped > 0 || promoted > 0 {
            let n = RESCUED[0].fetch_add(1, Ordering::Relaxed) + 1;
            let all_drained = RESCUED[1].fetch_add(drained as u64, Ordering::Relaxed) + drained as u64;
            let all_flipped = RESCUED[2].fetch_add(flipped as u64, Ordering::Relaxed) + flipped as u64;
            let all_promoted = RESCUED[3].fetch_add(promoted as u64, Ordering::Relaxed) + promoted as u64;
            if n.is_power_of_two() {
                tracing::info!(
                    frame = crate::frame::current(),
                    flushes = n,
                    drained_ahead = all_drained,
                    flipped = all_flipped,
                    promoted_from_lists = all_promoted,
                    settled,
                    "flushed deferred texture stand-ins before decoration bake"
                );
            }
        }
    }

    /// Whether a graphics draw is a one-shot texture compositor / decoration
    /// bake whose bindless texture inputs must be flushed and up to date
    /// before recording the draw. Matches known bake pixel/geometry shaders
    /// and structurally detects depth-less 4+ MRT square atlas bakes
    /// (`>= 512x512`) so unseen NPC/head/clothing shader permutations never
    /// bake `neutral()` or `null` stand-ins into permanent ped textures.
    fn is_bake_draw(&self, p: &HostPipeline) -> bool {
        if p.is_bake_shader {
            return true;
        }
        self.depth == 0
            && self.targets.len() >= 4
            && self
                .targets
                .first()
                .and_then(|&t| crate::resource::texture_kind(t as This))
                .is_some_and(|(w, h, _)| w >= 512 && w == u64::from(h))
    }

    /// Runs the pass that uploads textures picked by index
    /// ([`State::heap_textures`]) where nothing has asked for it yet
    /// ([`early_budgets`]): once a frame for a few milliseconds, at the
    /// frame's first draw with a view heap set, and with a larger budget
    /// of its own before every draw whose pixel shader is one of the
    /// title's bake programs. For decoration bakes, uploads run synchronously
    /// on a dedicated internal command list and descriptors are published only
    /// after the GPU copy finishes so concurrent `VICTORY_THIN=1` lists can
    /// never submit a bake draw ahead of its texture uploads.
    fn early_textures(&self, list: &HostList, p: &HostPipeline, compute: bool) {
        let (early_ms, bake_ms) = early_budgets();
        if compute || (early_ms == 0 && bake_ms == 0) {
            return;
        }
        let is_bake = bake_ms > 0 && self.is_bake_draw(p);
        static FRAME: AtomicU64 = AtomicU64::new(u64::MAX);
        // The milliseconds this frame's bake draws have taken so far: a
        // frame has several, and together they get `bake_ms`.
        static BAKED_MS: AtomicU64 = AtomicU64::new(0);
        let frame = crate::frame::current();
        let first = FRAME.load(Ordering::Relaxed) != frame
            && FRAME.swap(frame, Ordering::Relaxed) != frame;
        if first {
            BAKED_MS.store(0, Ordering::Relaxed);
        }
        if !is_bake && !(first && early_ms > 0) {
            return;
        }
        let Some(heap) = self
            .heaps
            .iter()
            .filter(|&&h| h != 0)
            .map(|&h| crate::descriptor::heap(h as This))
            .find(|h| !h.samplers())
        else {
            return;
        };
        let Some(host) = heap.host() else {
            return;
        };
        if is_bake {
            let began = std::time::Instant::now();
            let mut bake_slot = BAKE_UPLOAD.lock().unwrap_or_else(|e| e.into_inner());
            let gpu = crate::host::host();
            if bake_slot.is_none()
                && let Some(gpu) = gpu
            {
                match gpu.new_list() {
                    Ok(upload_list) => *bake_slot = Some(BakeList(upload_list)),
                    Err(e) => tracing::warn!(error = %e, "no host list for synchronous bake uploads"),
                }
            }
            let exact = bake_exact();
            if let (Some(gpu), Some(BakeList(bake_list))) = (gpu, bake_slot.as_ref()) {
                let mut sync = BakeSync {
                    publish: Vec::new(),
                    keep: Vec::new(),
                    needs_gpu_settle: false,
                };
                if bake_settle() {
                    crate::host::settle_for_fence();
                }
                crate::texture::BAKING.set(exact);
                self.flush_for_bake(bake_list, host, Some(&mut sync));
                let left = bake_ms.saturating_sub(BAKED_MS.load(Ordering::Relaxed));
                let run_pass = left > 0
                    && (first
                        || !exact
                        || {
                            let (writes, noted) = host.texture_news();
                            noted || BAKE_SERVED.load(Ordering::Relaxed) != writes + 1
                        });
                let mut served = false;
                if run_pass {
                    let n = EARLY_TEXTURE_PASSES[1].fetch_add(1, Ordering::Relaxed) + 1;
                    if n.is_power_of_two() {
                        let [slots, due, ..] = HEAP_TEXTURES_QUEUE.each_ref().map(|c| c.load(Ordering::Relaxed));
                        tracing::info!(
                            frame,
                            bakes = n,
                            queued_at_the_last_pass = slots,
                            due_at_the_last_pass = due,
                            uploaded_so_far = HEAP_TEXTURES.load(Ordering::Relaxed),
                            "a draw of the title's decoration bake: textures picked by index are uploaded synchronously first (VICTORY_BAKE_TEXTURES_MS=0: not)"
                        );
                    }
                    BAKE_SERVED.store(0, Ordering::Relaxed);
                    PASS_BUDGET.set(Some((left, 2 << 30, true)));
                    served = self.heap_textures(bake_list, heap, host, Some(&mut sync));
                    PASS_BUDGET.set(None);
                }
                crate::texture::BAKING.set(false);
                // Drain the dedicated Copy Engine first (~0.8 ms) so brand-new placed
                // bake textures uploaded via `texture::ahead` are 100% resident in VRAM
                // without stalling behind a 35-42 ms graphics queue frame.
                let _ = crate::texture::ahead::drain();
                if bake_list.has_recorded_work() {
                    bake_list.close();
                    gpu.execute_sync_internal(bake_list);
                    bake_list.reset();
                } else if sync.needs_gpu_settle {
                    crate::host::settle_for_fence();
                }
                for (index, handle, key) in sync.publish {
                    let _ = host.publish_uploaded_slot(index, handle, key);
                }
                host.texture_views_remade();
                host.texture_slots_flip();
                drop(sync.keep);
                if run_pass && served && exact {
                    BAKE_SERVED.store(host.texture_news().0 + 1, Ordering::Relaxed);
                }
                BAKED_MS.fetch_add(began.elapsed().as_millis() as u64, Ordering::Relaxed);
                return;
            }
            // Fallback when no host GPU list can be created (e.g. headless tests).
            crate::texture::BAKING.set(exact);
            self.flush_for_bake(list, host, None);
            crate::texture::BAKING.set(false);
            let left = bake_ms.saturating_sub(BAKED_MS.load(Ordering::Relaxed));
            if left == 0 {
                return;
            }
            if !first && exact {
                let (writes, noted) = host.texture_news();
                if !noted && BAKE_SERVED.load(Ordering::Relaxed) == writes + 1 {
                    return;
                }
            }
            EARLY_TEXTURE_PASSES[1].fetch_add(1, Ordering::Relaxed);
            PASS_BUDGET.set(Some((left, 2 << 30, true)));
            crate::texture::BAKING.set(exact);
            let _ = self.heap_textures(list, heap, host, None);
            crate::texture::BAKING.set(false);
            PASS_BUDGET.set(None);
            BAKED_MS.fetch_add(began.elapsed().as_millis() as u64, Ordering::Relaxed);
            return;
        }
        let budget = if first && early_ms > 0 {
            (early_ms, 64 << 20)
        } else {
            return;
        };
        EARLY_TEXTURE_PASSES[0].fetch_add(1, Ordering::Relaxed);
        PASS_BUDGET.set(Some((budget.0, budget.1, false)));
        let _ = self.heap_textures(list, heap, host, None);
        PASS_BUDGET.set(None);
    }

    /// The queue's side of the card accounting line
    /// (`crate::resource::card_accounting`, which says what the line
    /// holds): the slots that are due, by what their texture has on the
    /// card. Off unless `VICTORY_CARD_ACCOUNTING=1`; then at the first pass
    /// that finds the card without room, and every five seconds after it.
    /// Nothing is made, uploaded or counted as used here. For 18,000 due
    /// slots: 18,000 looks at a title slot and at the texture it views, a
    /// lock each, some milliseconds of the thread that records the frame.
    fn card_accounting(
        heap: &crate::descriptor::Heap,
        host: &crate::descriptor::host::HostHeap,
        frame: u64,
        room: bool,
    ) {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var_os("VICTORY_CARD_ACCOUNTING").is_some_and(|v| v == "1")) {
            return;
        }
        // When the next line is due (0: none yet, the card has had room).
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let now = crate::host::now_ms().max(1);
        let next = NEXT.load(Ordering::Relaxed);
        // (With levels on demand the card may never be without room: the
        // lines then start with the first texture made that way.)
        let by_level = crate::tiles::STATS[4].load(Ordering::Relaxed) > 0;
        let due_now = if next == 0 { !room || by_level } else { now >= next };
        if !due_now || NEXT.compare_exchange(next, now + 5000, Ordering::Relaxed, Ordering::Relaxed).is_err() {
            return;
        }
        // Due slots; of them uploaded before; of them viewing nothing the
        // title fills; and the textures (each once) whose host copy is
        // alive, with their bytes on the card.
        let mut due = [0u64; 5];
        // Textures (each once) that never had a host copy, and ones whose
        // host copy was let go: where their memory is, and its bytes.
        let (mut never, mut gone) = (Vec::new(), Vec::new());
        let mut seen = std::collections::BTreeSet::new();
        for (index, uploaded) in host.texture_slots_all_due(frame) {
            due[0] += 1;
            due[1] += u64::from(uploaded);
            let state = match heap.handle(index).and_then(crate::descriptor::view) {
                Some(View::Placed(false, resource, desc)) if resource[0] != 1 => {
                    let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
                    match crate::resource::placed_known(address, &resource) {
                        Some(texture) => crate::resource::copy_state(texture),
                        // No title texture was made for it: the pass never
                        // got as far as making one.
                        None => Some((0, crate::resource::placed_bytes(&resource).unwrap_or(0), address)),
                    }
                }
                Some(View::Shader(object, _)) if crate::resource::title_fills(object as This) => {
                    crate::resource::copy_state(object as This)
                }
                _ => None,
            };
            let Some((state, bytes, memory)) = state else {
                due[2] += 1;
                continue;
            };
            if !seen.insert(memory) {
                continue;
            }
            match state {
                2 => {
                    due[3] += 1;
                    due[4] += bytes;
                }
                1 => gone.push((memory, bytes)),
                _ => never.push((memory, bytes)),
            }
        }
        crate::resource::card_accounting(room, due, never, gone);
    }

    /// The texture side of [`State::heap_buffers`]: textures the title fills
    /// itself (streamed pages, layout-library copies) whose views sit in the
    /// view heap are created (placed textures have no host texture until
    /// something reads them) and uploaded, as a table read would do, for
    /// shaders that pick them by a computed index. Within a budget of bytes
    /// per frame and in all; the rest waits for later lists and frames.
    /// The most recently written slots first (`TextureQueue::due`); slots
    /// draws read through tables are not in the queue.
    /// shortcut: uploaded once, and again only when the title rewrites the
    /// slot. A placed texture not all mapped yet is uploaded with what is
    /// there and looked at again (1, 2, 4, ... frames later, at most about
    /// a second): uploaded again when more of it is mapped. Pages mapped
    /// in place of others, and contents changed with no descriptor write,
    /// are missed (hook the page-mapping events for those).
    /// `VICTORY_HEAP_TEXTURES=0` turns it off.
    fn heap_textures(
        &self,
        list: &HostList,
        heap: &crate::descriptor::Heap,
        host: &crate::descriptor::host::HostHeap,
        sync: Option<&mut BakeSync>,
    ) -> bool {
        let wants_priority = sync.is_some() || crate::texture::BAKING.get();
        if wants_priority {
            BAKE_WANTED.store(true, Ordering::Release);
        }
        let _guard = HEAP_TEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if wants_priority {
            BAKE_WANTED.store(false, Ordering::Release);
        }
        Self::heap_textures_run(Some(list), heap, host, sync, None, None)
    }

    fn heap_textures_run(
        list: Option<&HostList>,
        heap: &crate::descriptor::Heap,
        host: &crate::descriptor::host::HostHeap,
        mut sync: Option<&mut BakeSync>,
        mut only_slots: Option<(Vec<(u32, u64)>, &mut Vec<(u32, u64)>)>,
        mut fallback_out: Option<(&std::collections::HashSet<u32>, &mut Vec<(u32, u64)>)>,
    ) -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var_os("VICTORY_HEAP_TEXTURES").is_none_or(|v| v != "0")) {
            return true;
        }
        let memory = crate::host::host().and_then(|h| h.video_memory());
        // `VICTORY_TEXTURE_STAGE_MB` sets it: a backlog of tens of thousands of
        // textures (a scene's first minutes) then drains in fewer frames.
        static PER_FRAME_MB: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
        let asked = *PER_FRAME_MB.get_or_init(|| {
            std::env::var("VICTORY_TEXTURE_STAGE_MB").ok().and_then(|v| v.trim().parse::<u64>().ok())
        });
        let per_frame = match asked {
            Some(mb) => mb << 20,
            None => {
                let base = staging_budget_per_frame(memory.map(|[budget, ..]| budget));
                if crate::residency::limited_host_ram() {
                    base.min(128 << 20)
                } else {
                    base
                }
            }
        };
        static FRAME: AtomicU64 = AtomicU64::new(u64::MAX);
        static SPENT: AtomicU64 = AtomicU64::new(0);
        let frame = crate::frame::current();
        if FRAME.load(Ordering::Relaxed) != frame && FRAME.swap(frame, Ordering::Relaxed) != frame {
            SPENT.store(0, Ordering::Relaxed);
        }
        let mut room = crate::resource::room(memory);
        let mut since_asked = 0u64;
        if !room {
            HEAP_TEXTURES_FULL.fetch_add(1, Ordering::Relaxed);
            once!("textures picked by index: the card has no room for more; they wait");
        }
        let mut refused = 0;
        let mut small_made = 0u32;
        let baking = crate::texture::BAKING.get();
        let required = PASS_BUDGET.get().is_some_and(|(_, _, bake)| bake);
        let async_pass = list.is_none();
        let fallback_only = only_slots.is_some();
        let frame_pass = !required && !baking && sync.is_none() && !async_pass && !fallback_only;
        static WORLD_TEXTURES_RUNNING: std::sync::atomic::AtomicBool =
            std::sync::atomic::AtomicBool::new(false);
        if frame_pass && PASS_BUDGET.get().is_none() {
            WORLD_TEXTURES_RUNNING.store(true, Ordering::Relaxed);
        }
        static CATCHUP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let catchup = *CATCHUP.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_CATCHUP").is_none_or(|v| v != "0"));
        let pressured = crate::residency::pressured();
        let vram_budget = memory.map(|[budget, ..]| budget);
        if frame_pass
            && let Some(cap) = texspk_pass_ms()
            && PASS_FRAME.load(Ordering::Relaxed) == frame
        {
            let max_cap = texspk_cap_ms(cap, vram_budget, room, pressured, catchup && room && !pressured);
            if PASS_FRAME_NANOS.load(Ordering::Relaxed) >= max_cap.saturating_mul(1_000_000) {
                host.texture_views_remade();
                host.texture_slots_flip();
                return false;
            }
        }
        let (due, due_known, on_time) = if let Some((ref mut slots, _)) = only_slots {
            let taken = std::mem::take(slots);
            let n = taken.len();
            (taken, vec![None; n], n)
        } else {
            if room {
                host.texture_slots_room(frame);
                crate::resource::grow_small(GROW_PER_PASS);
            } else if let Some(free) = crate::pool::texture_room().checked_sub(GROW_KEEP_FREE).filter(|&f| f > 0) {
                crate::resource::grow_small(free.min(GROW_PER_PASS));
            }
            host.texture_slots_remapped(frame);
            if baking {
                host.texture_slots_bake_written(frame);
            }
            host.texture_slots_short(frame);
            host.texture_views_remade();
            host.texture_slots_flip();
            if room {
                host.texture_slots_waiting(frame);
            }
            static BAKE_RECENT_FRAMES: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
            let recent_frames = *BAKE_RECENT_FRAMES.get_or_init(|| {
                std::env::var("VICTORY_BAKE_RECENT_FRAMES")
                    .ok()
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .unwrap_or(12)
            });
            let (due, due_known, census, on_time) =
                if baking && recent_frames > 0 && WORLD_TEXTURES_RUNNING.load(Ordering::Relaxed) {
                    static AHEAD: AtomicU64 = AtomicU64::new(u64::MAX);
                    let again = AHEAD.swap(frame, Ordering::Relaxed) == frame;
                    host.texture_slots_due_for_bake(
                        frame,
                        frame + BAKE_AHEAD[usize::from(again)],
                        recent_frames,
                    )
                } else {
                    let (mut due, mut due_known, census) =
                        host.texture_slots_due_known(frame, if baking { 1 << 16 } else { 4096 });
                    let on_time = due.len();
                    if baking {
                        let known: std::collections::HashSet<u32> =
                            due.iter().map(|&(index, _)| index).collect();
                        static AHEAD: AtomicU64 = AtomicU64::new(u64::MAX);
                        let again = AHEAD.swap(frame, Ordering::Relaxed) == frame;
                        let (ahead, ahead_known, _) = host.texture_slots_due_known(
                            frame + BAKE_AHEAD[usize::from(again)],
                            1 << 16,
                        );
                        for (slot, chk) in ahead.into_iter().zip(ahead_known) {
                            if !known.contains(&slot.0) {
                                due.push(slot);
                                due_known.push(chk);
                            }
                        }
                    }
                    (due, due_known, census, on_time)
                };
            HEAP_TEXTURES_WAITING.store(census[0], Ordering::Relaxed);
            for (count, now) in HEAP_TEXTURES_QUEUE.iter().zip(census) {
                count.store(now, Ordering::Relaxed);
            }
            Self::card_accounting(heap, host, frame, room);
            (due, due_known, on_time)
        };
        static PASSED: AtomicU64 = AtomicU64::new(0);
        let now = crate::host::now_ms();
        let took = now.saturating_sub(PASSED.swap(now, Ordering::Relaxed)).max(1);
        let most = (4000 / took).clamp(16, 256);
        let sampled = UsedResource {
            kind: ResourceType::Srv,
            root: RootType::Table,
            table_offset_dwords: 0,
            lower_bound: 0,
            stride: 0,
            dwords: 8,
            user_data: 0,
            slot: 0,
        };
        static SPAN_MS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        let span = std::time::Duration::from_millis(*SPAN_MS.get_or_init(|| {
            std::env::var("VICTORY_TEXTURE_STAGE_MS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(250)
        }));
        let catchup_active = catchup && on_time >= 1024;
        let (per_frame, span) = if catchup_active { (per_frame * 3, span * 3) } else { (per_frame, span) };
        let (span, bytes_at_most) = match PASS_BUDGET.get() {
            Some((ms, bytes, _)) => {
                (std::time::Duration::from_millis(ms), SPENT.load(Ordering::Relaxed).saturating_add(bytes))
            }
            None => (span, per_frame),
        };
        let span = if async_pass {
            // Short chunks on `victory-heap-tex` so `SHADER_HEAPS.read()` and
            // `HEAP_TEX_LOCK` are released every <= 4 ms while draining up to
            // 4 chunks (16 ms) off the frame critical path.
            span.min(std::time::Duration::from_millis(4))
        } else if fallback_only {
            // Tight sync ceiling for rare non-ahead fallback slots on `victory-thin`.
            span.min(std::time::Duration::from_micros(1500))
        } else {
            match texspk_pass_ms() {
                Some(cap) if frame_pass => {
                    if PASS_FRAME.swap(frame, Ordering::Relaxed) != frame {
                        PASS_FRAME_NANOS.store(0, Ordering::Relaxed);
                    }
                    let cap = texspk_cap_ms(cap, vram_budget, room, pressured, catchup_active);
                    pass_span_left(span, cap, PASS_FRAME_NANOS.load(Ordering::Relaxed))
                }
                _ => span,
            }
        };
        let bytes_at_most = if required || asked.is_some() {
            bytes_at_most
        } else {
            crate::residency::prefetch_limit(
                bytes_at_most,
                pressured,
                crate::residency::critical_commit(),
                crate::residency::limited_host_ram(),
                crate::texture::live_staging_bytes(),
            )
        };

        let began = std::time::Instant::now();
        if sync.is_none() && !async_pass && !fallback_only {
            BAKE_SERVED.store(0, Ordering::Relaxed);
        }
        let mut served = true;
        let batch_queue = queue_batch() && !fallback_only;
        let mut tells = Tells {
            host,
            told: Vec::with_capacity(Tells::BATCH),
        };
        let mut broke_at: Option<(u32, u64)> = None;
        let mut iter = due.into_iter().zip(due_known);
        for ((index, write), known_checked) in iter.by_ref() {
            use crate::descriptor::host::Told;
            if async_pass && fallback_out.as_ref().is_some_and(|(skip, _)| skip.contains(&index)) {
                continue;
            }
            if (async_pass && BAKE_WANTED.load(Ordering::Acquire))
                || SPENT.load(Ordering::Relaxed) >= bytes_at_most
                || span.is_zero()
                || began.elapsed() > span
            {
                served = false;
                broke_at = Some((index, write));
                break;
            }
            let mut again_in = RECHECK_FRAMES[0];
            let mut changed_in_place = false;
            let checked = if batch_queue {
                known_checked
            } else {
                host.texture_slot_checked(index, write)
            };
            if let Some(mut checked) = checked {
                let TextureRecheck { address: at, bytes: len, fingerprint, unchanged_looks, uploaded, .. } =
                    checked;
                if crate::texture::fingerprint(at, len) == fingerprint {
                    HEAP_TEXTURES_RECHECKED[0].fetch_add(1, Ordering::Relaxed);
                    match next_texture_recheck(unchanged_looks, checked.changed_in_place) {
                        Some((looks, wait)) => {
                            checked.unchanged_looks = looks;
                            tells.tell(index, write, Told::Recheck(frame + wait, checked));
                        }
                        None => tells.tell(index, write, Told::Done(None)),
                    }
                    continue;
                }
                changed_in_place = true;
                if recheck_soon() {
                    again_in = 1;
                }
                let n = HEAP_TEXTURES_RECHECKED[1].fetch_add(1, Ordering::Relaxed);
                if n < 200 || n.is_multiple_of(1000) {
                    // Whether its pages are the title's at other addresses
                    // too: what is written there is told of there alone.
                    let elsewhere = crate::inplace::shown_elsewhere(at as usize & !0xffff, (at + len) as usize);
                    let first = heap.handle(index).and_then(crate::descriptor::view).map_or(0, |view| match view {
                        View::Placed(false, _, desc) => crate::resource::first_mip(&desc),
                        _ => 0,
                    });
                    tracing::warn!(
                        first_level = first,
                        blocks_shown_elsewhere = elsewhere.len(),
                        slot = index,
                        address = format_args!("{at:#x}"),
                        bytes = len,
                        frames_after_upload = frame.saturating_sub(uploaded),
                        looks = unchanged_looks,
                        changed = n + 1,
                        "a texture picked by index changed after its upload with nothing to tell of it: uploaded again"
                    );
                }
            }
            let schedule_recheck = |tells: &mut Tells<'_>, address, bytes| {
                tells.tell(
                    index,
                    write,
                    Told::Recheck(
                        frame + again_in,
                        TextureRecheck {
                            address,
                            bytes,
                            fingerprint: crate::texture::fingerprint(address, bytes),
                            unchanged_looks: 0,
                            uploaded: frame,
                            changed_in_place,
                        },
                    ),
                );
            };
            let mut partly = None;
            let mut there = None;
            if let Some(View::Placed(false, resource, desc)) = heap.handle(index).and_then(crate::descriptor::view) {
                let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
                let first = crate::resource::first_mip(&desc);
                let len = crate::resource::placed_bytes_from(&resource, first).unwrap_or(1);
                let mapped = crate::texture::mapped_bytes(address as *const u8, len as usize);
                if mapped == 0 {
                    HEAP_TEXTURES_AWAY.fetch_add(1, Ordering::Relaxed);
                    // Streamed out: what the slot showed is let go.
                    host.texture_slot_gone(index);
                    tells.tell(index, write, Told::Later(frame, most));
                    continue;
                }
                host.texture_slot_here(index);
                there = Some(mapped);
                if mapped < len {
                    if mapped <= host.texture_slot_mapped(index) {
                        HEAP_TEXTURES_PARTLY[0].fetch_add(1, Ordering::Relaxed);
                        tells.tell(index, write, Told::Later(frame, most));
                        continue;
                    }
                    if !crate::texture::committed(address as *const u8, 1) {
                        HEAP_TEXTURES_PARTLY[2].fetch_add(1, Ordering::Relaxed);
                    }
                    partly = Some(mapped);
                }
            }
            // A texture object the host renders to or writes holds the
            // host's own contents: nothing to bring up to date, and this
            // pass is no use of it (its host copy is made when something
            // uses it, and its slots then: `descriptor::make_waiting`).
            if let Some(View::Shader(object, _)) = heap.handle(index).and_then(crate::descriptor::view)
                && crate::resource::buffer_bytes(object as This).is_none()
                && !crate::resource::title_fills(object as This)
            {
                tells.tell(index, write, Told::Done(None));
                continue;
            }
            let mut only_free = None;
            if !room {
                let has_its_texture = reupload_when_full()
                    && heap.handle(index).is_some_and(|handle| host.texture_slot_made_from(index, handle));
                let fits = !has_its_texture
                    && fill_free_pieces()
                    && heap.handle(index).and_then(crate::descriptor::view).is_some_and(|view| match view {
                        View::Placed(false, resource, desc) if resource[0] != 1 => {
                            crate::resource::placed_bytes_from(&resource, crate::resource::first_mip(&desc))
                                .is_some_and(|len| crate::pool::fits_free(len.next_multiple_of(64 << 10)))
                        }
                        _ => false,
                    });
                if fits {
                    only_free = Some(crate::pool::only_free_pieces());
                    let n = HEAP_TEXTURES_IN_FREE_PIECES.fetch_add(1, Ordering::Relaxed) + 1;
                    if n == 1 || n.is_multiple_of(500) {
                        tracing::info!(
                            so_far = n,
                            piece_gone = HEAP_TEXTURES_IN_FREE_PIECES_MISSED.load(Ordering::Relaxed),
                            slot = index,
                            "a texture is made in a free piece of the blocks although the card has no room for new ones"
                        );
                    }
                }
                let small = !has_its_texture
                    && !fits
                    && crate::resource::small_when_full()
                    && if small_made >= SMALL_PER_PASS {
                        crate::resource::SMALL_WHY[7].fetch_add(1, Ordering::Relaxed);
                        false
                    } else if !crate::resource::small_room(memory) {
                        crate::resource::SMALL_WHY[8].fetch_add(1, Ordering::Relaxed);
                        false
                    } else {
                        match heap.handle(index).and_then(crate::descriptor::view) {
                            Some(View::Shader(object, _)) => crate::resource::make_small(object as This),
                            Some(View::Placed(false, resource, desc)) if resource[0] != 1 => {
                                let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
                                crate::resource::texture_at(address, &resource)
                                    .is_some_and(crate::resource::make_small)
                            }
                            ref other => {
                                crate::resource::SMALL_WHY[9].fetch_add(1, Ordering::Relaxed);
                                let kind = match other {
                                    None => 0,
                                    Some(View::Placed(false, ..)) => 1,
                                    Some(View::Unordered(..) | View::Placed(true, ..)) => 2,
                                    Some(_) => 3,
                                };
                                crate::resource::SMALL_NO_VIEW[kind].fetch_add(1, Ordering::Relaxed);
                                false
                            }
                        }
                    };
                if small {
                    small_made += 1;
                } else if !has_its_texture && !fits {
                    refused += 1;
                    if full_card_pass() {
                        tells.tell(index, write, Told::Held(frame + most));
                        if refused > 1024 {
                            break;
                        }
                    } else if refused > 256 {
                        break;
                    }
                    continue;
                } else if has_its_texture {
                    let n = HEAP_TEXTURES_REUPLOADED_FULL.fetch_add(1, Ordering::Relaxed) + 1;
                    if n == 1 || n.is_multiple_of(500) {
                        tracing::info!(
                            so_far = n,
                            slot = index,
                            "a texture already on the card is brought up to date although the card has no room for new ones"
                        );
                    }
                }
            }
            // Gate new host texture creation / staging on commit reserve after
            // `mapped == 0` reclamation (`texture_slot_gone`) has run, and
            // before mirroring a slot to an unuploaded texture.
            if !crate::residency::admit_texture_pass(required) {
                served = false;
                broke_at = Some((index, write));
                break;
            }
            // A slot that shows the texture by an earlier view of it (one
            // from another level) goes on doing so until the upload of what
            // the new one shows has run.
            let sync_bake = sync.is_some();
            let shows_other = !baking
                && !sync_bake
                && crate::resource::held_only()
                && heap.handle(index).is_some_and(|handle| host.texture_slot_shows_other(index, handle));
            // A slot that shows nothing of it yet, or something else, shows it
            // when the upload has run too.
            let late = !shows_other
                && !baking
                && !sync_bake
                && crate::descriptor::host::show_after()
                && heap.handle(index).is_some_and(|handle| !host.texture_slot_made_from(index, handle));
            let (view, bake_key) = if sync_bake {
                match heap.handle(index).and_then(|handle| host.prepare_bake_slot(index, handle)) {
                    Some((view, key)) => (Some(view), Some(key)),
                    None => (None, None),
                }
            } else {
                let view = heap.handle(index).and_then(|handle| {
                    if shows_other || late { crate::descriptor::view(handle) } else { host.mirror(index, handle, true) }
                });
                (view, None)
            };
            let at_once = || {
                if (late || bake_key.is_some()) && let Some(handle) = heap.handle(index) {
                    let _ = host.mirror(index, handle, true);
                }
            };
            let placed = view.as_ref().and_then(crate::descriptor::host::placed_texture);
            if crate::residency::upload_refused() {
                served = false;
                broke_at = Some((index, write));
                break;
            }
            let resource = match placed.as_ref().or(view.as_ref()) {
                Some(&View::Shader(resource, _)) => resource as This,
                _ => {
                    at_once();
                    tells.tell(index, write, Told::Done(None));
                    continue;
                }
            };
            let texture = crate::resource::host_resource(resource);
            if only_free.take().is_some() && texture.is_none() {
                HEAP_TEXTURES_IN_FREE_PIECES_MISSED.fetch_add(1, Ordering::Relaxed);
                tells.tell(index, write, Told::Held(frame + most));
                continue;
            }
            if crate::residency::upload_refused() {
                served = false;
                broke_at = Some((index, write));
                break;
            }
            let title_fills = texture.is_some_and(crate::texture::title_written);
            if !title_fills {
                at_once();
                // a render target, a depth or unordered access texture: the host's own
                tells.tell(index, write, Told::Done(None));
                continue;
            }
            // A texture that has a staging buffer now is one draws read
            // through a table: they upload it, and check it at every
            // submission that samples it.
            let tabled = crate::texture::is_staged(resource);
            // The host copy holds these very bytes: nothing to upload.
            let first = match (&placed, &view) {
                (Some(_), Some(View::Placed(_, _, desc))) => crate::resource::first_mip(desc),
                _ => 0,
            };
            let same = !tabled && crate::texture::unchanged(resource, first);
            if same {
                HEAP_TEXTURES_SAME.fetch_add(1, Ordering::Relaxed);
                if let (Some(sync), Some(key), Some(handle)) = (sync.as_deref_mut(), bake_key, heap.handle(index)) {
                    if let Some(copy) = crate::resource::host_copy(resource) {
                        sync.keep.push(copy);
                    }
                    if texture.is_some_and(crate::pool::fresh) && !crate::texture::ahead::there(resource) {
                        sync.needs_gpu_settle = true;
                    }
                    sync.publish.push((index, handle, key));
                } else {
                    if shows_other && let Some(handle) = heap.handle(index) {
                        let _ = host.mirror(index, handle, true);
                    }
                    // Its bytes are in, or on the way there in a list before.
                    if late && texture.is_some_and(crate::pool::fresh) && !crate::texture::ahead::there(resource) {
                        if let Some(list) = list {
                            if let Some(handle) = heap.handle(index) {
                                host.texture_slot_show_after(list, index, handle);
                            }
                        } else {
                            if let Some((_, fallbacks)) = fallback_out.as_mut() {
                                fallbacks.push((index, write));
                            }
                            continue;
                        }
                    } else {
                        at_once();
                    }
                }
                let again = partly.map(|mapped| (frame + 1, mapped));
                let memory = if again.is_none() && heap_recheck() { crate::texture::title_span(resource, first) } else { None };
                match memory {
                    Some((at, len)) => schedule_recheck(&mut tells, at, len),
                    None => tells.tell(index, write, Told::Done(again)),
                }
                continue;
            }
            // The first upload of a brand-new host texture no list has used
            // (first-time `late` slots, `sync_bake` slots via dedicated 0.8 ms
            // Copy Engine + `ahead::drain()`, and `shows_other` mip-upgrade
            // replacements): on the async copy queue.
            // (`ahead::take` checks `copy.ahead` lock-free before `pool::fresh`.)
            let ahead = if (late
                || (sync_bake && partly.is_none())
                || (shows_other && crate::texture::ahead::grown_on() && partly.is_none()))
                && !tabled
                && texture.is_some()
            {
                crate::texture::ahead::take(resource, first, there.filter(|_| partly.is_none()).unwrap_or(u64::MAX))
            } else {
                None
            };
            if let Some(ahead) = &ahead {
                use crate::texture::ahead::Taken;
                let (Taken::New(job) | Taken::Known(job)) = ahead;
                if !sync_bake && let Some(handle) = heap.handle(index) {
                    if shows_other {
                        host.texture_slot_flip_ahead(job, index, handle);
                    } else {
                        host.texture_slot_show_ahead(job, index, handle);
                    }
                }
                if let Taken::New(job) = ahead {
                    crate::texture::ahead::send(job);
                }
            }
            if ahead.is_none() && crate::residency::upload_refused() {
                served = false;
                broke_at = Some((index, write));
                break;
            }
            if ahead.is_none() && list.is_none() {
                if crate::texture::ahead::is_full() {
                    served = false;
                    break;
                }
                if let Some((_, fallbacks)) = fallback_out.as_mut() {
                    fallbacks.push((index, write));
                }
                continue;
            }
            let shows_other = shows_other && ahead.is_none();
            let late = late && ahead.is_none();
            let _ = crate::residency::take_staging_deferred();
            if let Some(view) = &view
                && ahead.is_none()
                && let Some(list) = list
            {
                // (What was found mapped of it a moment ago is not asked
                // again, unless the host copy may need more.)
                crate::texture::PICKING.set(Some(there.filter(|_| partly.is_none()).unwrap_or(u64::MAX)));
                readable(list, sampled.kind, view);
                crate::texture::PICKING.set(None);
            }
            // A failed or deferred staging allocation leaves this slot due.
            // Publishing it or marking it served would lose the only retry for
            // some materials.
            if ahead.is_none()
                && (crate::residency::take_staging_deferred() || crate::residency::upload_refused())
            {
                served = false;
                broke_at = Some((index, write));
                break;
            }
            if let (Some(sync), Some(key), Some(handle)) = (sync.as_deref_mut(), bake_key, heap.handle(index)) {
                if let Some(copy) = crate::resource::host_copy(resource) {
                    sync.keep.push(copy);
                }
                sync.publish.push((index, handle, key));
            }
            if shows_other && let Some(list) = list && let Some(handle) = heap.handle(index) {
                host.texture_slot_flip(list, index, handle);
            }
            if late && let Some(list) = list && let Some(handle) = heap.handle(index) {
                host.texture_slot_show_after(list, index, handle);
            }
            #[cfg(feature = "diagnostics")]
            if let Some(list) = list
                && crate::book::on()
                && let Some(texture) = texture.filter(|t| crate::pool::fresh(t))
            {
                use windows::core::Interface;
                let raw = texture.as_raw() as usize;
                let asked = crate::host::submissions();
                list.defer_host(move || {
                    let (started, finished) = crate::host::submissions();
                    crate::book::note(raw, || {
                        format!(
                            "; upload for slot {index} recorded at submissions {asked:?}, sent as submission {started} (finished {finished}) at {:.3} s",
                            crate::host::now_ms() as f64 / 1e3
                        )
                    });
                });
            }
            // A texture view the host refuses removes the device: name it.
            static GONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
            if !GONE.load(Ordering::Relaxed)
                && let Some(why) = crate::descriptor::host::device_removed()
            {
                GONE.store(true, Ordering::Relaxed);
                let text: String = format!("{view:?}").chars().take(300).collect();
                tracing::error!(why, slot = index, "the host device went while textures picked by index were made ready; last: {text}");
                crate::host::log_removal_context();
                return false;
            }
            let (bytes, whole) = crate::texture::staged(resource, there.is_none()).unwrap_or((0, true));
            let again = match partly {
                Some(mapped) => Some((frame + 1, mapped)),
                None => (!whole).then_some((frame + 120, 0)),
            };
            if again.is_some() {
                HEAP_TEXTURES_PARTLY[1].fetch_add(1, Ordering::Relaxed);
            }
            if tabled {
                HEAP_TEXTURES_TABLED.fetch_add(1, Ordering::Relaxed);
                tells.tell(index, write, Told::Done(again));
                continue;
            }
            let memory = if again.is_none() && heap_recheck() {
                crate::texture::staged_memory(resource)
            } else {
                None
            };
            crate::texture::unstage(resource);
            SPENT.fetch_add(bytes, Ordering::Relaxed);
            since_asked += bytes;
            if room && since_asked >= 32 << 20 {
                since_asked = 0;
                room = crate::resource::room(crate::host::host().and_then(|h| h.video_memory()));
            }
            HEAP_TEXTURE_BYTES.fetch_add(bytes, Ordering::Relaxed);
            HEAP_TEXTURES.fetch_add(1, Ordering::Relaxed);
            match memory {
                // Whole and uploaded: looked at again (see above).
                Some((at, len)) => schedule_recheck(&mut tells, at, len),
                None => tells.tell(index, write, Told::Done(again)),
            }
        }
        if let Some(slot) = broke_at
            && let Some((_, unserved)) = only_slots.as_mut()
        {
            unserved.push(slot);
            unserved.extend(iter.map(|(s, _)| s));
        }
        tells.flush();
        if sync.is_none() && baking && served {
            BAKE_SERVED.store(host.texture_news().0 + 1, Ordering::Relaxed);
        }
        if frame_pass && texspk_pass_ms().is_some() {
            PASS_FRAME_NANOS.fetch_add(began.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        served
    }

    /// For the frame listing, after a dropped dispatch's line: its group
    /// counts and the compute root arguments it was recorded with (root
    /// constants as hex dwords, root views with the title buffer they
    /// point into). A program that does not translate has no bindings to
    /// list; these say which memory it would have read and written (the
    /// ray-tracing structure builder passes its buffers this way).
    #[cfg(feature = "diagnostics")]
    fn list_dropped_roots(&self, groups: [u32; 3]) {
        crate::capture::op(0, || {
            use std::fmt::Write;
            let [x, y, z] = groups;
            let mut text = format!("  its roots ({x}x{y}x{z}):");
            for (slot, root) in self.compute.iter().enumerate() {
                match root {
                    Root::None => {}
                    Root::Table(a) => {
                        let _ = write!(text, " {slot}=table {a:#x}");
                    }
                    Root::Constants(v) => {
                        let _ = write!(text, " {slot}=constants {:x?}", &v[..v.len().min(48)]);
                    }
                    Root::View(a) => {
                        let _ = write!(text, " {slot}=view {a:#x}");
                        match crate::shadow::extent(*a) {
                            Some((start, len)) => {
                                let _ = write!(text, " in buffer {start:#x}+{len:#x}");
                            }
                            None => text.push_str(" in no buffer"),
                        }
                    }
                }
            }
            text
        });
    }

    /// Diagnostics: what kind of dispatch `p` is, for the stamps around it.
    #[cfg(feature = "diagnostics")]
    fn stamp_kind(&self, p: &HostPipeline) -> crate::host::rtstamps::Kind {
        use crate::host::rtstamps::Kind;
        if crate::pipeline::is_builder(self.pipeline as This) {
            Kind::Builder
        } else if p.stages.iter().any(|s| s.uses_memory || s.uses_rtas) {
            Kind::Walks
        } else {
            Kind::Other
        }
    }

    /// Runs a dispatch on the host.
    pub(crate) fn dispatch(&mut self, list: &HostList, x: u32, y: u32, z: u32, flags: u32) {
        // It may write the arguments a window holds clamped.
        self.window = None;
        #[cfg(feature = "diagnostics")]
        if crate::pipeline::is_skipped(self.pipeline as This) {
            DROPPED.fetch_add(1, Ordering::Relaxed);
            crate::pipeline::note_drop(self.pipeline as This);
            return;
        }
        // The ray-tracing structure builder's stages run all or none.
        if crate::pipeline::is_builder(self.pipeline as This) && !crate::pipeline::builder_runs() {
            DROPPED.fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            {
                crate::pipeline::note_why("a stage of the ray-tracing structure builder, which is off".to_owned());
                self.list_dropped_roots([x, y, z]);
            }
            return;
        }
        let Some(p) = self.current_pipeline() else {
            once!(
                pipeline = format_args!("{:#x}", self.pipeline),
                "a dispatch without a host pipeline dropped"
            );
            DROPPED.fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            {
                crate::pipeline::note_drop(self.pipeline as This);
                self.list_dropped_roots([x, y, z]);
            }
            return;
        };
        if !p.compute {
            once!("a dispatch with a graphics pipeline");
            return;
        }
        self.march(list, p);
        // Counted in threads: whole groups of them, and the program is told
        // how many of the last one run, where it asks (its `bind` set that to
        // all of them).
        let size = (flags & THREAD_DIMENSIONS != 0 && thread_dimensions())
            .then(|| p.stages.first().and_then(|s| s.translated().threads))
            .flatten();
        let threads = [x, y, z];
        let [x, y, z] = size.map_or(threads, |size| dispatch_groups(threads, size));
        if !self.bind_grid(list, p, true, Some([x, y, z])) {
            DROPPED.fetch_add(1, Ordering::Relaxed);
            // A stage of the structure builder that cannot be bound is a
            // dropped stage: the others stop too.
            if crate::pipeline::is_builder(self.pipeline as This) {
                crate::pipeline::builder_rests("one of its dispatches could not be bound");
            }
            return;
        }
        #[cfg(feature = "diagnostics")]
        list.note_op(|| self.op_text(format!("dispatch {x}x{y}x{z}"), true));
        #[cfg(feature = "diagnostics")]
        if crate::pipeline::is_builder(self.pipeline as This) {
            crate::capture::op(list as *const _ as usize, || format!("builder {}", p.name));
            self.list_dropped_roots([x, y, z]);
        }
        if size.is_some() {
            if !crate::pipeline::is_builder(self.pipeline as This) {
                once!(pipeline = p.name, "a dispatch counted in threads that is not the structure builder's");
            }
            if let Some((param, word)) = compute_word(p, victory_shader::emit::USER_DISPATCH_THREADS_X) {
                // SAFETY: an open list; the root signature has the word.
                unsafe { list.list.SetComputeRoot32BitConstant(param, threads[0], word) };
                self.invalidate_root_consts(true, param);
            }
        }
        note_defrag(p, Some(u64::from(x) * u64::from(y) * u64::from(z)));
        if crate::rr::enabled() || crate::streamline::fg_camera_wanted() {
            self.observe_rr_dispatch(p);
        }
        #[cfg(feature = "diagnostics")]
        let stamp = crate::host::rtstamps::before(&list.list);
        let t_api = prof_start();
        // SAFETY: an open list with everything set.
        unsafe { list.list.Dispatch(x, y, z) };
        prof_end(PROF_API, t_api);
        #[cfg(feature = "diagnostics")]
        if stamp.is_some() {
            crate::host::rtstamps::after(&list.list, stamp, self.stamp_kind(p), p.pso.as_raw() as usize, &p.name);
        }
        self.buffers_written();
        DISPATCHED.fetch_add(1, Ordering::Relaxed);
        if let Some(role) = p.stages.first().and_then(|s| s.shader.ambient)
            && crate::ambient::on()
            && self.ambient(list, p, role)
        {
            self.host_pipeline = 0;
            self.host_roots[1] = 0;
            self.clear_root_bindings(true);
        }
    }

    /// Before a dispatch of `p` that reads the in-scatter marched along rays
    /// (`crate::ambient::MARCH`), with `VICTORY_AMBIENT_MARCH` on: that image
    /// held to the light of the room. The list then has our heap, root
    /// signature and pipeline, so `bind` sets the title's again.
    fn march(&mut self, list: &HostList, p: &HostPipeline) {
        use crate::ambient::{MARCH, Role};
        let Some(s) = p.stages.first().filter(|s| s.shader.ambient == Some(Role::March)) else {
            return;
        };
        if crate::ambient::march() == 0.0 || !crate::ambient::on() {
            return;
        }
        let mut any = false;
        for (slot, offset) in MARCH {
            let reads = s.translated().used.iter().any(|u| {
                u.kind == ResourceType::Srv && u.root == RootType::Table && (u.slot, u.table_offset_dwords) == (slot, offset)
            });
            let Some(Root::Table(table)) = self.roots_ref(true).get(usize::from(slot)) else {
                continue;
            };
            if reads
                && let Some(View::Shader(r, _)) = crate::descriptor::view(table + u64::from(offset) * 4)
                && r != 0
            {
                any |= crate::ambient::clear_march(list, r as This);
            }
        }
        if any {
            self.host_pipeline = 0;
            self.host_roots = [0; 2];
            self.clear_root_bindings(true);
            self.clear_root_bindings(false);
            self.host_heaps_set = false;
        }
    }

    /// Which surfaces a dispatch of the reflections' miss program (`CS_RayMiss`) is of: its first
    /// root constant (`crate::ambient::MISS_OPAQUE`, `MISS_ALPHA`, then water's); `u32::MAX` if unknown.
    fn miss_layer(&self, p: &HostPipeline) -> u32 {
        p.stages
            .first()
            .map(|s| s.translated())
            .and_then(|t| t.used.iter().find(|u| u.root == RootType::Constants))
            .and_then(|u| match self.roots_ref(true).get(usize::from(u.slot)) {
                Some(Root::Constants(c)) => c.first().copied(),
                _ => None,
            })
            .unwrap_or(u32::MAX)
    }

    /// Whether this dispatch of `p` is the reflections' miss program for opaque or transparent
    /// surfaces, which is left out when the BVH builder is off (`VICTORY_RAYMISS_KEEP=1`: run,
    /// as before). Without BVHs nearly every ray the screen-space march does not resolve reaches
    /// it and gets bright sky light (grazing-angle white grain on floors); leaving it out keeps
    /// what screen-space passes found and saves both `CS_RayMiss` and specular stand-in GPU work.
    /// Water's layer is always kept so water reflections do not hold stale earlier frames.
    /// Whether opaque/alpha `CS_RayMiss` is skipped (when BVH is off and
    /// `VICTORY_RAYMISS_KEEP != 1`).
    fn sky_miss_left_out(&self, p: &HostPipeline) -> bool {
        raymiss_left_out()
            && p.stages.first().and_then(|s| s.shader.ambient) == Some(crate::ambient::Role::Miss)
            && matches!(
                self.miss_layer(p),
                crate::ambient::MISS_OPAQUE | crate::ambient::MISS_ALPHA
            )
    }

    /// The stand-in for the indirect light after a dispatch of `p`
    /// (`crate::ambient`). Whether it recorded anything.
    fn ambient(&self, list: &HostList, p: &HostPipeline, role: crate::ambient::Role) -> bool {
        use crate::ambient::{AIR, DEPTH, LIGHT, MISS_DEPTH, MISS_LIGHT, MissNote, RADIANCE, Role, Views};
        let Some(t) = p.stages.first().map(|s| s.translated()) else {
            return false;
        };
        // Which surfaces the miss program's rays are of (its first root
        // constant): water's reflections are left as they are (the depth
        // here is of what lies under it).
        let layer = match role {
            Role::Miss => self.miss_layer(p),
            _ => 0,
        };
        // The alpha layer is on by default (`VICTORY_AMBIENT_SPECULAR_ALPHA=0`: off):
        // without it glass in a dark room mirrors the bright sky.
        let alpha_too = !std::env::var("VICTORY_AMBIENT_SPECULAR_ALPHA").is_ok_and(|v| v.trim() == "0");
        if role == Role::Miss
            && !(layer == crate::ambient::MISS_OPAQUE
                || (alpha_too && layer == crate::ambient::MISS_ALPHA)
                || crate::ambient::follows_layer(layer))
        {
            crate::ambient::note_miss(MissNote::Left(layer));
            return false;
        }
        let Some(heap) = (self.heaps[0] != 0).then(|| crate::descriptor::heap(self.heaps[0] as This).host()).flatten()
        else {
            return false;
        };
        let entry = |kind: ResourceType, (slot, offset): (u8, u32)| {
            t.used.iter().find(|u| {
                u.kind == kind && u.root == RootType::Table && (u.slot, u.table_offset_dwords) == (slot, offset)
            })?;
            let Some(Root::Table(table)) = self.roots_ref(true).get(usize::from(slot)) else {
                return None;
            };
            // A view of a texture the title placed in its memory is a placed
            // record; its host texture is the one placed_texture names.
            let view = crate::descriptor::view(table + u64::from(offset) * 4)?;
            let view = crate::descriptor::host::placed_texture(&view).unwrap_or(view);
            let resource = match view {
                View::Shader(r, _) | View::Unordered(r, ..) => r,
                _ => return None,
            };
            let start = match self.ambient_tables.iter().find(|m| m.0 == slot) {
                Some(m) => m.1,
                None => self.user_value(true, slot, RootType::Table, 0),
            };
            let host = crate::resource::host_resource(resource as This)?;
            // SAFETY: a live resource.
            let desc = unsafe { host.GetDesc() };
            Some((desc, heap.gpu_handle((start + offset * 4) / 32), host.clone()))
        };
        let at = match role {
            Role::Resolve => LIGHT,
            Role::Radiance => RADIANCE,
            Role::Air => AIR,
            // (Before its dispatch: `State::march`.)
            Role::March => return false,
            Role::Miss => MISS_LIGHT,
        };
        // A depth-stencil texture's view of its stencil plane (formats
        // X32_TYPELESS_G8X24_UINT, X24_TYPELESS_G8_UINT, or a 2D view of plane 1)
        // is no depth.
        fn stencil_view(view: Option<View>) -> bool {
            let view = view.map(|v| crate::descriptor::host::placed_texture(&v).unwrap_or(v));
            match view {
                Some(View::Shader(_, Some(d))) => {
                    matches!(crate::resource::pc_format(d[0]), 22 | 47) || (d[1] == 4 && d[6] == 1)
                }
                _ => false,
            }
        }
        let stencil_at = |(slot, offset): (u8, u32)| {
            let Some(Root::Table(table)) = self.roots_ref(true).get(usize::from(slot)) else {
                return false;
            };
            stencil_view(crate::descriptor::view(table + u64::from(offset) * 4))
        };
        let depth_like = |d: &D3D12_RESOURCE_DESC| {
            use windows::Win32::Graphics::Dxgi::Common::{
                DXGI_FORMAT_D24_UNORM_S8_UINT, DXGI_FORMAT_D32_FLOAT, DXGI_FORMAT_D32_FLOAT_S8X24_UINT,
                DXGI_FORMAT_R24G8_TYPELESS, DXGI_FORMAT_R32_TYPELESS, DXGI_FORMAT_R32G8X24_TYPELESS,
            };
            d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
                && matches!(
                    d.Format,
                    DXGI_FORMAT_R32_TYPELESS
                        | DXGI_FORMAT_D32_FLOAT
                        | DXGI_FORMAT_R32G8X24_TYPELESS
                        | DXGI_FORMAT_D32_FLOAT_S8X24_UINT
                        | DXGI_FORMAT_R24G8_TYPELESS
                        | DXGI_FORMAT_D24_UNORM_S8_UINT
                )
        };
        let scan = |kind: ResourceType, fits: &dyn Fn(&D3D12_RESOURCE_DESC) -> bool| {
            t.used
                .iter()
                .filter(|u| u.kind == kind && u.root == RootType::Table)
                .filter(|u| kind != ResourceType::Srv || !stencil_at((u.slot, u.table_offset_dwords)))
                .filter_map(|u| entry(kind, (u.slot, u.table_offset_dwords)))
                .find(|(desc, _, _)| fits(desc))
        };
        let image = match role {
            Role::Miss => entry(ResourceType::Uav, at).or_else(|| {
                scan(ResourceType::Uav, &|d| {
                    d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D && d.Format.0 == 26
                })
            }),
            _ => entry(ResourceType::Uav, at),
        };
        let usual_depth = |at: (u8, u32)| {
            if stencil_at(at) {
                static STENCIL: AtomicU64 = AtomicU64::new(0);
                if STENCIL.fetch_add(1, Ordering::Relaxed) == 0 {
                    tracing::info!(?role, ?at, "stand-in: the depth place names a stencil plane; another depth view of the tables is taken (counted once)");
                }
                None
            } else {
                entry(ResourceType::Srv, at)
            }
        };
        let frame_depth = |target_only: bool| {
            use windows::Win32::Graphics::Dxgi::Common::{
                DXGI_FORMAT_D32_FLOAT, DXGI_FORMAT_D32_FLOAT_S8X24_UINT, DXGI_FORMAT_R32_TYPELESS,
                DXGI_FORMAT_R32G8X24_TYPELESS,
            };
            let (w, h) = image.as_ref().map(|(d, _, _)| (d.Width, d.Height))?;
            let Some(Root::Table(table)) = self.roots_ref(true).first() else {
                return None;
            };
            let start = match self.ambient_tables.iter().find(|m| m.0 == 0) {
                Some(m) => m.1,
                None => self.user_value(true, 0, RootType::Table, 0),
            };
            let mut plain = None;
            for offset in (0..1600u32).step_by(8) {
                let Some(view) = crate::descriptor::view(table + u64::from(offset) * 4) else {
                    continue;
                };
                if stencil_view(Some(view.clone())) {
                    continue;
                }
                let view = crate::descriptor::host::placed_texture(&view).unwrap_or(view);
                let View::Shader(resource, _) = view else { continue };
                let Some(host) = crate::resource::host_resource(resource as This) else { continue };
                // SAFETY: a live resource.
                let d = unsafe { host.GetDesc() };
                let fits = d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
                    && d.Width.abs_diff(w * 2) <= 1
                    && u64::from(d.Height).abs_diff(u64::from(h) * 2) <= 1;
                if !fits {
                    continue;
                }
                let found = (d, heap.gpu_handle((start + offset * 4) / 32), host.clone());
                let state = if d.Flags.contains(D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL) {
                    0x20 | 0x40
                } else {
                    0x40
                };
                match d.Format {
                    DXGI_FORMAT_R32G8X24_TYPELESS | DXGI_FORMAT_D32_FLOAT_S8X24_UINT => {
                        static WIDE: AtomicU64 = AtomicU64::new(0);
                        if WIDE.fetch_add(1, Ordering::Relaxed) == 0 {
                            tracing::info!(offset, "reflections stand-in: the picture's depth taken from the frame's table, a place the miss program does not read (counted once)");
                        }
                        crate::list::ensure_state(list, resource as This, state);
                        return Some(found);
                    }
                    DXGI_FORMAT_R32_TYPELESS | DXGI_FORMAT_D32_FLOAT if !target_only && plain.is_none() => {
                        plain = Some((found, resource, state));
                    }
                    _ => {}
                }
            }
            if let Some((found, resource, state)) = plain {
                crate::list::ensure_state(list, resource as This, state);
                Some(found)
            } else {
                None
            }
        };
        let depth = match role {
            Role::Resolve => usual_depth(DEPTH).or_else(|| {
                let size = image.as_ref().map(|(d, _, _)| (d.Width, d.Height));
                scan(ResourceType::Srv, &|d| depth_like(d) && size == Some((d.Width, d.Height)))
            }),
            Role::Miss => Some(())
                .filter(|()| crate::ambient::miss_frame_depth())
                .and_then(|()| frame_depth(true))
                .or_else(|| usual_depth(MISS_DEPTH))
                .filter(|(d, _, _)| {
                    image.as_ref().is_some_and(|(i, _, _)| {
                        d.Width.abs_diff(i.Width * 2) <= 1 && u64::from(d.Height).abs_diff(u64::from(i.Height) * 2) <= 1
                    })
                })
                .or_else(|| {
                    let half = image.as_ref().map(|(d, _, _)| (d.Width, d.Height));
                    scan(ResourceType::Srv, &|d| {
                        use windows::Win32::Graphics::Dxgi::Common::{
                            DXGI_FORMAT_D32_FLOAT, DXGI_FORMAT_D32_FLOAT_S8X24_UINT, DXGI_FORMAT_R32_TYPELESS,
                            DXGI_FORMAT_R32G8X24_TYPELESS,
                        };
                        depth_like(d)
                            && matches!(
                                d.Format,
                                DXGI_FORMAT_R32_TYPELESS
                                    | DXGI_FORMAT_D32_FLOAT
                                    | DXGI_FORMAT_R32G8X24_TYPELESS
                                    | DXGI_FORMAT_D32_FLOAT_S8X24_UINT
                            )
                            && half.is_some_and(|(w, h)| {
                                d.Width.abs_diff(w * 2) <= 1 && u64::from(d.Height).abs_diff(u64::from(h) * 2) <= 1
                            })
                    })
                })
                .or_else(|| frame_depth(false)),
            Role::Radiance | Role::Air | Role::March => image.clone(),
        };
        let (Some((of, image, image_res)), Some((seen, depth, _))) = (image, depth) else {
            once!(?role, "no stand-in for the indirect light: other tables");
            if role == Role::Miss {
                crate::ambient::note_miss(MissNote::NotReady);
                static SEEN: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
                let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
                if seen.len() < 16 && !seen.contains(&p.name) {
                    seen.push(p.name.clone());
                    let held: Vec<String> = t
                        .used
                        .iter()
                        .filter(|u| u.root == RootType::Table && matches!(u.kind, ResourceType::Uav | ResourceType::Srv))
                        .map(|u| {
                            let at = (u.slot, u.table_offset_dwords);
                            match entry(u.kind, at) {
                                Some((d, _, _)) => format!(
                                    "{:?}{:?} {}x{} f{} dim{}{}",
                                    u.kind,
                                    at,
                                    d.Width,
                                    d.Height,
                                    d.Format.0,
                                    d.Dimension.0,
                                    if stencil_at(at) { " stencil" } else { "" }
                                ),
                                None => format!("{:?}{:?} -", u.kind, at),
                            }
                        })
                        .collect();
                    tracing::info!(program = %p.name, tables = %held.join("; "), "reflections stand-in: a miss program whose rays' image or depth was not found");
                }
            }
            return false;
        };
        // (R32_UINT holding R9G9B9E5; R11G11B10_FLOAT.)
        let format = if role == Role::Resolve { 42 } else { 26 };
        let volume = of.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D;
        // The miss program's image is of half the picture's size, its depth
        // (32-bit) of the whole.
        let sizes = match role {
            Role::Miss => {
                use windows::Win32::Graphics::Dxgi::Common::{
                    DXGI_FORMAT_D32_FLOAT, DXGI_FORMAT_D32_FLOAT_S8X24_UINT, DXGI_FORMAT_R32_FLOAT,
                    DXGI_FORMAT_R32_TYPELESS, DXGI_FORMAT_R32G8X24_TYPELESS,
                };
                matches!(
                    seen.Format,
                    DXGI_FORMAT_R32_TYPELESS
                        | DXGI_FORMAT_R32_FLOAT
                        | DXGI_FORMAT_D32_FLOAT
                        | DXGI_FORMAT_R32G8X24_TYPELESS
                        | DXGI_FORMAT_D32_FLOAT_S8X24_UINT
                ) && seen.Width >= of.Width
                    && seen.Height >= of.Height
                    && seen.Width <= of.Width * 4
            }
            _ => (seen.Width, seen.Height) == (of.Width, of.Height),
        };
        if of.Format.0 != format || !sizes || volume != (role == Role::Air) {
            once!(?role, format = of.Format.0, "no stand-in for the indirect light: another image");
            if role == Role::Miss {
                crate::ambient::note_miss(MissNote::NotReady);
            }
            return false;
        }
        let ran = crate::ambient::after(list, role, &Views {
            image,
            resource: Some(image_res),
            depth,
            size: [of.Width as u32, of.Height],
            slices: u32::from(of.DepthOrArraySize),
            depth_size: [seen.Width as u32, seen.Height],
        });
        if ran && role == Role::Miss {
            crate::ambient::note_miss(MissNote::Ran(layer));
        }
        ran
    }

    /// What a draw or dispatch runs, for the device-removed report
    /// (diagnostics): the pipeline, then per stage the user data it gets
    /// (with the view at that heap index, if one is), the host addresses
    /// of its root views and the views its tables name.
    #[cfg(feature = "diagnostics")]
    fn op_text(&self, kind: String, compute: bool) -> String {
        use std::fmt::Write;
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return kind;
        };
        let mut text = format!("{kind} {}", p.name);
        // What it draws into (a dispatch writes through its views below).
        if !compute {
            let described = |t: usize| {
                crate::resource::host_made(t as This).map(|r| {
                    // SAFETY: a live resource.
                    let d = unsafe { r.GetDesc() };
                    format!("{t:#x} {}x{} f{}", d.Width, d.Height, d.Format.0)
                })
            };
            let targets: Vec<String> = self.targets.iter().filter_map(|&t| described(t)).collect();
            let _ = write!(text, " targets {targets:?} depth {:?} state [{}]", described(self.depth), p.state);
            // The title's scissor and viewport at this draw (the first of
            // each): the title draws what it sees through a
            // portal (a window, from inside a room) under the portal's
            // rectangle, and the listing did not say which draws those are.
            if let Some(r) = self.scissors.first() {
                let _ = write!(text, " scissor [{} {} {} {}]", r.left, r.top, r.right, r.bottom);
            }
            if let Some(v) = self.viewports.first() {
                let _ = write!(
                    text,
                    " viewport [{} {} {} {} depth {}..{}]",
                    v.TopLeftX, v.TopLeftY, v.Width, v.Height, v.MinDepth, v.MaxDepth
                );
            }
        }
        let views = (self.heaps[0] != 0)
            .then(|| crate::descriptor::heap(self.heaps[0] as This).host())
            .flatten();
        for stage in &p.stages {
            let t = stage.translated();
            let _ = write!(text, " | {}:", stage.shader.hash);
            for u in &t.host.user_data {
                let v = match u.root {
                    RootType::Other(kind) => self.host_word(compute, kind, u.slot, u.dword, None),
                    _ => self.user_value(compute, u.slot, u.root, u.dword),
                };
                let _ = write!(text, " u{}={v:#x}", u.index);
                let index = if u.root == RootType::Table { v / 32 } else { v };
                if let Some(slot) = views.and_then(|h| h.describe_slot(index)) {
                    let _ = write!(text, " [heap {index}: {slot}]");
                }
            }
            for &(slot, _) in stage.root_cbvs.iter().chain(&stage.root_srvs).chain(&stage.root_uavs) {
                if let Some(Root::View(address)) = self.roots_ref(compute).get(usize::from(slot)) {
                    let host = crate::shadow::find(*address, 1)
                        .map(|s| (s.gpu(*address), s.left(*address)));
                    let _ = write!(text, " root{slot}={address:#x} host {host:#x?}");
                }
            }
        }
        let _ = write!(text, " tables {:?}", self.reads(compute));
        if !compute && !list_slots().is_empty() {
            text.push_str(&self.slots_text());
        }
        text
    }

    /// For the frame listing, after a draw whose shader `VICTORY_LIST_SLOTS`
    /// names: the heap slots it will pick textures from by index, and what
    /// the title and the host hold there (one `~slot` line each), with the
    /// words they were read from (`~raw` lines, to decode offline what is
    /// not decoded here).
    ///
    /// Where the slots are, for the title's character shaders
    /// (`PS_DeferredPedTexturedNC`, from their native code): in the small
    /// buffers and constants of the draw's own table (every word of those
    /// that names a texture view gets a line); in the material record, at
    /// the byte offset the draw's constants (table 1, dword 56) hold at
    /// 0x1c, of the buffer at table 0, dword 160; and in the record at the
    /// byte offset the second root constant holds of the buffer at table 0,
    /// dword 688. A word that is a small number by chance and names a
    /// texture gets a line too.
    #[cfg(feature = "diagnostics")]
    fn slots_text(&self) -> String {
        use std::fmt::Write;
        const MATERIALS: u32 = 160;
        const GLOBAL: u32 = 688;
        const DRAW_CONSTANTS: u32 = 56;
        let wanted = list_slots();
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return String::new();
        };
        let Some(stage) = p.stages.iter().find(|s| wanted.iter().any(|w| s.shader.hash.starts_with(w.as_str())))
        else {
            return String::new();
        };
        let Some(heap) = self
            .heaps
            .iter()
            .filter(|&&h| h != 0)
            .map(|&h| crate::descriptor::heap(h as This))
            .find(|h| !h.samplers())
        else {
            return String::new();
        };
        let t = stage.translated();
        let mut text = String::new();
        let entry = |slot: u8, dwords: u32| -> Option<View> {
            let Some(Root::Table(table)) = self.roots_ref(false).get(usize::from(slot)) else {
                return None;
            };
            crate::descriptor::view(table + u64::from(dwords) * 4)
        };
        let mut material = None;
        for u in t.used.iter().filter(|u| u.root == RootType::Table && u.kind != ResourceType::Sampler) {
            let label = format!("s{}+{}", u.slot, u.table_offset_dwords);
            let Some(view) = entry(u.slot, u.table_offset_dwords) else {
                let _ = write!(text, "\n    ~table {label} no view");
                continue;
            };
            let range = match &view {
                View::Constant(address, size) => Some((*address, u64::from(*size))),
                other => crate::descriptor::host::buffer_range(other),
            };
            match range {
                // A small buffer or constants: its words.
                Some((address, len)) if len <= 2048 => {
                    Self::slot_words(&mut text, heap, &label, address, len as usize);
                    if u.slot == 1 && u.table_offset_dwords == DRAW_CONSTANTS && len >= 0x20 {
                        let mut word = [0u8; 4];
                        if crate::host::read_into((address + 0x1c) as *const u8, &mut word) {
                            material = Some(u32::from_le_bytes(word));
                        }
                    }
                }
                Some(_) => {}
                // A texture read through the table: the title slot it sits in.
                None => {
                    let Some(Root::Table(table)) = self.roots_ref(false).get(usize::from(u.slot)) else {
                        continue;
                    };
                    match heap.index(table + u64::from(u.table_offset_dwords) * 4) {
                        Some(index) => text.push_str(&Self::slot_line(heap, &format!("table:{label}"), 0, index)),
                        None => {
                            let _ = write!(text, "\n    ~table {label} title=[{}]", view_state(Some(&view)));
                        }
                    }
                }
            }
        }
        let uses = |slot: u8, dwords: u32| {
            t.used.iter().any(|u| u.root == RootType::Table && u.slot == slot && u.table_offset_dwords == dwords)
        };
        if let Some(at) = material
            && uses(0, MATERIALS)
            && let Some((base, len)) = entry(0, MATERIALS).as_ref().and_then(crate::descriptor::host::buffer_range)
        {
            let at = u64::from(at);
            let _ = write!(text, "\n    ~material record at {at:#x} of the buffer at {base:#x} bytes {len}");
            if at + 64 <= len {
                Self::slot_words(&mut text, heap, "M", base + at, 64);
            }
            if at + 1936 + 512 <= len {
                Self::slot_words(&mut text, heap, "M+1936", base + at + 1936, 512);
            }
        }
        if uses(0, GLOBAL)
            && let Some(slot) = t.used.iter().find(|u| u.root == RootType::Constants).map(|u| u.slot)
            && let Some(Root::Constants(words)) = self.roots_ref(false).get(usize::from(slot))
            && let Some(&at) = words.get(1)
            && let Some((base, len)) = entry(0, GLOBAL).as_ref().and_then(crate::descriptor::host::buffer_range)
        {
            let at = u64::from(at);
            let _ = write!(text, "\n    ~root constants {words:08x?}: record at {at:#x} of the buffer at {base:#x} bytes {len}");
            if at + 64 <= len {
                Self::slot_words(&mut text, heap, "G", base + at, 64);
            }
        }
        text
    }

    /// Up to 512 bytes of title memory at `address` as hex words (a `~raw`
    /// line), and a `~slot` line for every word of them that names a
    /// texture view in `heap`.
    #[cfg(feature = "diagnostics")]
    fn slot_words(text: &mut String, heap: &crate::descriptor::Heap, label: &str, address: u64, len: usize) {
        use std::fmt::Write;
        let mut bytes = vec![0u8; len.min(512) & !3];
        if bytes.is_empty() || !crate::host::read_into(address as *const u8, &mut bytes) {
            let _ = write!(text, "\n    ~raw {label} at {address:#x} bytes {len}: unreadable");
            return;
        }
        let words: Vec<u32> =
            bytes.chunks_exact(4).map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]])).collect();
        let _ = write!(text, "\n    ~raw {label} at {address:#x} bytes {len}:");
        for w in &words {
            let _ = write!(text, " {w:08x}");
        }
        for (i, &index) in words.iter().enumerate() {
            let names = index != 0
                && heap
                    .handle(index)
                    .and_then(crate::descriptor::view)
                    .as_ref()
                    .is_some_and(crate::descriptor::host::is_texture_view);
            if names {
                text.push_str(&Self::slot_line(heap, label, i * 4, index));
            }
        }
    }

    /// One `~slot` line: where the slot number was read (`from`, byte
    /// `at`), what the title's heap holds in slot `index` with the state
    /// of that texture ([`view_state`]), what the host slot was made from,
    /// and what the queue of textures picked by index knows of it.
    #[cfg(feature = "diagnostics")]
    fn slot_line(heap: &crate::descriptor::Heap, from: &str, at: usize, index: u32) -> String {
        let title = heap.handle(index).and_then(crate::descriptor::view);
        let host: String = heap
            .host()
            .and_then(|h| h.describe_slot(index))
            .unwrap_or_else(|| "none".into())
            .chars()
            .take(90)
            .collect();
        let queue = match heap.host() {
            Some(h) => h.texture_slot_state(index, crate::frame::current()),
            None => "no host heap".into(),
        };
        format!(
            "\n    ~slot from={from}+{at:#x} slot={index} title=[{}] host=[{host}] queue=[{queue}]",
            view_state(title.as_ref())
        )
    }

    /// A mesh draw under `VICTORY_MESH_TEST=scissor` rasterises one pixel:
    /// the scissors before it (`on`), the title's after it.
    fn mesh_scissor(&self, list: &HostList, on: bool) {
        if mesh_test() != 2 {
            return;
        }
        if on {
            let one = RECT { left: 0, top: 0, right: 1, bottom: 1 };
            crate::draw::scissors(list, &vec![one; self.scissors.len().max(1)]);
        } else if !self.scissors.is_empty() {
            crate::draw::scissors(list, &self.scissors);
        }
    }

    /// Runs a mesh dispatch of `x` groups on the host (the title's mesh
    /// programs are one-dimensional).
    pub(crate) fn dispatch_mesh(&mut self, list: &HostList, x: u32) {
        self.window = None;
        #[cfg(feature = "diagnostics")]
        self.trace("mesh", x, 0);
        let p = self.current_pipeline();
        let ran = mesh_test() != 1
            && mesh_kept(self.pipeline)
            && p.is_some_and(|p| {
                self.prepare_for_pipeline(list, p, false, true)
                    && match list.list6.as_ref() {
                        Some(l6) => {
                            #[cfg(feature = "diagnostics")]
                            list.note_op(|| self.op_text(format!("mesh {x}"), false));
                            self.mesh_scissor(list, true);
                            #[cfg(feature = "diagnostics")]
                            list.ran_indirect(p.pso.as_raw() as usize, &p.name, crate::host::indirects::DIRECT, x, &self.user);
                            // (The host takes 65,535 groups in a dimension: more is
                            // undefined there.)
                            if x > 65_535 {
                                once!(x, "a mesh dispatch of more groups than the host takes: cut");
                            }
                            // SAFETY: an open list with everything set.
                            let t_api = prof_start();
                            unsafe { l6.DispatchMesh(x.min(65_535), 1, 1) };
                            prof_end(PROF_API, t_api);
                            self.drew(Some(p));
                            self.mesh_scissor(list, false);
                            DRAWN.fetch_add(1, Ordering::Relaxed);
                            true
                        }
                        None => false,
                    }
            });
        if !ran {
            DROPPED.fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            dropped(self.pipeline);
            // Open occlusion queries would count samples not drawn (`VICTORY_QUERIES=1`).
            list.taint_queries();
        }
    }

    /// The walls trace (`crate::host::walls_trace`): one log line per
    /// frame with the draws of its main pass (four or more colour targets)
    /// by scissor rectangle, and how often each of the title's culling
    /// programs was dispatched. The title clips what it draws
    /// through a window or door to that opening's rectangle while it holds
    /// the camera to be in a room (run 182, frame 1529: 1,386 draws under
    /// `531 0 1789 1337`); in a launch without the room's walls the same
    /// shot has no such rectangle (run 187, frame 1414). The line shows
    /// the frame in which that changes.
    fn walls_census(&self, p: &HostPipeline, compute: bool) {
        const CULL: [(&str, &str); 9] = [
            ("55679a0547649d0b", "tree"),
            ("89d08e561897d4e5", "tree_imposter"),
            ("9209777e8face9dd", "grass"),
            ("17af15c4015cb4b6", "prop"),
            ("fdd56d97a806bcca", "prop_nocull"),
            ("42f717f1b4d18e94", "simple"),
            ("1c4b3c0547e3e6fa", "slod"),
            ("9146291b38ea9ce1", "meshlet_args"),
            ("42683eebec081520", "depth_pyramid_cpu_occlusion"),
        ];
        type Census = (u64, std::collections::BTreeMap<[i32; 4], u32>, [u32; 9]);
        static CENSUS: std::sync::Mutex<Census> =
            std::sync::Mutex::new((u64::MAX, std::collections::BTreeMap::new(), [0; 9]));
        let frame = crate::frame::current();
        let mut census = CENSUS.lock().unwrap_or_else(|e| e.into_inner());
        if census.0 != frame {
            let draws: u32 = census.1.values().sum();
            if draws > 0 {
                let mut rects: Vec<([i32; 4], u32)> = census.1.iter().map(|(r, n)| (*r, *n)).collect();
                rects.sort_unstable_by(|a, b| b.1.cmp(&a.1));
                let scissors: Vec<String> = rects
                    .iter()
                    .take(5)
                    .map(|(r, n)| format!("{} {} {} {} x{n}", r[0], r[1], r[2], r[3]))
                    .collect();
                let counts = census.2;
                let culling: Vec<String> = CULL
                    .iter()
                    .zip(counts)
                    .filter(|(_, n)| *n > 0)
                    .map(|(c, n)| format!("{}={n}", c.1))
                    .collect();
                tracing::info!(
                    frame = census.0,
                    main_pass_draws = draws,
                    rectangles = rects.len(),
                    scissors = ?scissors,
                    culling = ?culling,
                    "walls trace: the frame's main pass by scissor rectangle, and its culling dispatches"
                );
            }
            census.0 = frame;
            census.1.clear();
            census.2 = [0; 9];
        }
        if compute {
            for (i, c) in CULL.iter().enumerate() {
                if p.stages.iter().any(|s| s.shader.hash.as_str() == c.0) {
                    census.2[i] += 1;
                }
            }
        } else if self.targets.iter().filter(|&&t| t != 0).count() >= 4 {
            let r = self.scissors.first().map_or([0; 4], |r| [r.left, r.top, r.right, r.bottom]);
            *census.1.entry(r).or_insert(0) += 1;
        }
    }

    fn roots_ref(&self, compute: bool) -> &Vec<Root> {
        if compute {
            &self.compute
        } else {
            &self.graphics
        }
    }

    fn probe_view_words(
        &self,
        compute: bool,
        slot: u8,
        table_offset_dwords: u32,
        byte_offset: u64,
        count: usize,
    ) -> Vec<u32> {
        let Some(&Root::Table(table)) = self.roots_ref(compute).get(usize::from(slot)) else {
            return Vec::new();
        };
        let Some(view) = crate::descriptor::view(table + u64::from(table_offset_dwords) * 4) else {
            return Vec::new();
        };
        let want = (count * 4) as u64;
        let addr = match view {
            crate::descriptor::View::Constant(addr, size) => {
                if byte_offset + want > u64::from(size) {
                    return Vec::new();
                }
                addr
            }
            crate::descriptor::View::Placed(_, resource, desc) => {
                const BUFFER: u32 = 1;
                let size = u64::from(resource[4]) | (u64::from(resource[5]) << 32);
                if resource[0] != BUFFER || byte_offset + want > size {
                    return Vec::new();
                }
                u64::from(desc[10]) | (u64::from(desc[11]) << 32)
            }
            _ => match crate::descriptor::host::buffer_range(&view) {
                Some((addr, size)) if byte_offset + want <= size => addr,
                _ => return Vec::new(),
            },
        };
        let mut bytes = vec![0u8; count * 4];
        if !addr
            .checked_add(byte_offset)
            .is_some_and(|at| crate::host::read_into(at as *const u8, &mut bytes))
        {
            return Vec::new();
        }
        bytes
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect()
    }

    fn resolve_table_resource(&self, compute: bool, slot: u8, offset_dwords: u32) -> Option<usize> {
        let Some(&Root::Table(table)) = self.roots_ref(compute).get(usize::from(slot)) else {
            return None;
        };
        let view = crate::descriptor::view(table + u64::from(offset_dwords) * 4)?;
        let view = crate::descriptor::host::placed_texture(&view).unwrap_or(view);
        match view {
            crate::descriptor::View::Shader(r, _) | crate::descriptor::View::Unordered(r, ..) => {
                Some(r)
            }
            _ => None,
        }
    }

    fn observe_rr_dispatch(&self, p: &HostPipeline) {
        let rr_on = crate::rr::enabled();
        let fg_cam = crate::streamline::fg_camera_wanted();
        if !rr_on && !fg_cam {
            return;
        }
        if p.stages.iter().any(|s| s.shader.hash == "71883e40620a567a") {
            let words = self.probe_view_words(true, 1, 152, 0, 120);
            if !words.is_empty() {
                crate::rr::note_view(&words);
            }
        }
        if rr_on
            && p.stages.iter().any(|s| s.shader.hash == "63381c3250b287fa")
            && let Some(resource) = self.resolve_table_resource(true, 1, 56)
        {
            crate::rr::note_hit_distance(resource);
        }
    }

    fn table_entry(&self, list: &HostList, u: &UsedResource, compute: bool) {
        let Some(Root::Table(table)) = self.roots_ref(compute).get(usize::from(u.slot)) else {
            return;
        };
        let handle = table + u64::from(u.table_offset_dwords) * 4;
        let Some(heap) = self.heap_of(handle) else {
            return;
        };
        let (Some(host), Some(index)) = (heap.host(), heap.index(handle)) else {
            return;
        };
        // The same non-UAV table entry brought up to date in this list for the
        // same reader with nothing changed in the list since: done already
        // (`VICTORY_TABLE_SAME=1`).
        let key: Option<SameEntry> = (table_same() && u.kind != ResourceType::Uav).then(|| {
            // SAFETY: a descriptor slot in title memory (Victory view records are 3 dwords).
            let record = unsafe { (handle as *const [u32; 3]).read_unaligned() };
            (handle, std::ptr::from_ref(heap) as usize, u.kind, record, TESTED_DEPTH.get().0)
        });
        if let Some(key) = &key {
            let epoch = list.epoch();
            let known = SAME_ENTRIES.with_borrow_mut(|(at, seen)| {
                if *at != epoch {
                    *at = epoch;
                    seen.clear();
                }
                seen.get(key).copied()
            });
            if let Some(depth) = known {
                if depth {
                    TESTED_DEPTH.set((key.4, true));
                }
                return;
            }
        }
        let depth_before = TESTED_DEPTH.get();
        if key.is_some() {
            TESTED_DEPTH.set((depth_before.0, false));
        }
        if let Some(view) = host.mirror(index, handle, true) {
            let _ = crate::residency::take_staging_deferred();
            readable(list, u.kind, &view);
            let deferred = crate::residency::take_staging_deferred();
            // Up to date by this draw: not the texture pass's to make.
            if crate::descriptor::host::is_texture_view(&view) {
                host.texture_slot_tabled(index, true);
            } else {
                host.slot_tabled(index);
            }
            if let Some(key) = key {
                let depth = TESTED_DEPTH.get().1;
                if depth_before.1 {
                    TESTED_DEPTH.set((depth_before.0, true));
                }
                if !deferred {
                    let epoch = list.epoch();
                    SAME_ENTRIES.with_borrow_mut(|(at, seen)| {
                        if *at != epoch {
                            *at = epoch;
                            seen.clear();
                        }
                        if seen.len() < 4096 {
                            seen.insert(key, depth);
                        }
                    });
                }
            }
        } else if key.is_some() {
            TESTED_DEPTH.set(depth_before);
        }
    }

    /// The descriptors a shader reads through tables. Tables holding a
    /// constant buffer are made afresh for the draw in dynamic slots, with
    /// the constant data copied to upload memory when the list is
    /// submitted: the host wants constant buffers 256-byte aligned, the
    /// console only 16. Returns those tables' new byte offsets by root
    /// parameter; the other tables' slots are made from the title's.
    ///
    /// Within a list, the same table holding the same descriptors is made
    /// once: its constant data is copied at submission either way, and the
    /// big tables the world binds would otherwise take hundreds of slots per
    /// draw, wrapping the dynamic slots onto lists not yet submitted.
    /// Only valid fresh ranges participate: direct heap users keep their
    /// original binding, and an invalid stage cannot enlarge another stage.
    fn table_extents<'a>(
        &self,
        plans: impl IntoIterator<Item = &'a TablePlan>,
        compute: bool,
    ) -> Few<(u8, u32), 16> {
        let mut extents: Few<(u8, u32), 16> = Few::default();
        for group in plans.into_iter().flat_map(|plan| &plan.groups) {
            if !group.snapshot_required(self, compute) {
                continue;
            }
            let Some(&Root::Table(table)) = self.roots_ref(compute).get(usize::from(group.slot)) else { continue };
            let Some(heap) = self.heap_of(table) else { continue };
            if heap.samplers() || !(table - heap.start).is_multiple_of(32) || heap.host().is_none() {
                continue;
            }
            let n = group.snapshot_count(self, compute);
            if n > crate::descriptor::host::DYNAMIC
                || table.checked_add(u64::from(n - 1) * 32).and_then(|handle| heap.index(handle)).is_none()
            {
                continue;
            }
            if let Some((_, count)) = extents.iter_mut().find(|(slot, _)| *slot == group.slot) {
                *count = (*count).max(n);
            } else {
                extents.push((group.slot, n));
            }
        }
        extents
    }

    #[cfg(test)]
    fn tables(
        &mut self,
        list: &HostList,
        plan: &TablePlan,
        compute: bool,
    ) -> Few<(u8, u32), 16> {
        self.tables_with_extents(list, plan, compute, &[])
    }

    fn tables_with_extents(
        &mut self,
        list: &HostList,
        plan: &TablePlan,
        compute: bool,
        extents: &[(u8, u32)],
    ) -> Few<(u8, u32), 16> {
        thread_local! {
            static TABLE_WORDS: std::cell::RefCell<Vec<[u32; 3]>> = const { std::cell::RefCell::new(Vec::new()) };
            static TABLE_BATCH: std::cell::RefCell<crate::descriptor::host::TableBatch> = Default::default();
        }
        let mut fresh = [0u64; 4];
        let selected_slot = |mask: &[u64; 4], slot: u8| mask[usize::from(slot / 64)] & (1u64 << (slot % 64)) != 0;
        for group in &plan.groups {
            let slot = group.slot;
            if group.snapshot_required(self, compute) {
                fresh[usize::from(slot / 64)] |= 1u64 << (slot % 64);
            }
        }
        let t_direct = prof_start();
        for &(g, e) in &plan.direct {
            let group = &plan.groups[g];
            if !selected_slot(&fresh, group.slot) {
                self.table_entry(list, &group.entries[e], compute);
            }
        }
        prof_end(PROF_TBL_HIT, t_direct);
        let mut made = Few::default();
        for group in &plan.groups {
            let slot = group.slot;
            if !selected_slot(&fresh, slot) {
                continue;
            }
            let t_hit = prof_start();
            let Some(&Root::Table(table)) = self.roots_ref(compute).get(usize::from(slot)) else {
                prof_end(PROF_TBL_HIT, t_hit);
                continue;
            };
            let entries = &group.entries;
            let Some(heap) = self.heap_of(table) else {
                prof_end(PROF_TBL_HIT, t_hit);
                continue;
            };
            if heap.samplers() || (table - heap.start) % 32 != 0 {
                prof_end(PROF_TBL_HIT, t_hit);
                continue;
            }
            let Some(host) = heap.host() else {
                prof_end(PROF_TBL_HIT, t_hit);
                continue;
            };
            let mut selected: Vec<u32> = group
                .indexed
                .iter()
                .map(|index| group.indexed_descriptor(self, compute, index))
                .collect();
            selected.sort_unstable();
            selected.dedup();
            let own_count = (group.max_dword / 8).max(selected.last().copied().unwrap_or(0)) + 1;
            let n = extents.iter().find(|(s, _)| *s == slot).map_or(own_count, |(_, n)| own_count.max(*n));
            let last = table.checked_add(u64::from(n - 1) * 32);
            if n > crate::descriptor::host::DYNAMIC
                || last.and_then(|handle| heap.index(handle)).is_none()
            {
                once!(slot, n, "fresh descriptor table exceeds the available span");
                prof_end(PROF_TBL_HIT, t_hit);
                continue;
            }
            // The table and what its entries hold (record words). Buffer the
            // read words in TLS so a table miss never re-reads title memory,
            // and track inline CBVs in the same pass so CBV tables skip the
            // global `SHARED_TABLES` mutex (CBV tables are never shared).
            let (key, has_const) = TABLE_WORDS.with_borrow_mut(|words| {
                words.clear();
                words.reserve(n as usize);
                let mut h = RecordHash::default();
                let mut has_const = false;
                for k in 0..n {
                    let at = table + u64::from(k) * 32;
                    // SAFETY: a descriptor slot in title memory.
                    let w = unsafe { (at as *const [u32; 3]).read_unaligned() };
                    has_const |= crate::descriptor::is_inline_constant(w);
                    h.add(w);
                    words.push(w);
                }
                ((table, n, h.0), has_const)
            });
            // Who reads of it, and as what, as far as [`readable`] goes by it.
            let reader = ReadyReader {
                plan: std::ptr::from_ref(plan) as usize,
                tested_depth: TESTED_DEPTH.get().0,
                direct_len: plan.direct.len() as u32,
                stores: STORES.get(),
                depth: false,
            };
            let heap_key = (std::ptr::from_ref(heap) as usize, key);
            // `VICTORY_TABLE_DEDUPE=1`: identical records at another address of
            // the same heap in this list reuse that table's dynamic slots.
            if table_dedupe() && !self.fresh_tables.contains_key(&key) {
                let content = (heap_key.0, n, key.2);
                if let Some(&(first, other)) = self.fresh_by_content.get(&content)
                    && (0..u64::from(n)).all(|k| {
                        // SAFETY: descriptor slots in title memory (both tables
                        // were read above, the other when it was made in this list).
                        unsafe {
                            ((table + k * 32) as *const [u32; 3]).read_unaligned()
                                == ((other + k * 32) as *const [u32; 3]).read_unaligned()
                        }
                    })
                {
                    self.fresh_tables.insert(key, FreshTable { first, epoch: 0, ready: ReadySet::default() });
                    if let Some(title) = heap.index(table).filter(|first| first + own_count <= host.count()) {
                        let frame = crate::frame::current();
                        for k in (0..own_count).filter(|&k| own_count <= 64 || group.entry(k).is_some()) {
                            host.slot_tabled_at(title + k, frame);
                        }
                    }
                    TABLE_DEDUPE[0].fetch_add(1, Ordering::Relaxed);
                    TABLE_DEDUPE[1].fetch_add(u64::from(n), Ordering::Relaxed);
                }
            }
            // Probe `self.fresh_tables` first (1 HashMap lookup on hits) and only
            // consult `SharedTables` on a local miss.
            if !self.fresh_tables.contains_key(&key)
                && shared_tables()
                && !has_const
                && let Some(first) = SharedTables::find(heap_key, host.id())
            {
                // Another list made it this frame with no constant views in it:
                // reuse its dynamic GPU descriptor slots and bring resources up
                // to date for this list's draw below.
                self.shared.push((heap_key.0, host.id(), first));
                self.fresh_tables.insert(key, FreshTable { first, epoch: 0, ready: ReadySet::default() });
            }
            if let Some(known) = self.fresh_tables.get_mut(&key) {
                let first = known.first;
                // This reader had it brought up to date, and nothing in the
                // list changed since: nothing to do again.
                let once = ready_once() && selected.is_empty() && !group.has_uav;
                let epoch_now = list.epoch();
                if once
                    && let Some(depth) = known.find_ready(epoch_now, &reader)
                {
                    if depth {
                        TESTED_DEPTH.set((reader.tested_depth, true));
                    }
                    made.push((slot, first * 32));
                    prof_end(PROF_TBL_HIT, t_hit);
                    continue;
                }
                let depth_before = TESTED_DEPTH.get();
                TESTED_DEPTH.set((depth_before.0, false));
                let title_first = heap.index(table).filter(|first| first + own_count <= host.count());
                if let Some(title) = title_first
                    && known.epoch != epoch_now
                {
                    let frame = crate::frame::current();
                    for k in (0..own_count).filter(|&k| own_count <= 64 || group.entry(k).is_some()) {
                        host.slot_tabled_at(title + k, frame);
                    }
                }
                let use_same = table_same();
                let mut aliased = false;
                let heap_ptr = std::ptr::from_ref(heap) as usize;
                let check_entry = |k: u32, handle: u64, kind: ResourceType, words: [u32; 3], aliased: &mut bool| {
                    let same_key = (use_same && kind != ResourceType::Uav)
                        .then_some((handle, heap_ptr, kind, words, depth_before.0));
                    if let Some(sk) = &same_key {
                        let ep = list.epoch();
                        let hit = SAME_ENTRIES.with_borrow_mut(|(at, seen)| {
                            if *at != ep {
                                *at = ep;
                                seen.clear();
                            }
                            seen.get(sk).copied()
                        });
                        if let Some(depth_hit) = hit {
                            if depth_hit {
                                TESTED_DEPTH.set((depth_before.0, true));
                            }
                            return;
                        }
                    }
                    let Some(view) = crate::descriptor::view_from_record(words) else {
                        return;
                    };
                    let prev_d = TESTED_DEPTH.get().1;
                    if same_key.is_some() {
                        TESTED_DEPTH.set((depth_before.0, false));
                    }
                    let _ = crate::residency::take_staging_deferred();
                    let was_aliased = readable(list, kind, &view);
                    if was_aliased {
                        *aliased = true;
                    }
                    let deferred = crate::residency::take_staging_deferred();
                    // Another stage may be the first reader of this texture
                    // in the shared snapshot. Mirror its title slot just as
                    // when this stage makes a snapshot of its own.
                    if let Some(title) = title_first
                        && crate::descriptor::host::is_texture_view(&view)
                    {
                        host.texture_slot_tabled(title + k, true);
                        host.mirror_after(list, title + k, handle);
                    }
                    if let Some(sk) = same_key {
                        let entry_depth = TESTED_DEPTH.get().1;
                        TESTED_DEPTH.set((depth_before.0, prev_d || entry_depth));
                        if !was_aliased && !deferred {
                            let ep = list.epoch();
                            SAME_ENTRIES.with_borrow_mut(|(at, seen)| {
                                if *at != ep {
                                    *at = ep;
                                    seen.clear();
                                }
                                if seen.len() < 4096 {
                                    seen.insert(sk, entry_depth);
                                }
                            });
                        }
                    }
                };
                TABLE_WORDS.with_borrow(|table_words| {
                    for u in entries.iter().filter(|u| u.kind != ResourceType::Cbv) {
                        let k = u.table_offset_dwords / 8;
                        let handle = table + u64::from(u.table_offset_dwords) * 4;
                        if let Some(&words) = table_words.get(k as usize)
                            && crate::descriptor::is_view_record(words)
                        {
                            check_entry(k, handle, u.kind, words, &mut aliased);
                        }
                    }
                    for k in selected {
                        if group.entry(k).is_some() {
                            continue;
                        }
                        let handle = table + u64::from(k) * 32;
                        if let Some(&words) = table_words.get(k as usize)
                            && crate::descriptor::is_view_record(words)
                            && let Some(view) = crate::descriptor::view_from_record(words)
                            && let Some(kind) = view_kind(&view)
                        {
                            if readable(list, kind, &view) {
                                aliased = true;
                            }
                            if let Some(title) = title_first
                                && crate::descriptor::host::is_texture_view(&view)
                            {
                                host.texture_slot_tabled(title + k, true);
                                host.mirror_after(list, title + k, handle);
                            }
                        }
                    }
                });
                let depth = TESTED_DEPTH.get().1;
                TESTED_DEPTH.set((depth_before.0, depth_before.1 || depth));
                if once && !aliased && let Some(known) = self.fresh_tables.get_mut(&key) {
                    // (The epoch as it is now: what this changed itself it
                    // need not do again.)
                    known.note_ready(list.epoch(), reader, depth);
                }
                made.push((slot, first * 32));
                prof_end(PROF_TBL_HIT, t_hit);
                continue;
            }
            prof_end(PROF_TBL_HIT, t_hit);
            let t_dyn = prof_start();
            let is_private = has_const || !shared_tables();
            let Some(first) = (if is_private {
                self.take_private_slots(heap_key.0, host, n)
            } else {
                take_dynamic_slots(heap_key.0, host, n)
            }) else {
                // No room: if another list made a table from the same records
                // this frame at another table, reuse that run instead of dropping.
                if !is_private
                    && same_tables()
                    && let Some(first) = SharedTables::find_same(heap_key.0, host.id(), n, key.2)
                {
                    self.shared.push((heap_key.0, host.id(), first));
                    self.fresh_tables.insert(key, FreshTable { first, epoch: 0, ready: ReadySet::default() });
                    let title_first = heap.index(table).filter(|first| first + own_count <= host.count());
                    if let Some(title) = title_first {
                        let frame = crate::frame::current();
                        for k in (0..own_count).filter(|&k| own_count <= 64 || group.entry(k).is_some()) {
                            host.slot_tabled_at(title + k, frame);
                        }
                    }
                    for u in entries.iter().filter(|u| u.kind != ResourceType::Cbv) {
                        let handle = table + u64::from(u.table_offset_dwords) * 4;
                        if let Some(view) = crate::descriptor::view(handle) {
                            readable(list, u.kind, &view);
                            if let Some(title) = title_first
                                && crate::descriptor::host::is_texture_view(&view)
                            {
                                let k = ((handle - table) / 32) as u32;
                                host.texture_slot_tabled(title + k, true);
                                host.mirror_after(list, title + k, handle);
                            }
                        }
                    }
                    for k in selected {
                        if group.entry(k).is_some() {
                            continue;
                        }
                        let handle = table + u64::from(k) * 32;
                        if let Some(view) = crate::descriptor::view(handle)
                            && let Some(kind) = view_kind(&view)
                        {
                            readable(list, kind, &view);
                            if let Some(title) = title_first
                                && crate::descriptor::host::is_texture_view(&view)
                            {
                                host.texture_slot_tabled(title + k, true);
                                host.mirror_after(list, title + k, handle);
                            }
                        }
                    }
                    made.push((slot, first * 32));
                    prof_end(PROF_TBL_DYN, t_dyn);
                    continue;
                }
                // No room: the draw must not run with the title's own
                // offsets (slots never made for it); `bind` drops it.
                made.push((slot, u32::MAX));
                prof_end(PROF_TBL_DYN, t_dyn);
                continue;
            };
            prof_end(PROF_TBL_DYN, t_dyn);
            let t_make = prof_start();
            self.fresh_tables.insert(key, FreshTable { first, epoch: 0, ready: ReadySet::default() });
            if table_dedupe() {
                self.fresh_by_content.insert((heap_key.0, n, key.2), (first, table));
            }
            // A constant view's bytes are this list's (copied at its submission),
            // so a table holding any constant view is never shared across lists.
            let mut constants = false;
            // The title's own slots of this table: what the draw reads of
            // them it brings up to date here, in the dynamic slots.
            let title_first = heap.index(table).filter(|first| first + own_count <= host.count());
            // They are such a table's, whatever they hold. (Of a big one,
            // which may lie over slots shaders pick by index, only the ones
            // the shader names.)
            if let Some(title) = title_first {
                let frame = crate::frame::current();
                for k in (0..own_count).filter(|&k| own_count <= 64 || group.entry(k).is_some()) {
                    host.slot_tabled_at(title + k, frame);
                }
            }
            let list_views = crate::descriptor::host::list_views();
            if self.recording == 0 {
                static NEXT: AtomicU64 = AtomicU64::new(1);
                self.recording = NEXT.fetch_add(1, Ordering::Relaxed);
            }
            let recording = self.recording;
            let table_words = TABLE_WORDS.with(|w| std::mem::take(&mut *w.borrow_mut()));
            let mut batch = TABLE_BATCH.with(|b| std::mem::take(&mut *b.borrow_mut()));
            batch.clear();
            // The whole range: a shader may index past the entries its
            // used-resource list names (descriptor arrays).
            // Sample per-slot sub-stage timers 1-in-16 tables (scaling charged
            // nanoseconds by 16) so profiler QPC calls do not distort `tbl_make`.
            let sample_mk = t_make.is_some() && ((recording ^ u64::from(first)) & 15 == 0);
            let mut mk_mark = sample_mk.then(std::time::Instant::now);
            let mut mk_charge = |bucket: usize| {
                if let Some(prev) = mk_mark {
                    let now = std::time::Instant::now();
                    prof_add_ns(
                        bucket,
                        (now.duration_since(prev).as_nanos() as u64).saturating_mul(16),
                    );
                    mk_mark = Some(now);
                }
            };
            for k in 0..n {
                let index = first + k;
                let used = group.entry(k);
                let handle = table + u64::from(k) * 32;
                let words = table_words[k as usize];
                // Decode already-buffered record words without re-reading title
                // memory; inline CBVs bypass `LIST_VIEWS` HashMap probes.
                let view = if !crate::descriptor::is_view_record(words) {
                    None
                } else if let Some((address, size)) = crate::descriptor::constant_record(words) {
                    Some(View::Constant(address, size))
                } else {
                    // A view this list has made before: its descriptor copied in one
                    // batch, and cached buffer SRVs refreshed in place without cloning `View`.
                    if list_views {
                        let used_kind = used.map(|u| u.kind);
                        let in_selected = used_kind.is_none() && selected.binary_search(&k).is_ok();
                        let tested = TESTED_DEPTH.get();
                        let epoch = list.epoch();
                        if let Some((mut listed, view, handled, cache_hit)) = host.make_listed_into(
                            recording,
                            words,
                            index,
                            Some(list),
                            used_kind,
                            in_selected,
                            tested.0,
                            &mut batch,
                        ) {
                            mk_charge(if cache_hit { PROF_MK_LHIT } else { PROF_MK_LMISS });
                            if handled {
                                continue;
                            }
                            let kind = used_kind.or_else(|| in_selected.then_some(listed.kind).flatten());
                            let was = (listed.ready, listed.tabled);
                            if let Some(kind) = kind {
                                if kind == ResourceType::Srv && listed.ready.0 == epoch && listed.ready.1 == tested.0 {
                                    if listed.ready.2 {
                                        TESTED_DEPTH.set((tested.0, true));
                                    }
                                } else if let Some(view) = view {
                                    let _ = crate::residency::take_staging_deferred();
                                    TESTED_DEPTH.set((tested.0, false));
                                    let aliased = readable(list, kind, &view);
                                    let depth = TESTED_DEPTH.get().1;
                                    TESTED_DEPTH.set((tested.0, tested.1 || depth));
                                    if kind == ResourceType::Srv && !aliased && !crate::residency::take_staging_deferred() {
                                        listed.ready = (list.epoch(), tested.0, depth);
                                    }
                                }
                            }
                            if let Some(title) = title_first
                                && k < own_count
                                && listed.texture
                                && listed.tabled != Some((title + k, kind.is_some()))
                            {
                                listed.tabled = Some((title + k, kind.is_some()));
                                host.texture_slot_tabled(title + k, kind.is_some());
                                if kind.is_some() {
                                    host.mirror_after(list, title + k, handle);
                                }
                            }
                            if was != (listed.ready, listed.tabled) {
                                crate::descriptor::host::note_listed(recording, words, listed);
                            }
                            mk_charge(PROF_MK_READ);
                            continue;
                        }
                    }
                    crate::descriptor::view_from_record(words)
                };
                match view {
                    Some(View::Constant(address, size)) => {
                        constants = true;
                        // Renderer port 5: title memory in place is the
                        // card's to read where it is; nothing is copied.
                        if crate::port_cbv::in_place_on() {
                            match crate::shadow::find(address, u64::from(size)).filter(|s| s.in_place()) {
                                Some(shadow) => {
                                    if host.constant_raw_at(index, &shadow.buffer, shadow.gpu(address), size) {
                                        crate::port_cbv::in_place(size);
                                        mk_charge(PROF_MK_CBV);
                                        continue;
                                    }
                                    crate::port_cbv::copied(false);
                                }
                                None => crate::port_cbv::copied(true),
                            }
                        }
                        if let Some((buffer, gpu)) = list.placed_card_cbv(address as usize, size as usize) {
                            host.constant_at_into(index, &buffer, gpu, size, &mut batch);
                            mk_charge(PROF_MK_CBV);
                            continue;
                        }
                        let slot = (std::ptr::from_ref(heap) as usize, index);
                        if list
                            .with_constants_held(address as *const u8, u64::from(size), slot, |buffer, gpu| {
                                host.constant_at_into(index, buffer, gpu, size, &mut batch);
                            })
                            .is_none()
                        {
                            host.make_null_into(index, &mut batch);
                        }
                        mk_charge(PROF_MK_CBV);
                    }
                    Some(view) => {
                        host.make_at_into(index, &view, &mut batch);
                        mk_charge(PROF_MK_LMISS);
                        let kind = used.map(|u| u.kind).or_else(|| {
                            selected.binary_search(&k).ok().and_then(|_| view_kind(&view))
                        });
                        if let Some(kind) = kind {
                            readable(list, kind, &view);
                        }
                        if let Some(title) = title_first
                            && k < own_count
                            && crate::descriptor::host::is_texture_view(&view)
                        {
                            host.texture_slot_tabled(title + k, kind.is_some());
                            if kind.is_some() {
                                host.mirror_after(list, title + k, handle);
                            }
                        }
                        mk_charge(PROF_MK_READ);
                    }
                    None => {
                        host.make_null_into(index, &mut batch);
                        if used.is_some() {
                            once!(slot, "a table entry without a view");
                        }
                        mk_charge(PROF_MK_NULL);
                    }
                }
            }
            TABLE_WORDS.with(|w| *w.borrow_mut() = table_words);
            prof_end(PROF_TBL_MAKE, t_make);
            let t_flush = prof_start();
            // Flush all descriptors into the host heap BEFORE publishing to
            // `SharedTables` so concurrent lists observe complete descriptors.
            host.flush_table_batch(&mut batch);
            TABLE_BATCH.with(|b| *b.borrow_mut() = batch);
            if !is_private {
                if !constants {
                    SharedTables::add(heap_key, host.id(), first, n);
                    self.shared.push((heap_key.0, host.id(), first));
                } else {
                    self.dynamic.push((heap_key.0, first, n));
                }
            }
            prof_end(PROF_TBL_FLUSH, t_flush);
            made.push((slot, first * 32));
        }
        made
    }

    /// The first draws, at debug level: what they bind and read
    /// (diagnostics builds).
    #[cfg(feature = "diagnostics")]
    fn trace(&self, kind: &str, count: u32, first: u32) {
        static TRACED: AtomicU64 = AtomicU64::new(0);
        if !tracing::enabled!(tracing::Level::DEBUG) {
            return;
        }
        let listed = crate::capture::listed(crate::queue::presented() + 1);
        let logged = listed || TRACED.fetch_add(1, Ordering::Relaxed) < 64;
        let targets: Vec<String> = self
            .targets
            .iter()
            .filter_map(|&t| crate::resource::host_made(t as This))
            .map(|t| {
                // SAFETY: a live resource.
                let d = unsafe { t.GetDesc() };
                format!("{}x{} f{}", d.Width, d.Height, d.Format.0)
            })
            .collect();
        let v = self.vertex[0];
        let line = format!(
            "{kind} {count} from {first} topology {} pipeline {:#x} targets {targets:?} vb {:#x}+{} stride {} reads {:?}",
            self.topology,
            self.pipeline,
            v.address,
            v.size,
            v.stride,
            self.reads(false)
        );
        if logged {
            tracing::debug!("draw {line}");
        }
        let mut frame = FRAME.lock().unwrap_or_else(|e| e.into_inner());
        if frame.len() < 256 {
            frame.push(line);
        }
    }

    /// What a draw's shaders read, one line per used resource (diagnostics
    /// builds).
    #[cfg(feature = "diagnostics")]
    fn reads(&self, compute: bool) -> Vec<String> {
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return vec!["no host pipeline".into()];
        };
        let mut out = Vec::new();
        for stage in &p.stages {
            let t = stage.translated();
            for u in &t.used {
                let what = match (u.root, self.roots_ref(compute).get(usize::from(u.slot))) {
                    (RootType::Table, Some(Root::Table(table))) => {
                        let handle = table + u64::from(u.table_offset_dwords) * 4;
                        describe(crate::descriptor::view(handle).as_ref())
                    }
                    (root, _) => format!("{root:?}"),
                };
                out.push(format!(
                    "{} {:?} s{}+{}: {what}",
                    stage.shader.hash, u.kind, u.slot, u.table_offset_dwords
                ));
            }
        }
        out
    }

    pub(crate) fn draw(
        &mut self,
        list: &HostList,
        vertices: u32,
        instances: u32,
        first: u32,
        first_instance: u32,
    ) {
        self.window = None;
        #[cfg(feature = "diagnostics")]
        self.trace("draw", vertices, first);
        if crate::streamline::hudless_wanted() {
            self.before_shown_target(list, vertices == 3 && instances == 1);
        }
        let p = self.current_pipeline();
        let ready = p.is_some_and(|p| self.prepare_for_pipeline(list, p, false, false));
        // A pipeline with the rectangle geometry stage draws the title's
        // vertices as they are; any other gets its rectangles expanded.
        let rects = self.topology == RECTANGLES && !p.is_some_and(|p| p.rects);
        let ran = ready && (!rects || p.is_some_and(|p| self.rectangles(list, p, vertices, first)));
        if ran {
            // Rectangles were expanded into their own vertex buffers.
            let (count, from) = if rects {
                (vertices / 3 * 6, 0)
            } else {
                (vertices, first)
            };
            #[cfg(feature = "diagnostics")]
            list.note_op(|| self.op_text(format!("draw {count}x{instances}"), false));
            let hud = self.hud_viewport();
            let frontend = hud.or_else(|| {
                if count == 3 && instances == 1 {
                    self.native_frontend_viewport()
                } else {
                    None
                }
            });
            if let Some(viewport) = hud {
                self.set_hud_scissors(list, viewport);
            }
            if let Some(viewport) = frontend {
                viewports(list, &[viewport]);
            }
            let t_api = prof_start();
            // SAFETY: an open list with everything set.
            unsafe {
                list.list
                    .DrawInstanced(count, instances, from, first_instance)
            };
            prof_end(PROF_API, t_api);
            if hud.is_some() && !self.scissors.is_empty() {
                scissors(list, &self.scissors);
            }
            if frontend.is_some() {
                viewports(list, &self.viewports);
            }
            self.drew(p);
            DRAWN.fetch_add(1, Ordering::Relaxed);
        }
        if !ran {
            DROPPED.fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            dropped(self.pipeline);
            // Open occlusion queries would count samples not drawn (`VICTORY_QUERIES=1`).
            list.taint_queries();
        }
    }

    /// With frame generation (`crate::streamline`), before a draw into one
    /// colour target without depth: if the target is one the title presents,
    /// the draw is told there, where the colour without the interface is
    /// copied in front of the title's interface composite. `triangle`: one
    /// triangle, one instance (the composite's shape). Only copies and
    /// barriers are recorded; the target is moved back to a render target by
    /// the draw's own preparation.
    fn before_shown_target(&self, list: &HostList, triangle: bool) {
        if self.depth != 0 {
            return;
        }
        let &[target] = self.targets.as_slice() else {
            return;
        };
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return;
        };
        if p.compute || p.mesh {
            return;
        }
        crate::streamline::before_target_draw(list, target as This, p, triangle);
    }

    /// Maps title scissors into `viewport` for HUD layout overrides.
    /// Ported from larp-main (`crates/larp-gpu/src/draw.rs`, GPL-3.0-or-later).
    fn set_hud_scissors(&mut self, list: &HostList, viewport: D3D12_VIEWPORT) {
        if self.scissors.is_empty() {
            return;
        }
        map_hud_scissors_into(&mut self.hud_scissors, &self.scissors, viewport);
        scissors(list, &self.hud_scissors);
    }

    /// Experimental radar placement and scale (`VICTORY_HUD_PLACEMENT`,
    /// `VICTORY_HUD_SCALE`) on native ultrawide / custom outputs.
    /// Ported from larp-main (`crates/larp-gpu/src/draw.rs`, GPL-3.0-or-later).
    fn hud_viewport(&mut self) -> Option<D3D12_VIEWPORT> {
        if !crate::hud_layout::active() {
            return None;
        }
        let &[target] = self.targets.as_slice() else {
            return None;
        };
        let resource = crate::resource::made_copy(target as This)?;
        // SAFETY: the shared host copy remains live for this query.
        let desc = unsafe { resource.texture.GetDesc() };
        let [viewport] = self.viewports.as_slice() else {
            return None;
        };
        if (desc.Width, desc.Height, desc.Format.0) != (3840, 2160, 28)
            || (viewport.TopLeftX, viewport.TopLeftY, viewport.Width, viewport.Height)
                != (0.0, 0.0, 3840.0, 2160.0)
        {
            return None;
        }
        let pipeline = crate::pipeline::host_pipeline(self.pipeline as This)?;
        // A stencil quad begins the radar background group. Identify its
        // geometry as well as its shader, since menus use the same shader.
        if pipeline.stages.iter().any(|s| s.shader.hash == "2372f66e8b65736f") {
            self.hud_radar_group = (|| {
                let Root::Table(table) = self.roots_ref(false).first()? else {
                    return None;
                };
                let View::Constant(address, 768) = crate::descriptor::view(*table)? else {
                    return None;
                };
                let mut bytes = [0u8; 16];
                if !crate::host::read_into(address as *const u8, &mut bytes) {
                    return None;
                }
                let x = f32::from_le_bytes(bytes[..4].try_into().ok()?);
                let translation = f32::from_le_bytes(bytes[12..].try_into().ok()?);
                Some((x - 0.3229167).abs() < 0.0001 && (translation + 0.97083336).abs() < 0.0001)
            })()
            .is_some_and(|matched| matched) as u8;
        }
        let minimap = (|| {
            if !pipeline.stages.iter().any(|s| s.shader.hash == "67e814f3c3be6dac")
                || !pipeline.stages.iter().any(|s| s.shader.hash == "46447d58f4954cd1")
            {
                return None;
            }
            let Root::Table(table) = self.roots_ref(false).first()? else {
                return None;
            };
            let View::Shader(source, _) = crate::descriptor::view(*table)? else {
                return None;
            };
            let source = crate::resource::made_copy(source as This)?;
            // SAFETY: the shared host copy remains live for this query.
            let source = unsafe { source.texture.GetDesc() };
            // The isolated radar surface observed in the retail Series X capture.
            Some((source.Width, source.Height, source.Format.0) == (994, 624, 87))
        })()
        .unwrap_or(false);
        let radar_group = self.hud_radar_group != 0;
        if minimap {
            // The adjacent clock and mouse glyph are submitted after the
            // radar texture, until the next stencil group starts.
            self.hud_radar_group = 2;
        }
        crate::hud_layout::viewport(*viewport, minimap || radar_group)
    }

    /// With a 1440p output (`VICTORY_NATIVE_1440P=1`, set by the runner when
    /// it patches the image for it): the frontend's last triangle is drawn
    /// in output pixels, but some screens project it against the legacy
    /// 3840x2160 canvas; for that draw the viewport is the canvas, so that
    /// the projection lands on the 2560x1440 target. The scissor and target
    /// stay 1440p. From DexNom's fork (`State::native_frontend_viewport`,
    /// GPL-3.0-or-later).
    fn native_frontend_viewport(&self) -> Option<D3D12_VIEWPORT> {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ENABLED.get_or_init(|| std::env::var("VICTORY_NATIVE_1440P").as_deref() == Ok("1"))
            || self.depth != 0
        {
            return None;
        }
        let [viewport] = self.viewports.as_slice() else {
            return None;
        };
        if (viewport.TopLeftX, viewport.TopLeftY, viewport.Width, viewport.Height)
            != (0.0, 0.0, 2560.0, 1440.0)
        {
            return None;
        }
        let pipeline = crate::pipeline::host_pipeline(self.pipeline as This)?;
        if !crate::streamline::interface_composite(pipeline) {
            return None;
        }
        let Root::Table(table) = self.roots_ref(false).first()? else {
            return None;
        };
        let View::Constant(address, 480) = crate::descriptor::view(table.checked_add(64)?)? else {
            return None;
        };
        let mut matrix = [0u8; 64];
        if !crate::host::read_into(address.checked_add(64)? as *const u8, &mut matrix) {
            return None;
        }
        #[rustfmt::skip]
        let legacy_projection: [f32; 16] = [
            2.0 / 3840.0, 0.0, 0.0, 0.0,
            0.0, -2.0 / 2160.0, 0.0, 0.0,
            0.0, 0.0, -1.0, 0.0,
            -1.0, 1.0, 0.0, 1.0,
        ];
        if !matrix
            .as_chunks::<4>()
            .0
            .iter()
            .zip(legacy_projection)
            .all(|(word, expected)| f32::from_le_bytes(*word) == expected)
        {
            return None;
        }
        static FIRST: std::sync::Once = std::sync::Once::new();
        FIRST.call_once(|| {
            tracing::info!("the frontend's legacy 4K projection drawn on the 1440p target")
        });
        Some(D3D12_VIEWPORT {
            Width: 3840.0,
            Height: 2160.0,
            ..*viewport
        })
    }

    /// Binds vertex buffers holding the rectangles of vertices `first..first
    /// + count` as triangles, made when the list is submitted.
    fn rectangles(&mut self, list: &HostList, p: &HostPipeline, count: u32, first: u32) -> bool {
        for slot in 0..32 {
            let elements: Vec<(u32, u32)> = p
                .inputs
                .iter()
                .filter(|e| e.slot == slot && !e.per_instance)
                .map(|e| (e.offset, e.format))
                .collect();
            if elements.is_empty() {
                continue;
            }
            let v = self.vertex[slot as usize];
            let Some((from, src_bytes, dst_bytes)) = rectangle_vertex_bounds(v, count, first) else {
                once!(slot, "rectangle vertices outside their buffer");
                return false;
            };
            if crate::shadow::find(from, src_bytes).is_none() {
                once!(slot, "rectangle vertices outside their buffer");
                return false;
            }
            let Some((gpu, to)) = list.scratch(u64::from(dst_bytes)) else {
                return false;
            };
            let (from, to, stride) = (from as usize, to as usize, v.stride as usize);
            let src_len = src_bytes as usize;
            let dst_len = dst_bytes as usize;
            list.defer_host_read(from, src_len, move || {
                // The vertices are read through the kernel, at submission; in
                // place only if that fails, with no change of mapping under
                // the read (see `crate::watch::title_memory_reading`): while
                // the world streams a change is under way most of the time,
                // and this is the thread that submits.
                let mut read = vec![0u8; src_len];
                let held = (!crate::host::read_into(from as *const u8, &mut read)).then(crate::watch::title_memory_reading);
                // SAFETY: the vertices lie in a title buffer (checked when
                // recorded) and the scratch memory is the list's.
                let (src, dst) = unsafe {
                    (
                        if held.is_some() { std::slice::from_raw_parts(from as *const u8, src_len) } else { &read[..] },
                        std::slice::from_raw_parts_mut(to as *mut u8, dst_len),
                    )
                };
                crate::primitive::expand_rects(src, dst, stride, &elements);
            });
            let view = D3D12_VERTEX_BUFFER_VIEW {
                BufferLocation: gpu,
                SizeInBytes: dst_bytes,
                StrideInBytes: v.stride,
            };
            // SAFETY: an open list; the view names live scratch memory.
            unsafe { list.list.IASetVertexBuffers(slot, Some(&[view])) };
            self.host_vb_mask &= !(1u32 << slot);
        }
        true
    }

    pub(crate) fn draw_indexed(
        &mut self,
        list: &HostList,
        indices: u32,
        instances: u32,
        first: u32,
        base: i32,
        first_instance: u32,
    ) {
        self.window = None;
        #[cfg(feature = "diagnostics")]
        self.trace("indexed", indices, first);
        if crate::streamline::hudless_wanted() {
            self.before_shown_target(list, false);
        }
        // Indexed rectangles are drawn by the rectangle geometry stage
        // alone (nothing expands them on the CPU).
        let p = self.current_pipeline();
        let lost = self.topology == RECTANGLES && !p.is_some_and(|p| p.rects);
        if lost {
            once!("indexed rectangles not drawn");
        }
        let ran = !lost && p.is_some_and(|p| self.prepare_for_pipeline(list, p, true, false));
        if ran {
            #[cfg(feature = "diagnostics")]
            list.note_op(|| self.op_text(format!("indexed {indices}x{instances}"), false));
            let hud = self.hud_viewport();
            if let Some(viewport) = hud {
                self.set_hud_scissors(list, viewport);
                viewports(list, &[viewport]);
            }
            let t_api = prof_start();
            // SAFETY: an open list with everything set.
            unsafe {
                list.list
                    .DrawIndexedInstanced(indices, instances, first, base, first_instance)
            };
            prof_end(PROF_API, t_api);
            if hud.is_some() {
                if !self.scissors.is_empty() {
                    scissors(list, &self.scissors);
                }
                viewports(list, &self.viewports);
            }
            self.drew(p);
            DRAWN.fetch_add(1, Ordering::Relaxed);
        }
        if !ran {
            DROPPED.fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            dropped(self.pipeline);
            // Open occlusion queries would count samples not drawn (`VICTORY_QUERIES=1`).
            list.taint_queries();
        }
    }
}

impl State {
    /// Shaders that can write buffers were recorded: arguments may be others
    /// from here on.
    fn buffers_written(&mut self) {
        self.quiet = false;
        match &mut self.batch {
            Some(batch) if batches() >= 2 => batch.wrote = true,
            batch => *batch = None,
        }
    }

    /// A draw with the pipeline `p` was recorded (as [`State::buffers_written`]
    /// if its shaders can store to buffers).
    fn drew(&mut self, p: Option<&HostPipeline>) {
        if p.is_none() {
            self.batch = None;
            self.quiet = false;
            self.graphics_stored = true;
            return;
        }
        let p = p.unwrap();
        if p.stages.iter().any(|stage| stage.translated().stores) {
            self.graphics_stored = true;
            if batches() == 3 {
                // Under `VICTORY_INDIRECT_BATCH=3`, declared UAV writes are tracked in
                // `list.batch_written` and raw-address stores set `b.anywhere = true`,
                // so unrelated draw UAV stores do not force mid-pass clamp flushes.
                self.buffers_written();
            } else {
                self.batch = None;
            }
        }
        if p.stages.iter().any(|stage| stage.translated().writes) {
            self.quiet = false;
        }
    }

    /// A copy, clear or resolve was recorded ([`quiet_waits`]).
    pub(crate) fn wrote(&mut self) {
        self.quiet = false;
    }

    /// Whether a full wait recorded now in `list` has anything to wait for,
    /// or is kept anyway ([`quiet_waits`]).
    pub(crate) fn wait_needed(&mut self, list: &HostList) -> bool {
        const QUIET_USE: usize = usize::MAX - 0x79;
        if list.first_use(QUIET_USE) {
            self.quiet = false;
        }
        let needed = !self.quiet;
        self.quiet = true;
        self.graphics_stored = false;
        #[cfg(feature = "diagnostics")]
        if !needed {
            crate::copystat::add(crate::copystat::C::WaitsQuiet, 1);
        }
        needed || !quiet_waits()
    }

    /// Whether something that writes was recorded in `list` since its last full
    /// wait, without marking the list quiet (used by narrowed per-resource clamp
    /// barriers that flush only the batch's sources and budget).
    fn wait_pending(&mut self, list: &HostList) -> bool {
        const QUIET_USE: usize = usize::MAX - 0x79;
        if list.first_use(QUIET_USE) {
            self.quiet = false;
        }
        let needed = !self.quiet;
        #[cfg(feature = "diagnostics")]
        if !needed {
            crate::copystat::add(crate::copystat::C::WaitsQuiet, 1);
        }
        needed || !quiet_waits()
    }

    /// A buffer was copied to: what was clamped of it ahead is clamped anew.
    pub(crate) fn copied(&mut self) {
        self.quiet = false;
        self.window = None;
        self.batch = None;
    }

    /// The title waits for earlier work (a barrier or a pipeline sync).
    pub(crate) fn synced(&mut self) {
        if self.batch.as_ref().is_some_and(|b| b.wrote && (batches() != 3 || b.anywhere)) {
            self.batch = None;
        }
    }

    /// Where the clamped record of `kind` at `arguments` (`len` bytes) of the
    /// copy `args` is, from the open batch or a new one ([`batches`]), its slot
    /// stride, and whether a new batch pass was recorded. `None` if it cannot
    /// be clamped in one.
    fn batched(
        &mut self,
        list: &HostList,
        args: &std::sync::Arc<crate::shadow::Shadow>,
        (arguments, len): (u64, u64),
        kind: u32,
    ) -> Option<(ID3D12Resource, u64, u32, bool)> {
        use crate::indirect::batch::SLOT;
        const BATCH_USE: usize = usize::MAX - 0x78;
        const DISPATCH: u32 = 2;
        // Another host list, or this one after its reset ([`windows`]).
        if list.first_use(BATCH_USE) {
            self.batch = None;
        }
        // A draw after dispatches waits for them.
        if kind != DISPATCH {
            self.synced();
        }
        if batches() == 3 && self.batch.is_some() && list.batch_written(arguments, len) {
            self.batch = None;
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::BatchArgsWritten, 1);
        }
        let (id, offset) = (args.id(), args.offset(arguments));
        if let Some(b) = &mut self.batch
            && let Some(at) = b.table.place(id, offset, kind)
        {
            return Some((b.scratch.clone(), at, SLOT, false));
        }
        self.batch = None;
        // What is held back runs before the new batch's pass.
        unsettle_indirect(list);
        let wait = if crate::host::place::narrow_groups() {
            self.wait_pending(list)
        } else {
            self.wait_needed(list)
        };
        let (mut table, scratch) = crate::indirect::open_batch(
            list,
            (id, &args.buffer),
            &argument_copies(args),
            wait,
            self.graphics_stored,
        )?;
        self.host_pipeline = 0;
        self.host_roots[1] = 0;
        self.clear_root_bindings(true);
        let at = table.place(id, offset, kind)?;
        self.batch = Some(Batch { table, scratch: scratch.clone(), wrote: false, anywhere: false });
        if batches() == 3 {
            list.batch_opened();
        }
        Some((scratch, at, SLOT, true))
    }

    /// Indirect execution of a one-argument signature of `kind` (PC
    /// numbering: 0 draw, 1 indexed draw, 2 dispatch, 10 mesh dispatch) with
    /// records `stride` bytes apart at title address `arguments`, and the
    /// record count at `count` if the title gives one: the GPU reads them
    /// from the buffer's host copy, where earlier dispatches may have
    /// written them. False if it cannot run on the host.
    pub(crate) fn execute_indirect(
        &mut self,
        list: &HostList,
        (kind, stride, max): (u32, u32, u32),
        arguments: u64,
        count: Option<u64>,
    ) -> bool {
        // Skip before the argument clamp can mutate the indirect buffer.
        #[cfg(feature = "diagnostics")]
        if crate::pipeline::is_skipped(self.pipeline as This) {
            crate::pipeline::note_drop(self.pipeline as This);
            return false;
        }
        if crate::pipeline::is_builder(self.pipeline as This) && !crate::pipeline::builder_runs() {
            return false;
        }
        const DRAW: u32 = 0;
        const INDEXED: u32 = 1;
        const DISPATCH: u32 = 2;
        const MESH: u32 = 10;
        #[cfg(feature = "diagnostics")]
        let why = |what: &str| crate::pipeline::note_why(format!("indirect kind {kind}: {what}"));
        #[cfg(not(feature = "diagnostics"))]
        let why = |_: &str| {};
        let Some(p) = self.current_pipeline() else {
            #[cfg(feature = "diagnostics")]
            crate::pipeline::note_drop(self.pipeline as This);
            return false;
        };
        if kind == DISPATCH && self.sky_miss_left_out(p) {
            once!("reflections' miss program left out for opaque and transparent surfaces (VICTORY_RAYMISS_KEEP=1 runs it)");
            return false;
        }
        // Indirect rectangles (the title's tiled lighting, 256
        // indirect draws a frame, makes their corners from the vertex
        // number) are completed by the pipeline's geometry stage: the
        // arguments stay the title's, three vertices a rectangle. They
        // cannot be expanded on the CPU, which does not know their count.
        // shortcut: in a pipeline without that stage, a rectangle with no
        // per-vertex inputs is drawn as its first triangle (three vertices,
        // half of it), and one with vertex buffers is not drawn.
        let made_rects = !p.rects
            && kind == DRAW
            && self.topology == RECTANGLES
            && !p.inputs.iter().any(|e| !e.per_instance);
        if made_rects {
            once!("indirect rectangles without vertex inputs drawn as their first triangle");
        }
        let matches_kind = match kind {
            DRAW | INDEXED => {
                (self.topology != RECTANGLES || made_rects || p.rects) && !p.compute && !p.mesh
            }
            MESH => !p.compute && p.mesh,
            DISPATCH => p.compute,
            _ => false,
        };
        if !matches_kind {
            why(&format!(
                "pipeline mismatch (compute {}, mesh {}, topology {})",
                p.compute, p.mesh, self.topology
            ));
            return false;
        }
        let t_clamp = prof_start();
        let len = u64::from(stride) * u64::from(max.max(1));
        let Some(args) = crate::shadow::find_any(arguments, len) else {
            prof_end(PROF_CLAMP, t_clamp);
            why("arguments outside title buffers");
            return false;
        };
        let counter = match count {
            Some(at) => match crate::shadow::find_any(at, 4) {
                Some(s) => Some((s, at)),
                None => {
                    prof_end(PROF_CLAMP, t_clamp);
                    why("count outside title buffers");
                    return false;
                }
            },
            None => None,
        };
        let Some(signature) = matches!(kind, DRAW | INDEXED | DISPATCH | MESH)
            .then(|| host_signature(kind, stride))
            .flatten()
        else {
            prof_end(PROF_CLAMP, t_clamp);
            why("no host signature");
            return false;
        };
        if kind == MESH && (mesh_test() == 1 || !mesh_kept(self.pipeline)) {
            prof_end(PROF_CLAMP, t_clamp);
            why("mesh draws are switched off (VICTORY_MESH_TEST=skip)");
            return false;
        }
        // Renderer port 1: arguments (or their count) in the title's memory
        // read in place ([`in_place_order`]): clamped alone, right before
        // their execution, after a wait for every earlier shader write.
        let in_place = args.in_place() || counter.as_ref().is_some_and(|(s, _)| s.in_place());
        if in_place {
            in_place_indirect(arguments, kind);
        }
        let ordered = in_place && in_place_order();
        // Alone (`VICTORY_PORT_CONSTANTS_ORDER_ALONE=1`): no batch at all.
        // Else a batch that a shader writing buffers was recorded after is
        // not used: a new one is opened here, after it (what
        // `VICTORY_INDIRECT_BATCH=1` does for every batch).
        let alone = ordered && in_place_alone();
        if ordered {
            if alone || self.batch.as_ref().is_some_and(|b| b.wrote && (batches() != 3 || b.anywhere)) {
                self.batch = None;
            }
            self.window = None;
        }
        // One record without a count: clamped in a batch (`batches`).
        let batch = if !alone && batches() > 0 && max == 1 && count.is_none() {
            args.refresh(list, arguments, len);
            self.batched(list, &args, (arguments, len), kind)
        } else {
            None
        };
        if batch.is_some() {
            self.window = None;
        }
        // A window of records clamped in one pass (`windows`): for single
        // records without a count buffer, drawn by shaders that store to no
        // buffer. Anything else ends the window: it uses the scratch buffer
        // or may write the arguments.
        const WINDOW_USE: usize = usize::MAX - 0x77;
        let offset = args.offset(arguments);
        let windowed = windows()
            && !ordered
            && kind != DISPATCH
            && max == 1
            && count.is_none()
            && !p.stages.iter().any(|stage| stage.translated().stores);
        // Another host list (a new one after a cut, or this one after its
        // reset) has another scratch buffer, or this one's with old bytes.
        if !windowed || list.first_use(WINDOW_USE) {
            self.window = None;
        }
        let same = |w: &Window| w.copy == args.id() && w.kind == kind && w.stride == stride;
        let hit = self
            .window
            .as_ref()
            .filter(|w| same(w) && offset >= w.base)
            .filter(|w| (offset - w.base) % u64::from(w.step) == 0 && (offset - w.base) / u64::from(w.step) < u64::from(w.records))
            .map(|w| (w.scratch.clone(), offset - w.base, w.step, false));
        // The scratch buffer, the record's offset there, the step to the
        // next record there, and whether a clamp pass was recorded for it.
        let (bounded, at, step, clamped) = match batch.or(hit) {
            Some(hit) => hit,
            None => {
                // A record a short step after the last window's last one
                // (the same step as that window's, if it had one): the
                // title walks the buffer, so the ones that step apart
                // after it are clamped with it.
                let (step, records) = match &self.window {
                    Some(w) if windowed && same(w) => {
                        let last = w.base + u64::from(w.records - 1) * u64::from(w.step);
                        let step = offset.saturating_sub(last);
                        let walks = step >= u64::from(stride)
                            && step <= 256
                            && step % 4 == 0
                            && (w.records == 1 || step == u64::from(w.step));
                        if walks {
                            let fit = (args.left(arguments) / step).min(WINDOW_MOST) as u32;
                            (step as u32, (if w.records == 1 { 16 } else { w.records * 2 }).min(fit).max(1))
                        } else {
                            (stride, max)
                        }
                    }
                    _ => (stride, max),
                };
                args.refresh(list, arguments, len.max(u64::from(step) * u64::from(records)));
                if let Some((s, at)) = &counter {
                    s.refresh(list, *at, 4);
                }
                // Bounded first: the clamp binds a compute pipeline of its
                // own and copies clamped active records into a scratch
                // buffer at offset 0. What is held back runs before it.
                unsettle_indirect(list);
                let count_arg = counter.as_ref().map(|(s, at)| (&s.buffer, s.offset(*at)));
                // More than the record asked for: a window clamped ahead,
                // whose unfilled slots must not spend the list's budget.
                let wait = self.wait_needed(list);
                let bounded = if windowed && records > 1 {
                    crate::indirect::bound_ahead(list, (&args.buffer, offset), (kind, step, records), wait)
                } else {
                    crate::indirect::bound(list, (&args.buffer, offset), count_arg, (kind, step, records), wait)
                };
                let Some(bounded) = bounded else {
                    prof_end(PROF_CLAMP, t_clamp);
                    self.window = None;
                    self.quiet = false;
                    why("not bounded (no clamp, or arguments not 4-byte aligned)");
                    return false;
                };
                self.host_pipeline = 0;
                self.host_roots[1] = 0;
                self.clear_root_bindings(true);
                self.window = windowed.then(|| Window {
                    copy: args.id(),
                    kind,
                    stride,
                    step,
                    base: offset,
                    records,
                    scratch: bounded.clone(),
                });
                (bounded, 0, step, true)
            }
        };
        prof_end(PROF_CLAMP, t_clamp);
        // Joined to the run before it, or weighed for the frame line
        // (`crate::indirect::merge`). In non-diagnostics builds with merging off,
        // skip the two per-draw `list.indirect_run()` mutex locks and global
        // merge-verdict counters completely (~16,200 mutex locks/frame saved).
        use crate::indirect::merge;
        let joining = merge::on();
        let track_merge = joining || cfg!(feature = "diagnostics");
        let (call_opt, verdict, joined) = if track_merge {
            #[cfg(feature = "diagnostics")]
            let rt_stamping = kind == DISPATCH && crate::host::rtstamps::on();
            #[cfg(not(feature = "diagnostics"))]
            let rt_stamping = false;
            let march_ambient = kind == DISPATCH
                && crate::ambient::march() != 0.0
                && crate::ambient::on()
                && p.stages.first().is_some_and(|s| s.shader.ambient == Some(crate::ambient::Role::March));
            let call = merge::Call {
                calls: list.title_calls(),
                rebinds: self.rebinds(),
                kind,
                pipeline: p.pso.as_raw() as usize,
                single: max == 1 && count.is_none(),
                alone: crate::pipeline::is_builder(self.pipeline as This)
                    || (kind == MESH && mesh_test() == 2)
                    || rt_stamping
                    || march_ambient,
                clamped,
                epoch: list.epoch(),
                buffer: bounded.as_raw() as usize,
                at,
                step,
            };
            let verdict;
            let joined = {
                let mut run = list.indirect_run();
                verdict = merge::verdict(run.as_ref().map(|(r, _)| r), &call);
                // One record more for the execution held back, recorded with a
                // signature of the run's step; this one's binding would be the
                // same as the run's.
                let joined = verdict == merge::Verdict::Joins
                    && joining
                    && match run.as_mut() {
                        Some((r, Some(held))) => match host_signature(kind, r.step) {
                            Some(signature) => {
                                if held.signature.as_raw() != signature.as_raw() {
                                    held.signature = ID3D12CommandSignature::clone(signature);
                                }
                                r.join(&call, call.epoch);
                                true
                            }
                            None => false,
                        },
                        _ => false,
                    };
                if !joined {
                    // What is held back runs before this binding; a binding
                    // that fails halfway leaves the list as no run's.
                    list.record_held(&mut run);
                    if let Some((r, _)) = run.as_mut() {
                        r.settled = false;
                    }
                }
                joined
            };
            merge::count(verdict, joined);
            (Some(call), verdict, joined)
        } else {
            (None, merge::Verdict::First, false)
        };
        if !joined {
            // (After the clamp of the arguments, which has its own pipeline.)
            self.march(list, p);
            let ran = match kind {
                DRAW | INDEXED => self.prepare_for_pipeline(list, p, kind == INDEXED, false),
                MESH => self.prepare_for_pipeline(list, p, false, true),
                DISPATCH => {
                    let bound = self.bind(list, p, true);
                    if bound {
                        note_defrag(p, None);
                        if crate::rr::enabled() || crate::streamline::fg_camera_wanted() {
                            self.observe_rr_dispatch(p);
                        }
                    }
                    bound
                }
                _ => false,
            };
            if !ran {
                why("prepare failed");
                return false;
            }
            #[cfg(feature = "diagnostics")]
            list.note_op(|| {
                self.op_text(format!("indirect kind {kind} max {max} at {arguments:#x}"), kind == DISPATCH)
            });
            if let Some(call) = call_opt
                && joining
                && call.single
                && !call.alone
            {
                let epoch = list.epoch();
                // Held back for the next ones to join.
                *list.indirect_run() = Some((
                    merge::Run::of(&call, epoch),
                    Some(merge::Held {
                        signature: ID3D12CommandSignature::clone(signature),
                        buffer: bounded.clone(),
                    }),
                ));
                list.hold_indirect();
            } else {
                if kind == MESH {
                    self.mesh_scissor(list, true);
                }
                // SAFETY: an open list with everything set; the scratch buffer and
                // host copies are kept alive by the list, and the signature is cached.
                #[cfg(feature = "diagnostics")]
                let stamp = if kind == DISPATCH { crate::host::rtstamps::before(&list.list) } else { None };
                let t_api = prof_start();
                unsafe {
                    list.list.ExecuteIndirect(
                        signature,
                        max,
                        &bounded,
                        at,
                        counter.as_ref().map(|(s, _)| &s.buffer),
                        counter.as_ref().map_or(0, |(s, at)| s.offset(*at)),
                    )
                };
                prof_end(PROF_API, t_api);
                if kind == MESH {
                    self.mesh_scissor(list, false);
                }
                #[cfg(feature = "diagnostics")]
                if stamp.is_some() {
                    crate::host::rtstamps::after(&list.list, stamp, self.stamp_kind(p), p.pso.as_raw() as usize, &p.name);
                }
                if let Some(call) = call_opt {
                    let epoch = list.epoch();
                    let mut run = list.indirect_run();
                    match run.as_mut() {
                        Some((r, _)) if verdict == merge::Verdict::Joins => r.join(&call, epoch),
                        _ => *run = Some((merge::Run::of(&call, epoch), None)),
                    }
                }
            }
        }
        #[cfg(feature = "diagnostics")]
        list.ran_indirect(p.pso.as_raw() as usize, &p.name, kind, max, &self.user);
        if kind == DISPATCH {
            self.buffers_written();
        } else {
            self.drew(Some(p));
        }
        // The stand-in for reflections after the program that gives rays
        // that found nothing the sky (`crate::ambient`, `Role::Miss`): the
        // execution held back is recorded first. (Not after one joined to
        // the run before: the tables noted are another program's.)
        if kind == DISPATCH
            && !joined
            && let Some(role @ crate::ambient::Role::Miss) = p.stages.first().and_then(|s| s.shader.ambient)
            && crate::ambient::on()
        {
            unsettle_indirect(list);
            if self.ambient(list, p, role) {
                self.host_pipeline = 0;
                self.host_roots[1] = 0;
                self.clear_root_bindings(true);
            }
        }
        // The scratch buffer stays readable as arguments: the next draw of
        // the window reads it with no barrier, and the next clamp moves it
        // back (`crate::indirect`).
        if kind == DISPATCH {
            DISPATCHED.fetch_add(1, Ordering::Relaxed);
        } else {
            DRAWN.fetch_add(1, Ordering::Relaxed);
        }
        true
    }
}

/// Whether opaque and alpha `CS_RayMiss` dispatches are skipped when BVH is
/// off (`VICTORY_RAYMISS_KEEP=1` restores them).
pub(crate) fn raymiss_left_out() -> bool {
    static KEEP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    !*KEEP.get_or_init(|| std::env::var_os("VICTORY_RAYMISS_KEEP").is_some_and(|v| v == "1"))
        && !crate::pipeline::builder_runs()
        && !crate::rt::active()
}

/// Before something is recorded into `list` for an indirect execution (a
/// clamp pass, a binding): the execution held back is recorded first, and
/// the list's run is no longer one the next execution can join without
/// binding again ([`crate::indirect::merge`]).
fn unsettle_indirect(list: &HostList) {
    if !crate::indirect::merge::on() && !cfg!(feature = "diagnostics") {
        return;
    }
    list.flush_indirect();
    if let Some((run, _)) = list.indirect_run().as_mut() {
        run.settled = false;
    }
}

/// `DispatchX`: the counts are threads (the console's dispatch initiator bit
/// "use thread dimensions"; DexNom/VIctory bc3cd4b0). Taken for groups, a
/// rehydration stage of the structure builder ran up to 64 times its threads
/// and stored over the structures after its own (runs light-1 to light-9).
const THREAD_DIMENSIONS: u32 = 0x20;

/// `VICTORY_THREAD_DIMENSIONS=0`: such counts are taken for groups, as before.
fn thread_dimensions() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_THREAD_DIMENSIONS").is_none_or(|v| v != "0"))
}

/// The groups of `size` threads that hold `threads`.
fn dispatch_groups(threads: [u32; 3], size: [u32; 3]) -> [u32; 3] {
    std::array::from_fn(|i| threads[i].div_ceil(size[i]))
}

/// Bytes needed for the per-dispatch wave-lockstep LDS scratch buffer
/// (`VICTORY_LDS_LOCKSTEP=1`), capped at 256 MiB (`1 << 28`).
fn wave_scratch_bytes(grid: [u32; 3]) -> Option<u64> {
    if grid.contains(&0) {
        return Some(0);
    }
    grid.into_iter()
        .try_fold(u64::from(victory_shader::emit::WAVE_SCRATCH_BYTES), |bytes, groups| {
            bytes.checked_mul(u64::from(groups))
        })
        .filter(|&bytes| bytes <= 1 << 28)
}

/// Where a compute pipeline's user data has a word the host computes: the
/// root parameter and the dword in it.
fn compute_word(p: &HostPipeline, kind: u32) -> Option<(u32, u32)> {
    let stage = p.stages.first().filter(|_| p.compute)?;
    let (param, _) = stage.user_data?;
    let word = stage.translated().host.user_data.iter().find(|u| u.root == RootType::Other(kind))?;
    Some((param, word.index))
}

#[cfg(test)]
mod thread_tests {
    use super::*;

    #[test]
    fn wave_scratch_checks_grid_before_allocating() {
        assert_eq!(wave_scratch_bytes([2, 3, 4]), Some(24 * 512));
        assert_eq!(wave_scratch_bytes([u32::MAX, u32::MAX, 0]), Some(0));
        assert_eq!(wave_scratch_bytes([512, 1024, 1]), Some(1 << 28));
        assert_eq!(wave_scratch_bytes([513, 1024, 1]), None);
        assert_eq!(wave_scratch_bytes([u32::MAX; 3]), None);
    }

    #[test]
    fn rectangle_vertex_bounds_widens_first_plus_count() {
        let view = VertexView {
            address: 0x1000_0000,
            size: 96,
            stride: 16,
        };
        assert_eq!(rectangle_vertex_bounds(view, 3, 1), Some((0x1000_0010, 48, 96)));
        assert_eq!(rectangle_vertex_bounds(view, 3, u32::MAX - 2), None);
        assert_eq!(rectangle_vertex_bounds(view, u32::MAX, 1), None);
        let wrap_addr = VertexView {
            address: u64::MAX - 16,
            ..view
        };
        assert_eq!(rectangle_vertex_bounds(wrap_addr, 3, 2), None);
        assert_eq!(rectangle_vertex_bounds(wrap_addr, 3, 0), None);
        let wide = VertexView {
            size: u32::MAX,
            stride: 0x4000_0000,
            ..view
        };
        assert_eq!(rectangle_vertex_bounds(wide, 3, 0), None);
    }

    #[test]
    fn snapshot_view_addresses_resolves_split_pairs_once() {
        use victory_shader::emit::{USER_VIEW_ADDRESS, UserData};
        let ud = [
            UserData { index: 0, slot: 2, root: RootType::Other(USER_VIEW_ADDRESS), dword: 8 },
            UserData { index: 1, slot: 2, root: RootType::Other(USER_VIEW_ADDRESS + 1), dword: 8 },
            UserData { index: 2, slot: 3, root: RootType::Other(USER_VIEW_ADDRESS + 1), dword: 0 },
        ];
        let mut calls = 0u64;
        let got = snapshot_view_addresses(&ud, |slot, dword| {
            calls += 1;
            (u64::from(slot) << 32) | u64::from(dword) | (calls << 48)
        });
        assert_eq!(calls, 2);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0], ((2, 8), (1u64 << 48) | (2u64 << 32) | 8));
        assert_eq!(got[1], ((3, 0), (2u64 << 48) | (3u64 << 32)));
    }

    #[test]
    fn threads_are_counted_in_the_programs_groups() {
        assert_eq!(dispatch_groups([8847, 1, 1], [64, 1, 1]), [139, 1, 1]);
        assert_eq!(dispatch_groups([74, 1, 1], [64, 1, 1]), [2, 1, 1]);
        assert_eq!(dispatch_groups([32, 1, 1], [32, 1, 1]), [1, 1, 1]);
        assert_eq!(dispatch_groups([0, 12, 9], [64, 4, 4]), [0, 3, 3]);
    }
}

/// The host command signature for one argument of `kind` with records
/// `stride` bytes apart (no root arguments, so no root signature), made
/// once and cached per thread to avoid mutex locking and COM AddRef/Release
/// on every indirect execution.
fn host_signature(kind: u32, stride: u32) -> Option<&'static ID3D12CommandSignature> {
    thread_local! {
        static LOCAL: std::cell::RefCell<Vec<((u32, u32), &'static ID3D12CommandSignature)>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }
    if let Some(sig) = LOCAL.with(|local| {
        local
            .borrow()
            .iter()
            .find(|&&(k, _)| k == (kind, stride))
            .map(|&(_, s)| s)
    }) {
        return Some(sig);
    }
    static MADE: std::sync::Mutex<Vec<((u32, u32), &'static ID3D12CommandSignature)>> =
        std::sync::Mutex::new(Vec::new());
    let sig = {
        let mut made = MADE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&(_, s)) = made.iter().find(|&&(k, _)| k == (kind, stride)) {
            s
        } else {
            let argument = D3D12_INDIRECT_ARGUMENT_DESC {
                Type: D3D12_INDIRECT_ARGUMENT_TYPE(kind as i32),
                ..Default::default()
            };
            let desc = D3D12_COMMAND_SIGNATURE_DESC {
                ByteStride: stride,
                NumArgumentDescs: 1,
                pArgumentDescs: &argument,
                NodeMask: 0,
            };
            let mut signature: Option<ID3D12CommandSignature> = None;
            // SAFETY: a description of one argument; no root arguments.
            let result = unsafe {
                crate::host::host()?.device.CreateCommandSignature(
                    &desc,
                    None::<&ID3D12RootSignature>,
                    &mut signature,
                )
            };
            if let Err(e) = result {
                once!(error = %e, kind, stride, "host command signature refused");
                return None;
            }
            let signature: &'static ID3D12CommandSignature = Box::leak(Box::new(signature?));
            made.push(((kind, stride), signature));
            signature
        }
    };
    LOCAL.with(|local| local.borrow_mut().push(((kind, stride), sig)));
    Some(sig)
}

/// Gets what a shader reads or writes through a view ready: buffer data
/// copied, textures moved to the state they need.
pub(crate) fn view_kind(view: &View) -> Option<ResourceType> {
    match view {
        View::Shader(..) | View::Placed(false, ..) => Some(ResourceType::Srv),
        View::Unordered(..) | View::Placed(true, ..) => Some(ResourceType::Uav),
        _ => None,
    }
}

/// The host state a depth view needs of its texture: the read state if the
/// view writes no plane the format has (the title's read-only flags), else
/// the write state.
/// shortcut: whole textures have one state, so a view that writes one of
/// two planes counts as writing.
fn depth_state(texture: &ID3D12Resource, desc: Option<&D3D12_DEPTH_STENCIL_VIEW_DESC>) -> u32 {
    // D16_UNORM and D32_FLOAT: depth formats without a stencil plane.
    const ONE_PLANE: [i32; 2] = [55, 40];
    let Some(desc) = desc else {
        return DEPTH_WRITE;
    };
    let format = if desc.Format.0 == 0 {
        // SAFETY: a live texture; a view without a format has its own.
        unsafe { texture.GetDesc() }.Format.0
    } else {
        desc.Format.0
    };
    let mut needed = D3D12_DSV_FLAG_READ_ONLY_DEPTH.0;
    if !ONE_PLANE.contains(&format) {
        needed |= D3D12_DSV_FLAG_READ_ONLY_STENCIL.0;
    }
    if desc.Flags.0 & needed == needed {
        DEPTH_READ
    } else {
        DEPTH_WRITE
    }
}

/// A few things, up to `N` of them without memory of the heap: what a draw's
/// tables are gone through with, some six lists a stage.
pub(crate) struct Few<T, const N: usize> {
    few: [T; N],
    len: usize,
    /// All of them, if they are more.
    many: Vec<T>,
}

impl<T: Copy + Default, const N: usize> Default for Few<T, N> {
    fn default() -> Self {
        Few { few: [T::default(); N], len: 0, many: Vec::new() }
    }
}

impl<T: Copy, const N: usize> Few<T, N> {
    fn push(&mut self, what: T) {
        if self.many.is_empty() && self.len < N {
            self.few[self.len] = what;
            self.len += 1;
        } else {
            if self.many.is_empty() {
                self.many.extend_from_slice(&self.few);
            }
            self.many.push(what);
        }
    }
}

impl<T, const N: usize> std::ops::Deref for Few<T, N> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        if self.many.is_empty() { &self.few[..self.len] } else { &self.many }
    }
}

impl<T, const N: usize> std::ops::DerefMut for Few<T, N> {
    fn deref_mut(&mut self) -> &mut [T] {
        if self.many.is_empty() { &mut self.few[..self.len] } else { &mut self.many }
    }
}

/// A reader whose entries of a [`FreshTable`] were brought up to date at the
/// table's epoch, plus whether those entries read the tested depth target.
#[derive(Clone, Copy, Default)]
struct ReadyReader {
    plan: usize,
    tested_depth: usize,
    direct_len: u32,
    stores: bool,
    depth: bool,
}

type ReadyKey = (usize, usize, u32, bool);

impl ReadyReader {
    #[inline]
    fn key(&self) -> ReadyKey {
        (self.plan, self.tested_depth, self.direct_len, self.stores)
    }

    #[inline]
    fn same_reader(&self, other: &Self) -> bool {
        self.plan == other.plan
            && self.direct_len == other.direct_len
            && self.stores == other.stores
            && self.tested_depth == other.tested_depth
    }
}

/// Readers that brought a [`FreshTable`] up to date at its current epoch:
/// linear scan up to 16 readers, promoted to an O(1) hash map (up to 512)
/// so 100+ material pipelines sharing global descriptor tables stay cached.
/// `Many` is boxed to keep `ReadySet` (and every `FreshTable`) at `Vec` size.
#[allow(clippy::box_collection)]
enum ReadySet {
    Small(Vec<ReadyReader>),
    Many(Box<std::collections::HashMap<ReadyKey, bool, std::hash::BuildHasherDefault<crate::host::AddressHash>>>),
}

impl Default for ReadySet {
    fn default() -> Self {
        Self::Small(Vec::new())
    }
}

/// `VICTORY_TABLE_DEDUPE=1` (off): a descriptor table a draw needs made
/// afresh whose records equal, word for word, those of a table made afresh
/// at another address of the same heap in the same list reuses that table's
/// dynamic slots instead of taking new ones.
pub(crate) fn table_dedupe() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TABLE_DEDUPE").is_some_and(|v| v == "1"))
}

/// Since the last frame-rate line: tables that reused another's slots
/// ([`table_dedupe`]), and the slots they spared.
pub(crate) static TABLE_DEDUPE: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// A table made afresh in dynamic slots, in a list ([`State::tables`]).
struct FreshTable {
    first: u32,
    /// The list's epoch ([`HostList::epoch`]) at which all its entries that
    /// these readers (a stage's list of what it reads, whether it stores, the
    /// tested depth target) read were brought up to date, and whether that read the
    /// tested depth target.
    epoch: u64,
    ready: ReadySet,
}

impl FreshTable {
    fn find_ready(&self, epoch: u64, reader: &ReadyReader) -> Option<bool> {
        if self.epoch != epoch {
            return None;
        }
        match &self.ready {
            ReadySet::Small(list) => list.iter().find(|r| r.same_reader(reader)).map(|r| r.depth),
            ReadySet::Many(map) => map.get(&reader.key()).copied(),
        }
    }

    fn note_ready(&mut self, epoch: u64, mut reader: ReadyReader, depth: bool) {
        if self.epoch != epoch {
            self.epoch = epoch;
            match &mut self.ready {
                ReadySet::Small(list) => list.clear(),
                ReadySet::Many(map) => map.clear(),
            }
        }
        match &mut self.ready {
            ReadySet::Small(list) => {
                if let Some(existing) = list.iter_mut().find(|r| r.same_reader(&reader)) {
                    existing.depth = depth;
                    return;
                }
                if list.len() < 16 {
                    reader.depth = depth;
                    list.push(reader);
                } else {
                    let mut map = std::collections::HashMap::with_capacity_and_hasher(
                        32,
                        std::hash::BuildHasherDefault::<crate::host::AddressHash>::default(),
                    );
                    for r in list.drain(..) {
                        map.insert(r.key(), r.depth);
                    }
                    map.insert(reader.key(), depth);
                    self.ready = ReadySet::Many(Box::new(map));
                }
            }
            ReadySet::Many(map) => {
                if map.len() < 512 {
                    map.insert(reader.key(), depth);
                }
            }
        }
    }
}

/// Whether a table a list reads again, with nothing changed in the list
/// since, is left as it is (`VICTORY_READY_ONCE=0`: every entry is gone
/// through again at every draw).
fn ready_once() -> bool {
    crate::toggled!("VICTORY_READY_ONCE")
}

/// Whether a table made afresh with no constant views in it is shared across
/// lists of the same frame (`VICTORY_SHARED_TABLES=1`; off, each list makes
/// its own).
fn shared_tables() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SHARED_TABLES").is_some_and(|v| v == "1"))
}

/// Whether a shared table whose last list has run stays parked for later lists
/// of the same frame (`VICTORY_PARK_TABLES=1`, with [`shared_tables`]).
fn park_tables() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PARK_TABLES").is_some_and(|v| v == "1"))
}

/// Whether a table that finds no free dynamic slots reuses a shared table made
/// this frame from identical records at another table (`VICTORY_SAME_TABLES=1`,
/// with [`shared_tables`]).
fn same_tables() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SAME_TABLES").is_some_and(|v| v == "1"))
}

/// Releases parked shared tables belonging to `(heap, host)` and retries
/// allocating `n` dynamic slots (quietly) if any were unparked.
fn unparked_room_try(heap: usize, host: &crate::descriptor::host::HostHeap, n: u32) -> Option<u32> {
    SharedTables::unpark(heap, host).then(|| host.dynamic_try(n)).flatten()
}

/// Allocates `n` consecutive dynamic descriptor slots without dropping draws
/// under 13k-draw fragmentation or 1-frame-in-flight pressure:
/// 1. Proactively unparks parked shared tables once free slots drop below 64k
///    so parked entries never shatter the bitmap into `< n` holes.
/// 2. Reclaims parked tables and already-landed command lists without GPU waits.
/// 3. Falls back to bounded `settle_for_fence()` + short retries while
///    `victory-submit` drains earlier frame lists from `LANE` (deadlock-free
///    even on `victory-thin` workers).
/// 4. Logs via `host.dynamic(n)` only if every reclamation attempt fails.
fn take_dynamic_slots(heap: usize, host: &crate::descriptor::host::HostHeap, n: u32) -> Option<u32> {
    if host.dynamic_free() < 65_536 {
        let _ = SharedTables::unpark(heap, host);
    }
    if let Some(first) = host.dynamic_try(n) {
        return Some(first);
    }
    if let Some(first) = unparked_room_try(heap, host, n) {
        return Some(first);
    }
    if crate::host::recycle_landed_now()
        && let Some(first) = host.dynamic_try(n).or_else(|| unparked_room_try(heap, host, n))
    {
        return Some(first);
    }
    for round in 0..16 {
        crate::host::settle_for_fence();
        let _ = crate::host::recycle_landed_now();
        if let Some(first) = host.dynamic_try(n).or_else(|| unparked_room_try(heap, host, n)) {
            return Some(first);
        }
        if crate::queue::queued() == 0 && round >= 1 {
            break;
        }
        if round < 2 {
            std::thread::yield_now();
        } else {
            std::thread::sleep(std::time::Duration::from_micros(500));
        }
    }
    host.dynamic(n)
}

/// Title heap, then `(table, slot count, record hash)`.
type FreshKey = (usize, (u64, u32, u64));

/// Tables made afresh this frame with no constant views, shared across command
/// lists (`VICTORY_SHARED_TABLES=1`). A run of dynamic slots is released once
/// the last list using it has completed, or parked until the next frame / until
/// dynamic slots run low when `VICTORY_PARK_TABLES=1`.
#[derive(Default)]
struct SharedTables {
    frame: u64,
    /// `(FreshKey, host heap id) -> first dynamic slot`, made this frame.
    made: std::collections::HashMap<(FreshKey, u64), u32, std::hash::BuildHasherDefault<crate::host::AddressHash>>,
    /// `(title heap, host heap id, first dynamic slot) -> (slot count, users, key)`.
    /// `users == 0` means the run is parked. `users` is atomic so concurrent
    /// `SharedTables::find` / `find_same` lookups can increment it under a shared
    /// `RwLock` read guard without serializing all 16 `victory-list` workers.
    held: std::collections::HashMap<(usize, u64, u32), (u32, std::sync::atomic::AtomicU32, (u64, u32, u64)), std::hash::BuildHasherDefault<crate::host::AddressHash>>,
    /// `(title heap, host heap id, slot count, record hash) -> first dynamic slot`
    /// for `VICTORY_SAME_TABLES=1`.
    same: std::collections::HashMap<(usize, u64, u32, u64), u32, std::hash::BuildHasherDefault<crate::host::AddressHash>>,
    /// Count of currently parked runs (atomic for shared-read unparking).
    parked: std::sync::atomic::AtomicU32,
    /// Parked runs of past frames queued to be released once the lock is dropped:
    /// `(title heap, host heap id, first dynamic slot, slot count)`.
    gone: Vec<(usize, u64, u32, u32)>,
}

static SHARED_TABLES: std::sync::RwLock<Option<SharedTables>> = std::sync::RwLock::new(None);
/// Lock-free mirror of `SHARED_TABLES.parked` so `SharedTables::unpark` skips
/// acquiring `SHARED_TABLES` whenever zero runs are parked.
static SHARED_PARKED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

impl SharedTables {
    fn this_frame(&mut self, frame: u64) {
        if self.frame != frame {
            self.frame = frame;
            self.made.clear();
            self.same.clear();
            self.unparked(None);
        }
    }

    /// Moves parked runs of one `(heap, host_id)` (or all if `None`) to `gone`.
    fn unparked(&mut self, heap: Option<(usize, u64)>) -> bool {
        let parked = *self.parked.get_mut();
        if parked == 0 {
            return false;
        }
        let before = self.gone.len();
        let (made, same, gone) = (&mut self.made, &mut self.same, &mut self.gone);
        self.held.retain(|&(at, id, first), (n, users, key)| {
            if *users.get_mut() > 0 || heap.is_some_and(|h| h != (at, id)) {
                return true;
            }
            if made.get(&((at, *key), id)) == Some(&first) {
                made.remove(&((at, *key), id));
            }
            if same.get(&(at, id, key.1, key.2)) == Some(&first) {
                same.remove(&(at, id, key.1, key.2));
            }
            gone.push((at, id, first, *n));
            false
        });
        let taken = self.gone.len() - before;
        *self.parked.get_mut() = parked - taken as u32;
        taken > 0
    }

    fn found(&mut self, frame: u64, key: FreshKey, id: u64) -> Option<u32> {
        self.this_frame(frame);
        let first = *self.made.get(&(key, id))?;
        self.used(key.0, id, first)
    }

    fn found_same(&mut self, frame: u64, heap: usize, id: u64, n: u32, contents: u64) -> Option<u32> {
        self.this_frame(frame);
        let first = *self.same.get(&(heap, id, n, contents))?;
        self.used(heap, id, first)
    }

    fn used(&mut self, heap: usize, id: u64, first: u32) -> Option<u32> {
        let users = self.held.get_mut(&(heap, id, first))?.1.get_mut();
        if *users == 0 {
            *self.parked.get_mut() -= 1;
        }
        *users += 1;
        Some(first)
    }

    /// Shared-read equivalent of [`Self::used`]; returns `(first, unparked)`.
    fn used_shared(&self, heap: usize, id: u64, first: u32) -> Option<(u32, bool)> {
        let users = &self.held.get(&(heap, id, first))?.1;
        let unparked = users.fetch_add(1, Ordering::AcqRel) == 0;
        if unparked {
            self.parked.fetch_sub(1, Ordering::AcqRel);
        }
        Some((first, unparked))
    }

    fn added(&mut self, frame: u64, key: FreshKey, id: u64, first: u32, n: u32) {
        self.this_frame(frame);
        self.made.insert((key, id), first);
        self.same.insert((key.0, id, key.1.1, key.1.2), first);
        self.held.insert((key.0, id, first), (n, std::sync::atomic::AtomicU32::new(1), key.1));
    }

    fn dropped(&mut self, heap: usize, id: u64, first: u32, park: bool) -> Option<u32> {
        let held = self.held.get_mut(&(heap, id, first))?;
        let users = held.1.get_mut();
        *users -= 1;
        if *users > 0 {
            return None;
        }
        // Still the active run a later list this frame would find.
        if park && self.made.get(&((heap, held.2), id)) == Some(&first) {
            *self.parked.get_mut() += 1;
            return None;
        }
        let (n, _, key) = self.held.remove(&(heap, id, first))?;
        if self.made.get(&((heap, key), id)) == Some(&first) {
            self.made.remove(&((heap, key), id));
        }
        if self.same.get(&(heap, id, key.1, key.2)) == Some(&first) {
            self.same.remove(&(heap, id, key.1, key.2));
        }
        Some(n)
    }

    fn find(key: FreshKey, id: u64) -> Option<u32> {
        let frame = crate::frame::current();
        {
            let guard = SHARED_TABLES.read().unwrap_or_else(|e| e.into_inner());
            if let Some(shared) = guard.as_ref()
                && shared.frame == frame
            {
                let res = shared
                    .made
                    .get(&(key, id))
                    .copied()
                    .and_then(|first| shared.used_shared(key.0, id, first));
                if let Some((first, unparked)) = res {
                    if unparked {
                        SHARED_PARKED.fetch_sub(1, Ordering::AcqRel);
                    }
                    return Some(first);
                }
                return None;
            }
        }
        let mut guard = SHARED_TABLES.write().unwrap_or_else(|e| e.into_inner());
        let shared = guard.get_or_insert_with(Default::default);
        let found = shared.found(frame, key, id);
        SHARED_PARKED.store(*shared.parked.get_mut(), Ordering::Release);
        let gone = std::mem::take(&mut shared.gone);
        drop(guard);
        Self::give_back(gone);
        found
    }

    fn find_same(heap: usize, id: u64, n: u32, contents: u64) -> Option<u32> {
        let frame = crate::frame::current();
        {
            let guard = SHARED_TABLES.read().unwrap_or_else(|e| e.into_inner());
            if let Some(shared) = guard.as_ref()
                && shared.frame == frame
            {
                let res = shared
                    .same
                    .get(&(heap, id, n, contents))
                    .copied()
                    .and_then(|first| shared.used_shared(heap, id, first));
                if let Some((first, unparked)) = res {
                    if unparked {
                        SHARED_PARKED.fetch_sub(1, Ordering::AcqRel);
                    }
                    return Some(first);
                }
                return None;
            }
        }
        let mut guard = SHARED_TABLES.write().unwrap_or_else(|e| e.into_inner());
        let shared = guard.get_or_insert_with(Default::default);
        let found = shared.found_same(frame, heap, id, n, contents);
        SHARED_PARKED.store(*shared.parked.get_mut(), Ordering::Release);
        let gone = std::mem::take(&mut shared.gone);
        drop(guard);
        Self::give_back(gone);
        found
    }

    fn add(key: FreshKey, id: u64, first: u32, n: u32) {
        let mut guard = SHARED_TABLES.write().unwrap_or_else(|e| e.into_inner());
        let shared = guard.get_or_insert_with(Default::default);
        shared.added(crate::frame::current(), key, id, first, n);
        SHARED_PARKED.store(*shared.parked.get_mut(), Ordering::Release);
        let gone = std::mem::take(&mut shared.gone);
        drop(guard);
        Self::give_back(gone);
    }

    fn give_back(gone: Vec<(usize, u64, u32, u32)>) {
        for (heap, id, first, n) in gone {
            crate::descriptor::release_dynamic_id(heap, id, first, n);
        }
    }

    fn unpark(heap: usize, host: &crate::descriptor::host::HostHeap) -> bool {
        if SHARED_PARKED.load(Ordering::Acquire) == 0 {
            return false;
        }
        let mut guard = SHARED_TABLES.write().unwrap_or_else(|e| e.into_inner());
        let Some(shared) = guard.as_mut() else {
            return false;
        };
        let before = shared.gone.len();
        let unparked = shared.unparked(Some((heap, host.id())));
        SHARED_PARKED.store(*shared.parked.get_mut(), Ordering::Release);
        if !unparked {
            return false;
        }
        let ours = shared.gone.split_off(before);
        drop(guard);
        for (_, _, first, n) in ours {
            host.release(first, n);
        }
        true
    }

    fn let_go(heap: usize, id: u64, first: u32) {
        let n = {
            let mut guard = SHARED_TABLES.write().unwrap_or_else(|e| e.into_inner());
            guard.as_mut().and_then(|shared| {
                let n = shared.dropped(heap, id, first, park_tables());
                SHARED_PARKED.store(*shared.parked.get_mut(), Ordering::Release);
                n
            })
        };
        if let Some(n) = n {
            crate::descriptor::release_dynamic_id(heap, id, first, n);
        }
    }
}

/// A table entry as [`SAME_ENTRIES`] knows it: its handle, the heap, read as
/// what, the 3-dword view record, and the depth target the draw only tests.
type SameEntry = (u64, usize, ResourceType, [u32; 3], usize);

thread_local! {
    /// Non-UAV entries of non-fresh tables that the list at this epoch
    /// ([`HostList::epoch`]) already brought up to date (`VICTORY_TABLE_SAME=1`).
    static SAME_ENTRIES: std::cell::RefCell<(
        u64,
        std::collections::HashMap<SameEntry, bool, std::hash::BuildHasherDefault<crate::host::AddressHash>>,
    )> = std::cell::RefCell::new((0, std::collections::HashMap::default()));
}

/// Whether an entry of a table not made afresh, read again in a list for the
/// same reader with nothing changed in the list since, is left as it is
/// (`VICTORY_TABLE_SAME=0`: off; on by default).
fn table_same() -> bool {
    crate::toggled!("VICTORY_TABLE_SAME")
}

/// A hash of records' words: 64 bits, two multiplications a record. (The
/// standard library's took 3 % of the recording threads' time.)
#[derive(Default)]
struct RecordHash(u64);

impl RecordHash {
    fn add(&mut self, [a, b, c]: [u32; 3]) {
        let fold = |x: u64, y: u64| {
            let p = u128::from(x) * u128::from(y);
            p as u64 ^ (p >> 64) as u64
        };
        let words = u64::from(a) << 32 | u64::from(b);
        let first = fold(self.0 ^ words ^ 0x2d35_8dcc_aa6c_78a5, 0x8bb8_4b93_962e_acc9 ^ u64::from(c));
        self.0 = fold(first ^ 0x4b33_a62e_d433_d4a3, 0x4d5a_2da5_1de1_aa47 ^ self.0.rotate_left(23)) ^ first;
    }
}

fn readable(list: &HostList, kind: ResourceType, view: &View) -> bool {
    const UNORDERED_ACCESS: u32 = 0x8;
    let placed = crate::descriptor::host::placed_texture(view);
    let view = placed.as_ref().unwrap_or(view);
    // Buffer views read title memory: their range is copied at submission;
    // what shaders write through unordered access goes back to it after.
    if let Some((shadow, address, len)) = crate::descriptor::host::buffer_copy(view) {
        shadow.refresh(list, address, len);
        if kind == ResourceType::Uav {
            // A shader that cannot store to buffers leaves the range as
            // the title has it: nothing to find afterwards.
            if STORES.get() || !write_skip() {
                shadow.shader_writes(list, address, len, 0);
            } else {
                #[cfg(feature = "diagnostics")]
                {
                    crate::copystat::add(crate::copystat::C::GpuWritesLeftOut, 1);
                    crate::copystat::add(crate::copystat::C::GpuWritesLeftOutBytes, len);
                }
            }
        }
    }
    match (view, kind) {
        (View::Shader(resource, _), ResourceType::Srv) => {
            // A view the title placed, in another format, in the memory of
            // a texture the host writes: either viewed directly in that
            // texture's own host copy (`VICTORY_ALIAS_VIEW=1`) or copied on
            // the host (`crate::texture::alias`).
            let source = crate::resource::alias_of(*resource as This);
            if source.is_none() {
                crate::resource::alias_gone(*resource as This);
            }
            let through = source
                .as_ref()
                .filter(|source| crate::resource::alias_through(*resource as This, source.get()))
                .map(|source| source.get() as usize);
            let aliased = through.is_some()
                || source
                    .as_ref()
                    .is_some_and(|source| crate::texture::alias(list, *resource as This, source.get()));
            if source.is_some() {
                ALIAS_READS[usize::from(through.is_none())].fetch_add(1, Ordering::Relaxed);
            }
            let resource = &through.unwrap_or(*resource);
            if !aliased
                && let Some(t) = crate::resource::host_copy(*resource as This)
                && t.flags() & 0x7 == 0
            {
                // (A texture the title writes: no target, depth or unordered
                // access, `crate::texture::title_written`.)
                // Of a texture the title placed, the levels the view shows.
                let first = match (&placed, view) {
                    (Some(_), View::Shader(_, Some(desc))) => crate::resource::first_mip(desc),
                    _ => 0,
                };
                crate::texture::upload_from(list, *resource as This, first);
            }
            // A depth texture shaders also write: what they wrote, first.
            list.twin_use(*resource as This, false, false);
            // The depth target the draw only tests is read in both ways at
            // once: both read states, which its preparation asks for too.
            let (tested, _) = TESTED_DEPTH.get();
            let state = if tested != 0 && tested == *resource {
                TESTED_DEPTH.set((tested, true));
                DEPTH_READ | SHADER_RESOURCE
            } else {
                SHADER_RESOURCE
            };
            crate::list::ensure_state(list, *resource as This, state);
            #[cfg(feature = "diagnostics")]
            if tracing::enabled!(tracing::Level::DEBUG)
                && let Some(t) = crate::resource::host_resource(*resource as This)
            {
                // SAFETY: a live resource.
                let d = unsafe { t.GetDesc() };
                if d.Flags.0 & 7 == 0 {
                    tracing::debug!(
                        resource = format_args!("{resource:#x}"),
                        ?d,
                        "a shader reads a texture the title fills"
                    );
                }
            }
            aliased
        }
        (View::Unordered(resource, _, _), ResourceType::Uav) => {
            #[cfg(feature = "diagnostics")]
            crate::capture::note_target(*resource as This);
            // Some compute-written textures are also read by the title CPU.
            list.texture_written(*resource as This);
            // Unordered access to a depth texture is its colour twin's.
            if !list.twin_use(*resource as This, true, true) {
                crate::list::ensure_state(list, *resource as This, UNORDERED_ACCESS);
            }
            // A texture already in UNORDERED_ACCESS (for instance restored there
            // after `texture::alias`) does not change state here, yet a later
            // aliased SRV read in this list must copy its fresh texels.
            list.changed_something();
            false
        }
        _ => false,
    }
}

/// The pixel shaders whose draws get their slots listed
/// ([`State::slots_text`]): `VICTORY_LIST_SLOTS`, hash prefixes separated
/// by commas. None by default.
#[cfg(feature = "diagnostics")]
fn list_slots() -> &'static [String] {
    static LIST: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    LIST.get_or_init(|| {
        std::env::var("VICTORY_LIST_SLOTS")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect()
    })
}

/// A fingerprint of the 4 KiB of title memory at `at` (FNV-1a, 64 bits; of
/// 4 KiB of zeros it is always the same value, which `slots.py` knows), or
/// "unreadable".
#[cfg(feature = "diagnostics")]
fn print_4k(at: u64) -> String {
    let mut bytes = [0u8; 4096];
    if at == 0 || !crate::host::read_into(at as *const u8, &mut bytes) {
        return "unreadable".into();
    }
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for b in bytes {
        hash = (hash ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// The `bytes` of title memory at `at`: how many are mapped, and the
/// fingerprints of the first and the last 4 KiB (a texture's smallest
/// levels lie first, its largest last).
#[cfg(feature = "diagnostics")]
fn memory_state(at: u64, bytes: u64) -> String {
    let mapped = crate::texture::mapped_bytes(at as *const u8, bytes as usize);
    let last = at + bytes.saturating_sub(4096);
    format!("memory={at:#x} mapped={mapped}/{bytes} first4k={} last4k={}", print_4k(at), print_4k(last))
}

/// Title texture `this` for the frame listing: its size, whether it has a
/// host copy (not made here), its staging buffer's state, whether the host
/// copied into it, and its memory ([`memory_state`]).
#[cfg(feature = "diagnostics")]
fn texture_state(this: This) -> String {
    let Some((at, desc)) = crate::resource::texture_memory(this) else {
        return "not a texture".into();
    };
    // SAFETY: 56 bytes in the description's layout.
    let words = unsafe { std::ptr::from_ref(&desc).cast::<[u32; 14]>().read_unaligned() };
    let bytes = crate::resource::placed_bytes(&words).unwrap_or(0);
    let staged = match crate::texture::staged_state(this) {
        Some((uploaded, dirty)) => format!("staged=yes uploaded={uploaded} dirty={dirty}"),
        None => "staged=no".into(),
    };
    format!(
        "{}x{} f{} levels={} host_copy={} {staged} host_written={} title_fills={} {}",
        u64::from(words[4]) | u64::from(words[5]) << 32,
        words[6],
        words[8],
        words[7] >> 16,
        crate::resource::host_made(this).is_some(),
        crate::texture::host_wrote(this as usize),
        crate::resource::title_fills(this),
        memory_state(at as u64, bytes)
    )
}

/// A view of the title's heap for the frame listing: a texture with its
/// state ([`texture_state`]; a placed one that has no resource yet with
/// its memory alone), anything else in a few words.
#[cfg(feature = "diagnostics")]
fn view_state(view: Option<&View>) -> String {
    match view {
        None => "no view".into(),
        Some(View::Placed(false, r, d)) if r[0] != 1 => {
            let address = u64::from(d[10]) | u64::from(d[11]) << 32;
            let state = match crate::resource::texture_at_made(address, r) {
                Some(this) => texture_state(this),
                None => format!(
                    "{}x{} f{} levels={} resource=none {}",
                    u64::from(r[4]) | u64::from(r[5]) << 32,
                    r[6],
                    r[8],
                    r[7] >> 16,
                    memory_state(address, crate::resource::placed_bytes(r).unwrap_or(0))
                ),
            };
            // (Last, so that readers of the older lines still find
            // theirs: the level the view starts at, and how many it shows.)
            format!("placed texture view_format={} {state} view_levels={}+{}", d[0], d[4], d[5] as i32)
        }
        Some(View::Shader(r, d)) if crate::resource::texture_memory(*r as This).is_some() => {
            format!(
                "texture object {r:#x} view_format={} {} view_levels={}",
                d.as_ref().map_or(0, |d| d[0]),
                texture_state(*r as This),
                d.as_ref().map_or("all".to_owned(), |d| format!("{}+{}", d[4], d[5] as i32))
            )
        }
        Some(v) => format!("{v:?}").chars().take(80).collect(),
    }
}

/// A view in a few words (diagnostics builds).
#[cfg(feature = "diagnostics")]
fn describe(view: Option<&View>) -> String {
    let texture = |r: This| {
        crate::resource::host_made(r).map(|t| {
            // SAFETY: a live resource.
            let d = unsafe { t.GetDesc() };
            format!("{}x{} f{} flags {:#x} of {r:?}", d.Width, d.Height, d.Format.0, d.Flags.0)
        })
    };
    match view {
        None => "no view".into(),
        Some(v @ View::Shader(r, _)) => texture(*r as This)
            .unwrap_or_else(|| format!("buffer {:?}", crate::descriptor::host::buffer_range(v))),
        Some(v @ View::Unordered(r, ..)) => match texture(*r as This) {
            Some(t) => format!("uav texture {t}"),
            None => format!(
                "uav resource {r:#x} buffer {:?}",
                crate::descriptor::host::buffer_range(v)
            ),
        },
        Some(View::Placed(u, r, d)) => format!(
            "placed uav={u} dim {} {}x{} f{} layout {:#x} at {:#x}",
            r[0],
            u64::from(r[4]) | u64::from(r[5]) << 32,
            r[6],
            r[8],
            r[11],
            u64::from(d[10]) | u64::from(d[11]) << 32
        ),
        // The first four values, as a colour rectangle's constants are.
        Some(View::Constant(address, size))
            if *size >= 16 && crate::texture::committed(*address as *const u8, 16) =>
        {
            // SAFETY: 16 committed bytes of title memory.
            let v = unsafe { (*address as *const [f32; 4]).read_unaligned() };
            format!("Constant({address:#x}, {size}) {v:?}")
        }
        Some(v) => format!("{v:?}").chars().take(60).collect(),
    }
}

/// The console's own primitive topologies.
const TRIANGLE_FAN: u32 = 6;
const RECTANGLES: u32 = 17;
const LINE_LOOP: u32 = 18;
const QUADS: u32 = 19;
const QUAD_STRIP: u32 = 20;

/// Fixed-function state, straight onto the host list.
pub(crate) fn viewports(list: &HostList, viewports: &[D3D12_VIEWPORT]) {
    // SAFETY: an open list.
    unsafe { list.list.RSSetViewports(viewports) };
}

pub(crate) fn scissors(list: &HostList, rects: &[RECT]) {
    // SAFETY: an open list.
    unsafe { list.list.RSSetScissorRects(rects) };
}

pub(crate) fn blend_factor(list: &HostList, factor: Option<&[f32; 4]>) {
    // SAFETY: an open list.
    unsafe { list.list.OMSetBlendFactor(factor) };
}

pub(crate) fn stencil_ref(list: &HostList, reference: u32) {
    #[cfg(feature = "diagnostics")]
    crate::capture::op(std::ptr::from_ref(list) as usize, || format!("STENCIL REF {reference:#x}"));
    // SAFETY: an open list.
    unsafe { list.list.OMSetStencilRef(reference) };
}

pub(crate) fn depth_bounds(list: &HostList, min: f32, max: f32) {
    #[cfg(feature = "diagnostics")]
    crate::capture::op(std::ptr::from_ref(list) as usize, || {
        format!("DEPTH BOUNDS {min}..{max}")
    });
    if crate::host::host().is_some_and(|h| h.depth_bounds())
        && let Some(l1) = list.list1.as_ref()
    {
        // SAFETY: an open list on a device that supports depth bounds.
        unsafe { l1.OMSetDepthBounds(min, max) };
    }
}

/// Whether the per-frame bindless texture upload sweep runs asynchronously on
/// `victory-heap-tex` instead of inline in `heap_buffers` (`VICTORY_HEAP_TEX_ASIDE=1`
/// opt-in; off by default because concurrent `VirtualQuery`/`HostHeap` scans
/// contend with `victory-submit`'s `VirtualProtect`/`GetWriteWatch` on the
/// Windows kernel address-space lock).
#[cfg(windows)]
fn heap_tex_aside() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        crate::texture::ahead::on()
            && std::env::var_os("VICTORY_HEAP_TEX_ASIDE").is_some_and(|v| v == "1")
    })
}

/// Coordinates the background `victory-heap-tex` pass with synchronous
/// decoration-bake texture passes (`BAKE_WANTED` makes the worker yield
/// immediately before the next texture slot).
#[cfg(windows)]
static HEAP_TEX_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
#[cfg(windows)]
static BAKE_WANTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Rare due texture slots that cannot use the async COPY queue (tiled,
/// on-demand, or already-uploaded in-place modified textures) and need a
/// `HostList` on the next frame's `heap_buffers` pass.
#[derive(Default)]
struct HeapTexFallbacks {
    queued: std::collections::VecDeque<(usize, u32, u64)>,
    in_flight: std::collections::HashSet<(usize, u32)>,
}

impl HeapTexFallbacks {
    const MAX_QUEUED: usize = 512;

    fn push(&mut self, heap_addr: usize, slots: Vec<(u32, u64)>) {
        for (index, write) in slots {
            if self.queued.len() >= Self::MAX_QUEUED {
                break;
            }
            if self.in_flight.insert((heap_addr, index)) {
                self.queued.push_back((heap_addr, index, write));
            }
        }
    }

    fn take(&mut self, heap_addr: usize, limit: usize) -> Vec<(u32, u64)> {
        if self.queued.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut kept = std::collections::VecDeque::with_capacity(self.queued.len());
        while let Some((addr, index, write)) = self.queued.pop_front() {
            if addr == heap_addr && out.len() < limit {
                out.push((index, write));
            } else {
                kept.push_back((addr, index, write));
            }
        }
        self.queued = kept;
        out
    }

    fn finish(&mut self, heap_addr: usize, taken: &[(u32, u64)], unserved: &[(u32, u64)]) {
        for &(index, _) in taken {
            self.in_flight.remove(&(heap_addr, index));
        }
        for &(index, write) in unserved {
            if self.in_flight.insert((heap_addr, index)) {
                self.queued.push_back((heap_addr, index, write));
            }
        }
    }

    #[cfg(windows)]
    fn in_flight_for(&self, heap_addr: usize) -> std::collections::HashSet<u32> {
        self.in_flight
            .iter()
            .filter_map(|&(addr, index)| (addr == heap_addr).then_some(index))
            .collect()
    }
}

#[cfg(windows)]
static HEAP_TEX_FALLBACKS: std::sync::Mutex<Option<HeapTexFallbacks>> = std::sync::Mutex::new(None);

#[cfg(windows)]
fn push_heap_tex_fallbacks(heap_addr: usize, slots: Vec<(u32, u64)>) {
    if slots.is_empty() {
        return;
    }
    let mut guard = HEAP_TEX_FALLBACKS.lock().unwrap_or_else(|e| e.into_inner());
    guard.get_or_insert_with(HeapTexFallbacks::default).push(heap_addr, slots);
}

#[cfg(windows)]
fn take_heap_tex_fallbacks(heap_addr: usize, limit: usize) -> Vec<(u32, u64)> {
    let mut guard = HEAP_TEX_FALLBACKS.lock().unwrap_or_else(|e| e.into_inner());
    guard.as_mut().map_or_else(Vec::new, |fb| fb.take(heap_addr, limit))
}

#[cfg(windows)]
fn finish_heap_tex_fallbacks(heap_addr: usize, taken: &[(u32, u64)], unserved: &[(u32, u64)]) {
    let mut guard = HEAP_TEX_FALLBACKS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(fb) = guard.as_mut() {
        fb.finish(heap_addr, taken, unserved);
    }
}

#[cfg(windows)]
fn snapshot_heap_tex_in_flight(heap_addr: usize) -> std::collections::HashSet<u32> {
    let guard = HEAP_TEX_FALLBACKS.lock().unwrap_or_else(|e| e.into_inner());
    guard.as_ref().map_or_else(std::collections::HashSet::new, |fb| fb.in_flight_for(heap_addr))
}

#[cfg(windows)]
static HEAP_TEX_WORK: (std::sync::Mutex<Option<(usize, u64)>>, std::sync::Condvar) =
    (std::sync::Mutex::new(None), std::sync::Condvar::new());
#[cfg(windows)]
static HEAP_TEX_STARTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();

#[cfg(windows)]
fn wake_heap_tex_worker(heap_addr: usize, gpu: u64) -> bool {
    let started = *HEAP_TEX_STARTED.get_or_init(|| {
        match std::thread::Builder::new().name("victory-heap-tex".into()).spawn(heap_tex_worker_loop) {
            Ok(_) => {
                tracing::info!("bindless heap texture pass runs asynchronously (VICTORY_HEAP_TEX_ASIDE=1)");
                true
            }
            Err(e) => {
                tracing::warn!(error = %e, "could not start victory-heap-tex worker; falling back to inline pass");
                false
            }
        }
    });
    if !started {
        return false;
    }
    let mut pending = HEAP_TEX_WORK.0.lock().unwrap_or_else(|e| e.into_inner());
    *pending = Some((heap_addr, gpu));
    HEAP_TEX_WORK.1.notify_one();
    true
}

#[cfg(windows)]
fn heap_tex_worker_loop() {
    loop {
        let (heap_addr, gpu) = {
            let mut pending = HEAP_TEX_WORK.0.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(work) = pending.take() {
                    break work;
                }
                pending = HEAP_TEX_WORK.1.wait(pending).unwrap_or_else(|e| e.into_inner());
            }
        };
        // Process up to 4 short chunks (<= 4 ms each = up to 16 ms per wake),
        // releasing `SHADER_HEAPS.read()` and `HEAP_TEX_LOCK` between chunks so
        // decoration bakes or rare heap creations never block.
        for _ in 0..4 {
            if BAKE_WANTED.load(Ordering::Acquire) || crate::texture::ahead::is_full() {
                break;
            }
            let _guard = HEAP_TEX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            if BAKE_WANTED.load(Ordering::Acquire) {
                break;
            }
            let mut fallbacks = Vec::new();
            let served = crate::descriptor::with_heap(heap_addr, |heap| {
                heap.host()
                    .filter(|h| h.strides_gpu() == Some(gpu))
                    .map(|host| {
                        let skip = snapshot_heap_tex_in_flight(heap_addr);
                        State::heap_textures_run(None, heap, host, None, None, Some((&skip, &mut fallbacks)))
                    })
            })
            .flatten()
            .unwrap_or(true);
            drop(_guard);
            push_heap_tex_fallbacks(heap_addr, fallbacks);
            if served || crate::texture::ahead::is_full() || crate::residency::upload_refused() {
                break;
            }
        }
    }
}

/// The frame [`PASS_FRAME_NANOS`] counts for, and the nanoseconds its runs
/// of the pass over textures picked by index took ([`texspk_pass_ms`]).
static PASS_FRAME: AtomicU64 = AtomicU64::new(u64::MAX);
static PASS_FRAME_NANOS: AtomicU64 = AtomicU64::new(0);

/// The milliseconds a frame's runs of the pass over textures picked by index
/// take together at most (`VICTORY_TEXSPK_PASS_MS=<n>`, 1 to 1000; unset or
/// 0: each run within `VICTORY_TEXTURE_STAGE_MS` alone, as before).
fn texspk_pass_ms() -> Option<u64> {
    static MS: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *MS.get_or_init(|| {
        std::env::var("VICTORY_TEXSPK_PASS_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&ms| ms > 0)
            .map(|ms| ms.min(1000))
    })
}

/// A run's time within the frame's cap of `cap_ms` milliseconds when the
/// frame's runs took `spent_ns` nanoseconds already: no more than `span`.
fn pass_span_left(span: std::time::Duration, cap_ms: u64, spent_ns: u64) -> std::time::Duration {
    let cap = std::time::Duration::from_millis(cap_ms);
    span.min(cap.saturating_sub(std::time::Duration::from_nanos(spent_ns)))
}

/// Effective per-frame texture pass cap in milliseconds from the configured
/// `VICTORY_TEXSPK_PASS_MS` baseline.
///
/// Cards with > 12 GiB VRAM and free room get twice the baseline cap (capped
/// at 1000 ms) so larger staging budgets can drain, and an active catch-up
/// burst (`on_time >= 1024`, `room`, not pressured) triples the baseline cap
/// instead of being clamped back down to the calm-frame cap. Cards at
/// `<= 12 GiB`, full cards (`!room`), or pressured host RAM keep the baseline
/// cap.
fn texspk_cap_ms(
    base_cap_ms: u64,
    vram_budget: Option<u64>,
    room: bool,
    pressured: bool,
    catchup_active: bool,
) -> u64 {
    const GIB: u64 = 1 << 30;
    if !room || pressured {
        return base_cap_ms;
    }
    let scaled = if catchup_active {
        base_cap_ms.saturating_mul(3)
    } else if vram_budget.is_some_and(|b| b > 12 * GIB) {
        base_cap_ms.saturating_mul(2)
    } else {
        base_cap_ms
    };
    scaled.min(1000)
}

/// Per-frame texture staging byte budget scaled from the adapter's local VRAM
/// budget (`None` keeps the 192 MiB 12 GiB baseline).
fn staging_budget_per_frame(vram_budget: Option<u64>) -> u64 {
    const GIB: u64 = 1 << 30;
    const MIB: u64 = 1 << 20;
    match vram_budget {
        Some(budget) if budget <= 6 * GIB => 96 * MIB,
        Some(budget) if budget >= 20 * GIB => 384 * MIB,
        Some(budget) if budget > 12 * GIB => 256 * MIB,
        _ => 192 * MIB,
    }
}

#[cfg(test)]
mod tests {
    use super::{HeapTexFallbacks, next_texture_recheck, pass_span_left, staging_budget_per_frame, texspk_cap_ms};
    use std::time::Duration;

    #[test]
    fn heap_tex_fallbacks_dedup_partition_and_requeue() {
        let mut fb = HeapTexFallbacks::default();
        fb.push(0x100, vec![(1, 10), (2, 20), (1, 11)]);
        fb.push(0x200, vec![(1, 99)]);
        let taken = fb.take(0x100, 1);
        assert_eq!(taken, vec![(1, 10)]);
        // Slot 1 is still in_flight until finish(), so re-pushing it is ignored.
        fb.push(0x100, vec![(1, 12), (3, 30)]);
        assert_eq!(fb.take(0x100, 10), vec![(2, 20), (3, 30)]);
        // Finish slot 1 as unserved -> requeued; finish slot 2/3 as served -> cleared.
        fb.finish(0x100, &[(1, 10), (2, 20), (3, 30)], &[(1, 10)]);
        assert_eq!(fb.take(0x100, 10), vec![(1, 10)]);
        // Other heap's slots remain untouched.
        assert_eq!(fb.take(0x200, 10), vec![(1, 99)]);
    }

    #[test]
    fn a_frames_pass_runs_share_the_texspk_cap() {
        let ms = Duration::from_millis;
        assert_eq!(pass_span_left(ms(16), 8, 0), ms(8));
        assert_eq!(pass_span_left(ms(4), 8, 0), ms(4));
        assert_eq!(pass_span_left(ms(16), 8, 5_000_000), ms(3));
        assert_eq!(pass_span_left(ms(16), 8, 9_000_000), Duration::ZERO);
    }

    #[test]
    fn texspk_cap_scales_with_vram_and_catchup() {
        const GIB: u64 = 1 << 30;
        assert_eq!(texspk_cap_ms(8, Some(12 * GIB), true, false, false), 8);
        assert_eq!(texspk_cap_ms(8, Some(12 * GIB), true, false, true), 24);
        assert_eq!(texspk_cap_ms(8, Some(16 * GIB), true, false, false), 16);
        assert_eq!(texspk_cap_ms(8, Some(16 * GIB), true, false, true), 24);
        assert_eq!(texspk_cap_ms(8, Some(16 * GIB), false, false, true), 8);
        assert_eq!(texspk_cap_ms(8, Some(16 * GIB), true, true, true), 8);
        assert_eq!(texspk_cap_ms(600, Some(16 * GIB), true, false, true), 1000);
    }

    #[test]
    fn only_previously_changed_textures_keep_the_final_recheck_interval() {
        for changed in [false, true] {
            assert_eq!(next_texture_recheck(0, changed), Some((1, 12)));
            assert_eq!(next_texture_recheck(1, changed), Some((2, 40)));
            assert_eq!(next_texture_recheck(2, changed), Some((3, 120)));
            assert_eq!(next_texture_recheck(3, changed), Some((4, 400)));
        }
        assert_eq!(next_texture_recheck(4, false), None);
        let (looks, wait) = next_texture_recheck(4, true).unwrap();
        assert_eq!((looks, wait), (4, 400));
        assert_eq!(next_texture_recheck(looks, true), Some((4, 400)));
    }

    #[test]
    fn staging_budget_scales_with_vram_budget() {
        const GIB: u64 = 1 << 30;
        const MIB: u64 = 1 << 20;
        assert_eq!(staging_budget_per_frame(None), 192 * MIB);
        assert_eq!(staging_budget_per_frame(Some(4 * GIB)), 96 * MIB);
        assert_eq!(staging_budget_per_frame(Some(6 * GIB)), 96 * MIB);
        assert_eq!(staging_budget_per_frame(Some(8 * GIB)), 192 * MIB);
        assert_eq!(staging_budget_per_frame(Some(12 * GIB)), 192 * MIB);
        assert_eq!(staging_budget_per_frame(Some(13 * GIB)), 256 * MIB);
        assert_eq!(staging_budget_per_frame(Some(14 * GIB)), 256 * MIB);
        assert_eq!(staging_budget_per_frame(Some(16 * GIB)), 256 * MIB);
        assert_eq!(staging_budget_per_frame(Some(20 * GIB)), 384 * MIB);
        assert_eq!(staging_budget_per_frame(Some(24 * GIB)), 384 * MIB);
        assert_eq!(staging_budget_per_frame(Some(32 * GIB)), 384 * MIB);
    }
}

#[cfg(test)]
mod recycle_clear_tests {
    use super::*;

    /// Every field of `s` equals the same field of a fresh [`State::default`].
    /// `State` is neither `Debug` nor `PartialEq` (it holds COM resources and
    /// `RootConstSlot`), so the comparison is field by field.
    fn assert_default(s: &State) {
        let d = State::default();
        assert_eq!(s.pipeline, d.pipeline);
        assert_eq!(s.heaps, d.heaps);
        assert!(s.graphics.is_empty());
        assert!(s.compute.is_empty());
        assert_eq!(s.vertex, d.vertex);
        assert_eq!(s.index, d.index);
        assert!(s.targets.is_empty());
        assert_eq!(s.depth, d.depth);
        assert_eq!(s.depth_state, d.depth_state);
        assert_eq!(s.topology, d.topology);
        assert_eq!(s.topology_set, d.topology_set);
        assert!(s.target_handles.is_empty());
        assert_eq!(s.depth_handle, d.depth_handle);
        assert_eq!(s.targets_set, d.targets_set);
        assert!(s.host_targets.is_none());
        assert!(s.viewports.is_empty());
        assert!(s.scissors.is_empty());
        assert_eq!(s.hud_radar_group, d.hud_radar_group);
        assert!(s.hud_scissors.is_empty());
        assert_eq!(s.blend, d.blend);
        assert_eq!(s.stencil, d.stencil);
        assert_eq!(s.depth_bounds, d.depth_bounds);
        assert!(s.window.is_none());
        assert!(s.batch.is_none());
        assert_eq!(s.quiet, d.quiet);
        assert_eq!(s.graphics_stored, d.graphics_stored);
        #[cfg(feature = "diagnostics")]
        assert!(s.user.is_empty());
        assert!(s.ambient_tables.is_empty());
        assert_eq!(s.host_pipeline, d.host_pipeline);
        assert_eq!(s.bound_psos, d.bound_psos);
        assert_eq!(s.bound_pso_next, d.bound_pso_next);
        assert_eq!(s.host_roots, d.host_roots);
        assert_eq!(s.host_heaps, d.host_heaps);
        assert_eq!(s.host_heaps_set, d.host_heaps_set);
        assert_eq!(s.host_vb_mask, d.host_vb_mask);
        assert_eq!(s.host_vb_epoch, d.host_vb_epoch);
        assert_eq!(s.host_ib_epoch, d.host_ib_epoch);
        assert_eq!(s.host_targets_ready_epoch, d.host_targets_ready_epoch);
        assert_eq!(s.host_depth_ready_state, d.host_depth_ready_state);
        assert_eq!(s.host_root_kind, d.host_root_kind);
        assert_eq!(s.host_root_gpu, d.host_root_gpu);
        for (a, b) in s.host_root_consts.iter().zip(d.host_root_consts.iter()) {
            for (x, y) in a.iter().zip(b.iter()) {
                assert_eq!(x.param, y.param);
                assert_eq!(x.len, y.len);
                assert_eq!(x.values, y.values);
            }
        }
        assert!(s.root_views.is_empty());
        assert_eq!(s.root_view_epoch, d.root_view_epoch);
        assert!(s.root_tails.is_empty());
        assert!(s.fresh_tables.is_empty());
        assert!(s.fresh_by_content.is_empty());
        assert!(s.dynamic.is_empty());
        assert!(s.slab.is_none());
        assert_eq!(s.slab_next, d.slab_next);
        assert_eq!(s.host_meta_key, d.host_meta_key);
        assert_eq!(s.host_strides_gpu, d.host_strides_gpu);
        assert_eq!(s.host_table_strides_gpu, d.host_table_strides_gpu);
        assert_eq!(s.host_addresses_gpu, d.host_addresses_gpu);
        assert!(s.shared.is_empty());
        assert!(s.root_srv_slots.is_empty());
        assert!(s.root_uav_slots.is_empty());
        assert_eq!(s.tables_gone, d.tables_gone);
        assert_eq!(s.recording, d.recording);
        assert_eq!(s.rebinds, d.rebinds);
    }

    /// Fill every field that can be set without a GPU with a non-default
    /// value. `dynamic` names heap 0, which is never a registered heap, so
    /// giving its slots back ([`State::tables_done`]) is a no-op. `tables_gone`
    /// stays false so that path does not warn about a list running twice.
    fn populate(s: &mut State) {
        s.pipeline = 0x1234;
        s.heaps = [0x11, 0x22];
        s.graphics.push(Root::Table(0x99));
        s.graphics.push(Root::Constants(vec![1, 2, 3]));
        s.compute.push(Root::View(0x88));
        s.vertex[0] = VertexView { address: 1, size: 2, stride: 3 };
        s.index = IndexView { address: 4, size: 5, format: 6 };
        s.targets.push(7);
        s.depth = 8;
        s.depth_state = 9;
        s.topology = 10;
        s.topology_set = true;
        s.target_handles.push(11);
        s.depth_handle = 12;
        s.targets_set = true;
        s.host_targets = Some(([TargetKey::default(); 8], 3, Some(TargetKey::default())));
        s.viewports.push(D3D12_VIEWPORT::default());
        s.scissors.push(RECT::default());
        s.hud_radar_group = 2;
        s.hud_scissors.push(RECT::default());
        s.blend = Some([1.0, 2.0, 3.0, 4.0]);
        s.stencil = Some(5);
        s.depth_bounds = Some([1.0, 2.0]);
        s.quiet = true;
        s.graphics_stored = true;
        #[cfg(feature = "diagnostics")]
        s.user.push(42);
        s.ambient_tables.push((1, 2));
        s.host_pipeline = 13;
        s.bound_psos = [0x55; 16];
        s.bound_pso_next = 2;
        s.host_roots = [16, 17];
        s.host_heaps = [18, 19];
        s.host_heaps_set = true;
        s.host_vb_mask = 20;
        s.host_vb_epoch = 21;
        s.host_ib_epoch = 22;
        s.host_targets_ready_epoch = 23;
        s.host_depth_ready_state = 24;
        s.host_root_kind = [[1; 32]; 2];
        s.host_root_gpu = [[2; 32]; 2];
        s.host_root_consts[0][0].param = 1;
        s.host_root_consts[0][0].len = 1;
        s.host_root_consts[0][0].values[0] = 2;
        s.root_views.insert(1, 2);
        s.root_view_epoch = 25;
        s.root_tails.insert(3, (4, 5));
        s.fresh_tables.insert((1, 2, 3), FreshTable { first: 1, epoch: 2, ready: ReadySet::default() });
        s.fresh_by_content.insert((4, 5, 6), (7, 8));
        s.dynamic.push((0, 1, 2));
        s.slab = Some((0, 1, 2, 0));
        s.slab_next = 64;
        s.host_meta_key = (26, 27, 28);
        s.host_strides_gpu = 29;
        s.host_table_strides_gpu = 30;
        s.host_addresses_gpu = 31;
        s.root_srv_slots.insert((1, 2), (3, None));
        s.root_uav_slots.insert((4, 5), (6, None));
        s.recording = 32;
        s.rebinds = [33, 34];
    }

    /// After `recycle_clear` every field is as a fresh `State::default`, and
    /// the capacity of every vector and map is kept (not thrown away as
    /// `*self = State::default()` would).
    #[test]
    fn recycle_clear_matches_default_and_keeps_capacity() {
        let mut s = State::default();
        populate(&mut s);
        // Grow the containers past their first allocation so the capacity is
        // something a reset would lose.
        for i in 0..64u64 {
            s.graphics.push(Root::Table(i));
            s.compute.push(Root::View(i));
            s.targets.push(i as usize);
            s.target_handles.push(i);
            s.viewports.push(D3D12_VIEWPORT::default());
            s.scissors.push(RECT::default());
            s.hud_scissors.push(RECT::default());
            s.ambient_tables.push((i as u8, i as u32));
            s.root_views.insert(i, i);
            s.root_tails.insert(i as usize, (i, i));
            s.fresh_by_content.insert((i as usize, 1, i), (i as u32, i));
            s.root_srv_slots.insert((i as usize, i), (i as u32, None));
            s.root_uav_slots.insert((i as usize, i), (i as u32, None));
        }
        let cap = [
            s.graphics.capacity(),
            s.compute.capacity(),
            s.targets.capacity(),
            s.target_handles.capacity(),
            s.viewports.capacity(),
            s.scissors.capacity(),
            s.hud_scissors.capacity(),
            s.ambient_tables.capacity(),
            s.root_views.capacity(),
            s.root_tails.capacity(),
            s.fresh_by_content.capacity(),
            s.root_srv_slots.capacity(),
            s.root_uav_slots.capacity(),
        ];
        assert!(cap[0] > 0 && cap[8] > 0, "containers grew");
        s.recycle_clear();
        assert_default(&s);
        assert_eq!(
            [
                s.graphics.capacity(),
                s.compute.capacity(),
                s.targets.capacity(),
                s.target_handles.capacity(),
                s.viewports.capacity(),
                s.scissors.capacity(),
                s.hud_scissors.capacity(),
                s.ambient_tables.capacity(),
                s.root_views.capacity(),
                s.root_tails.capacity(),
                s.fresh_by_content.capacity(),
                s.root_srv_slots.capacity(),
                s.root_uav_slots.capacity(),
            ],
            cap,
            "capacity kept"
        );
        // A second clear of the now-default state changes nothing.
        s.recycle_clear();
        assert_default(&s);
    }

    /// The descriptor-slot bookkeeping a recycled state starts the next
    /// recording with is exactly a fresh state's: `dynamic`, `slab`,
    /// `slab_next`, the fresh-table maps, the root slot maps, `recording` and
    /// `tables_gone`. With those equal, the private-slab and dynamic-slot
    /// allocation path (`take_private_slots`, `tables`) hands out the same
    /// slots it would for a new state — pooling changes no behaviour. Here
    /// `tables_gone` is true with no slots held, so `tables_done` returns
    /// early and `recycle_clear` itself must clear the maps and the slab.
    #[test]
    fn recycle_clear_resets_descriptor_slots_to_default() {
        let mut s = State::default();
        s.fresh_tables.insert((1, 2, 3), FreshTable { first: 1, epoch: 2, ready: ReadySet::default() });
        s.fresh_by_content.insert((4, 5, 6), (7, 8));
        s.root_tails.insert(3, (4, 5));
        s.root_views.insert(1, 2);
        s.root_srv_slots.insert((1, 2), (3, None));
        s.root_uav_slots.insert((4, 5), (6, None));
        s.slab = Some((0, 1, 2, 0));
        s.slab_next = 128;
        s.recording = 99;
        s.tables_gone = true;
        s.recycle_clear();
        let d = State::default();
        assert!(s.dynamic.is_empty() && d.dynamic.is_empty());
        assert!(s.shared.is_empty());
        assert!(s.slab.is_none());
        assert_eq!(s.slab_next, d.slab_next);
        assert!(s.fresh_tables.is_empty());
        assert!(s.fresh_by_content.is_empty());
        assert!(s.root_tails.is_empty());
        assert!(s.root_views.is_empty());
        assert!(s.root_srv_slots.is_empty());
        assert!(s.root_uav_slots.is_empty());
        assert_eq!(s.recording, d.recording);
        assert_eq!(s.tables_gone, d.tables_gone);
        assert!(!s.tables_gone);
    }
}

#[cfg(test)]
mod record_hash_tests {
    use super::{Few, RecordHash};

    #[test]
    fn a_few_things_are_kept_in_order_however_many() {
        for n in 0..10u32 {
            let mut few: Few<u32, 4> = Few::default();
            (0..n).for_each(|i| few.push(n - i));
            assert_eq!(few.to_vec(), (0..n).map(|i| n - i).collect::<Vec<_>>());
            few.sort_unstable();
            assert_eq!(few.to_vec(), (1..=n).collect::<Vec<_>>());
        }
    }

    #[test]
    fn records_that_differ_hash_apart() {
        let of = |records: &[[u32; 3]]| {
            let mut h = RecordHash::default();
            records.iter().for_each(|r| h.add(*r));
            h.0
        };
        let mut seen = std::collections::HashSet::new();
        // One record, one word or two of it different; runs of zeros; order.
        for a in 0..64u32 {
            for b in 0..64u32 {
                for c in [0, 1, 0x8000_0000, u32::MAX] {
                    assert!(seen.insert(of(&[[a, b, c]])));
                    assert!(seen.insert(of(&[[1, 2, 3], [a, b, c]])));
                    assert!(seen.insert(of(&[[a, b, c], [1, 2, 3], [0, 0, 0]])));
                }
            }
        }
        assert!(seen.insert(of(&[])));
        // (One record of zeros is among the above.)
        let zeros: Vec<u64> = (2..100).map(|n| of(&vec![[0; 3]; n])).collect();
        assert!(zeros.iter().all(|h| seen.insert(*h)));
    }
}

#[cfg(test)]
mod shared_table_tests {
    use super::*;
    use windows::core::s;

    fn cbv(slot: u8, descriptor: u32) -> UsedResource {
        UsedResource {
            kind: ResourceType::Cbv, root: RootType::Table,
            table_offset_dwords: descriptor * 8, lower_bound: descriptor,
            stride: 8, dwords: 4, user_data: 0, slot,
        }
    }

    /// Different stage extents formerly exhausted a heap with 130 slots
    /// left (6 + 128). Both now read the original slots from one snapshot,
    /// including constants written between recording and submission.
    #[test]
    fn stages_share_a_snapshot_under_descriptor_pressure() {
        let host = crate::host::host().expect("D3D12 device required for this regression");
        let mut title: This = std::ptr::null_mut();
        let desc = [0u32, 128, 1, 0, 0, 0, 0, 0];
        let iid = crate::object::guid(0x8efb471d, 0x616c, 0x4f49, [0x90, 0xf7, 0x12, 0x7b, 0xb7, 0x63, 0xfa, 0x51]);
        assert_eq!(crate::descriptor::create_heap(std::ptr::null_mut(), desc.as_ptr().cast(), &iid, &mut title), 0);
        struct Title(This);
        impl Drop for Title { fn drop(&mut self) { crate::object::release(self.0); } }
        let _title = Title(title);
        let heap = crate::descriptor::heap(title);
        let h = heap.host().unwrap();
        let reserved = h.dynamic_capacity() - 130;
        let first = h.dynamic(reserved).unwrap();
        struct Reservation<'a>(&'a crate::descriptor::host::HostHeap, u32, u32);
        impl Drop for Reservation<'_> { fn drop(&mut self) { self.0.release(self.1, self.2); } }
        let _reservation = Reservation(h, first, reserved);
        #[repr(C, align(256))]
        struct Constants([u32; 64]);
        let mut a = Box::new(Constants([0; 64]));
        let mut b = Box::new(Constants([0; 64]));
        for (slot, data) in [(5, &a.0), (127, &b.0)] {
            let address = data.as_ptr() as u64;
            crate::descriptor::create_cbv(std::ptr::null_mut(), &[address as u32, (address >> 32) as u32, 256, 0], heap.start + slot * 32);
        }
        let vs = TablePlan::new(&[cbv(0, 5)], &[]);
        let ps = TablePlan::new(&[cbv(0, 127)], &[]);
        let mut state = State::default();
        state.heaps = [title as usize, 0];
        state.graphics = vec![Root::Table(heap.start)];
        // Establish the old separate-allocation failure without dispatching it.
        {
            let list = host.new_list().unwrap();
            let mut separate = State::default();
            separate.heaps = state.heaps;
            separate.graphics = state.graphics.clone();
            assert_ne!(separate.tables(&list, &vs, false)[0].1, u32::MAX);
            assert_eq!(separate.tables(&list, &ps, false)[0].1, u32::MAX);
        }
        let extents = state.table_extents([&vs, &ps], false);
        assert_eq!(&*extents, &[(0, 128)]);
        // A stage bound directly into title slots needs no snapshot and
        // must not enlarge another stage's allocation.
        let mut direct = cbv(0, 127);
        direct.kind = ResourceType::Srv;
        let direct = TablePlan::new(&[direct], &[]);
        assert_eq!(&*state.table_extents([&vs, &direct], false), &[(0, 6)]);
        let invalid = TablePlan::new(&[cbv(0, 128)], &[]);
        assert_eq!(&*state.table_extents([&vs, &invalid], false), &[(0, 6)]);
        // Dynamic descriptor offsets use the currently bound constants.
        state.graphics.push(Root::Constants(vec![127]));
        let indexed = TablePlan::new(&[cbv(0, 5)], &[RootIndexedView {
            table_slot: 0, constant_slot: 1, constant_dword: 0, byte_offset: 0, shift: 5,
        }]);
        assert_eq!(&*state.table_extents([&vs, &indexed], false), &[(0, 128)]);
        state.graphics[1] = Root::Constants(vec![128]);
        assert_eq!(&*state.table_extents([&vs, &indexed], false), &[(0, 6)]);
        let list = host.new_list().unwrap();
        let v = state.tables_with_extents(&list, &vs, false, &extents);
        let p = state.tables_with_extents(&list, &ps, false, &extents);
        assert_eq!(&*v, &*p);
        assert_ne!(v[0].1, u32::MAX);
        assert_eq!(state.dynamic.len(), 1);
        assert_eq!(state.dynamic[0].2, 128);

        const SOURCE: &str = r#"
#define RS "DescriptorTable(CBV(b0, numDescriptors=128)), UAV(u0)"
cbuffer A : register(b5) { uint a; };
cbuffer B : register(b127) { uint b; };
RWByteAddressBuffer output : register(u0);
[RootSignature(RS)] [numthreads(1,1,1)]
void main() { output.Store(0, a); output.Store(4, b); }
"#;
        let code = crate::host::compile(SOURCE, s!("main"), s!("cs_5_1")).unwrap();
        // SAFETY: compiled code and resources live until GPU completion.
        let (root, pso): (ID3D12RootSignature, ID3D12PipelineState) = unsafe {
            let root = host.device.CreateRootSignature(0, &code).unwrap();
            let pso = host.device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
                ..Default::default()
            }).unwrap();
            (root, pso)
        };
        let output = host.uav_buffer(256).unwrap();
        let readback = host.read_back_buffer(256).unwrap();
        // SAFETY: open list, valid root arguments and resources.
        unsafe {
            list.list.SetDescriptorHeaps(&[Some(h.heap.clone())]);
            list.list.SetComputeRootSignature(&root);
            list.list.SetPipelineState(&pso);
            list.list.SetComputeRootDescriptorTable(0, h.gpu_handle(v[0].1 / 32));
            list.list.SetComputeRootUnorderedAccessView(1, output.GetGPUVirtualAddress());
            list.list.ResourceBarrier(&[crate::host::transition(&output, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);
            list.list.Dispatch(1, 1, 1);
            list.list.ResourceBarrier(&[crate::host::transition(&output, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            list.list.CopyBufferRegion(&readback, 0, &output, 0, 8);
            list.list.Close().unwrap();
        }
        a.0[0] = 0x12345678;
        b.0[0] = 0xabcdef01;
        host.execute_sync_internal(&list);
        let mut mapped = std::ptr::null_mut();
        // SAFETY: completed readback, reading its first two dwords.
        unsafe {
            readback.Map(0, Some(&D3D12_RANGE { Begin: 0, End: 8 }), Some(&mut mapped)).unwrap();
            assert_eq!(std::slice::from_raw_parts(mapped.cast::<u32>(), 2), &[a.0[0], b.0[0]]);
            readback.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));
            assert!(host.device.GetDeviceRemovedReason().is_ok());
        }
        state.tables_done();
    }

    #[test]
    fn root_const_cache_skips_unchanged_and_invalidates() {
        let mut state = State::default();
        assert!(!state.root_consts_unchanged(false, 0, &[1, 2, 3]));
        assert!(state.root_consts_unchanged(false, 0, &[1, 2, 3]));
        // Different compute/graphics side is tracked independently.
        assert!(!state.root_consts_unchanged(true, 0, &[1, 2, 3]));
        assert!(state.root_consts_unchanged(true, 0, &[1, 2, 3]));
        // Changed value triggers rebind and caches new value.
        assert!(!state.root_consts_unchanged(false, 0, &[1, 2, 4]));
        assert!(state.root_consts_unchanged(false, 0, &[1, 2, 4]));
        // Single-param invalidation only clears that param on that side.
        state.invalidate_root_consts(true, 0);
        assert!(!state.root_consts_unchanged(true, 0, &[1, 2, 3]));
        assert!(state.root_consts_unchanged(false, 0, &[1, 2, 4]));
        // Full bind-point clear invalidates all params on that side only.
        state.clear_root_bindings(false);
        assert!(!state.root_consts_unchanged(false, 0, &[1, 2, 4]));
        assert!(state.root_consts_unchanged(true, 0, &[1, 2, 3]));
    }

    #[test]
    fn shared_tables_share_park_unpark_and_find_same() {
        let mut s = SharedTables::default();
        let heap = 0x1000usize;
        let id = 7u64;
        let key1 = (heap, (0x2000u64, 16u32, 0xAAAAu64));
        s.added(1, key1, id, 100, 16);
        assert_eq!(s.found(1, key1, id), Some(100));
        // Still 2 users: first drop does not release or park.
        assert_eq!(s.dropped(heap, id, 100, true), None);
        assert_eq!(s.parked.load(Ordering::Relaxed), 0);
        // Second drop parks it when `park == true`.
        assert_eq!(s.dropped(heap, id, 100, true), None);
        assert_eq!(s.parked.load(Ordering::Relaxed), 1);
        // Shared-read lookup unparks atomically and increments users.
        assert_eq!(s.used_shared(heap, id, 100), Some((100, true)));
        assert_eq!(s.parked.load(Ordering::Relaxed), 0);
        // Second concurrent shared-read lookup sees it already unparked.
        assert_eq!(s.used_shared(heap, id, 100), Some((100, false)));
        assert_eq!(s.parked.load(Ordering::Relaxed), 0);
        // Drop both users back down to parked, then unpark via `found_same`.
        assert_eq!(s.dropped(heap, id, 100, true), None);
        assert_eq!(s.dropped(heap, id, 100, true), None);
        assert_eq!(s.parked.load(Ordering::Relaxed), 1);
        assert_eq!(s.found_same(1, heap, id, 16, 0xAAAA), Some(100));
        assert_eq!(s.parked.load(Ordering::Relaxed), 0);
        // Re-park, then advancing to frame 2 queues it in `gone`.
        assert_eq!(s.dropped(heap, id, 100, true), None);
        assert_eq!(s.parked.load(Ordering::Relaxed), 1);
        assert_eq!(s.found(2, key1, id), None);
        assert_eq!(s.parked.load(Ordering::Relaxed), 0);
        assert_eq!(s.gone, vec![(heap, id, 100, 16)]);
    }

    #[test]
    fn table_plan_needs_extents_detects_shared_slot_span_conflicts() {
        let a = TablePlan::new(&[cbv(0, 5)], &[]);
        let b_disjoint = TablePlan::new(&[cbv(1, 10)], &[]);
        let b_same_span = TablePlan::new(&[cbv(0, 5)], &[]);
        let b_diff_span = TablePlan::new(&[cbv(0, 12)], &[]);
        let b_indexed = TablePlan::new(
            &[cbv(0, 5)],
            &[RootIndexedView {
                table_slot: 0,
                constant_slot: 1,
                constant_dword: 0,
                byte_offset: 0,
                shift: 5,
            }],
        );
        assert!(!TablePlan::needs_extents([&a]));
        assert!(!TablePlan::needs_extents([&a, &b_disjoint]));
        assert!(!TablePlan::needs_extents([&a, &b_same_span]));
        assert!(TablePlan::needs_extents([&a, &b_diff_span]));
        assert!(TablePlan::needs_extents([&a, &b_indexed]));
    }

    #[test]
    fn fresh_table_ready_set_promotes_past_16_and_clears_on_epoch() {
        let mut ft = FreshTable {
            first: 42,
            epoch: 0,
            ready: ReadySet::default(),
        };
        for i in 0..64usize {
            let r = ReadyReader {
                plan: 0x1000 + i * 16,
                tested_depth: 0,
                direct_len: i as u32,
                stores: i % 3 == 0,
                depth: false,
            };
            ft.note_ready(10, r, i % 2 == 0);
        }
        assert!(matches!(ft.ready, ReadySet::Many(_)));
        for i in 0..64usize {
            let r = ReadyReader {
                plan: 0x1000 + i * 16,
                tested_depth: 0,
                direct_len: i as u32,
                stores: i % 3 == 0,
                depth: false,
            };
            assert_eq!(ft.find_ready(10, &r), Some(i % 2 == 0));
            assert_eq!(ft.find_ready(11, &r), None);
        }
        let fresh_r = ReadyReader {
            plan: 0x9999,
            tested_depth: 0,
            direct_len: 1,
            stores: false,
            depth: false,
        };
        assert_eq!(ft.find_ready(10, &fresh_r), None);
        ft.note_ready(11, fresh_r, true);
        assert_eq!(ft.find_ready(11, &fresh_r), Some(true));
        let old_r = ReadyReader {
            plan: 0x1000,
            tested_depth: 0,
            direct_len: 0,
            stores: true,
            depth: false,
        };
        assert_eq!(ft.find_ready(11, &old_r), None);
    }

    #[test]
    fn private_slab_allocates_trims_and_releases_without_leaks() {
        let Some(_host) = crate::host::host() else { return };
        let mut title: This = std::ptr::null_mut();
        let desc = [0u32, 128, 1, 0, 0, 0, 0, 0];
        let iid = crate::object::guid(
            0x8efb471d,
            0x616c,
            0x4f49,
            [0x90, 0xf7, 0x12, 0x7b, 0xb7, 0x63, 0xfa, 0x51],
        );
        assert_eq!(
            crate::descriptor::create_heap(std::ptr::null_mut(), desc.as_ptr().cast(), &iid, &mut title),
            0
        );
        struct Title(This);
        impl Drop for Title {
            fn drop(&mut self) {
                crate::object::release(self.0);
            }
        }
        let _title = Title(title);
        let heap = crate::descriptor::heap(title);
        let h = heap.host().unwrap();
        let heap_ptr = std::ptr::from_ref(heap) as usize;
        let free_before = h.dynamic_free();

        let mut state = State::default();
        let a = state.take_private_slots(heap_ptr, h, 1).unwrap();
        let b = state.take_private_slots(heap_ptr, h, 1).unwrap();
        let c = state.take_private_slots(heap_ptr, h, 8).unwrap();
        let d = state.take_private_slots(heap_ptr, h, 4).unwrap();
        // Contiguous bump allocation out of one 64-slot slab.
        assert_eq!(b, a + 1);
        assert_eq!(c, b + 1);
        assert_eq!(d, c + 8);
        assert_eq!(state.dynamic.len(), 1);
        assert_eq!(state.dynamic[0].2, 64);

        // Trimming at list close immediately returns the 50 unused tail slots.
        state.trim_slab();
        assert!(state.slab.is_none());
        assert_eq!(state.dynamic[0].2, 14);
        assert_eq!(h.dynamic_free(), free_before - 14);

        // `tables_done` returns the remaining 14 slots with zero leak.
        state.tables_done();
        assert_eq!(h.dynamic_free(), free_before);
    }
}

/// Maps 4K-authored HUD scissor rects into `viewport` without reallocating
/// `output`. Ported from larp-main (`crates/larp-gpu/src/draw.rs`, GPL-3.0-or-later).
fn map_hud_scissors_into(output: &mut Vec<RECT>, source: &[RECT], viewport: D3D12_VIEWPORT) {
    output.clear();
    output.extend(source.iter().map(|r| RECT {
        left: (viewport.TopLeftX + r.left as f32 * viewport.Width / 3840.0).floor() as i32,
        right: (viewport.TopLeftX + r.right as f32 * viewport.Width / 3840.0).ceil() as i32,
        top: (viewport.TopLeftY + r.top as f32 * viewport.Height / 2160.0).floor() as i32,
        bottom: (viewport.TopLeftY + r.bottom as f32 * viewport.Height / 2160.0).ceil() as i32,
    }));
}

#[cfg(test)]
mod hud_scissors_reuse_tests {
    use super::{RECT, State, map_hud_scissors_into};
    use windows::Win32::Graphics::Direct3D12::D3D12_VIEWPORT;

    #[test]
    fn reuses_capacity_and_clears_previous_scissors() {
        let source = [RECT {
            left: 10,
            top: 20,
            right: 30,
            bottom: 40,
        }];
        let viewport = D3D12_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: 1920.0,
            Height: 1080.0,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        let mut output = Vec::new();

        map_hud_scissors_into(&mut output, &source, viewport);
        let capacity = output.capacity();
        assert_eq!(output.len(), 1);
        assert_eq!(
            (output[0].left, output[0].top, output[0].right, output[0].bottom),
            (5, 10, 15, 20)
        );

        map_hud_scissors_into(&mut output, &source, viewport);
        assert_eq!(output.capacity(), capacity);
        map_hud_scissors_into(&mut output, &[], viewport);
        assert!(output.is_empty());
        assert_eq!(output.capacity(), capacity);
    }

    #[test]
    fn current_pipeline_delegates_without_stale_raw_pointer_cache() {
        let mut s = State::default();
        assert!(s.current_pipeline().is_none());

        // Create a compute pipeline with an untranslatable / skipped payload and
        // verify `current_pipeline` always queries `pipeline::host_pipeline`.
        let iid = crate::object::guid(
            0x765a30f3,
            0xf624,
            0x4c6f,
            [0xa8, 0x28, 0xac, 0xe9, 0x48, 0x62, 0x24, 0x45],
        );
        let fake_hair = b"CS_VisHair_Wrapped\0\0\0\0";
        #[repr(C)]
        struct ComputeDesc {
            root: crate::object::This,
            code: *const u8,
            size: usize,
        }
        let desc = ComputeDesc {
            root: std::ptr::null(),
            code: fake_hair.as_ptr(),
            size: fake_hair.len(),
        };
        let mut pso: crate::object::This = std::ptr::null();
        assert_eq!(
            crate::pipeline::create_compute(
                std::ptr::null(),
                (&raw const desc).cast(),
                &iid,
                &mut pso,
            ),
            crate::object::S_OK
        );
        assert!(!pso.is_null());

        s.set_pipeline(pso);
        assert!(s.current_pipeline().is_none());
        s.clear_state(std::ptr::null());
        assert!(s.current_pipeline().is_none());

        assert_eq!(crate::object::release(pso), 0);
    }
}
