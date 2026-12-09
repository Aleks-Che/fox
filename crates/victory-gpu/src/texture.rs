//! Texture contents the title writes itself (decision 0007, "Texture
//! memory"): streamed pages, layout-library copies, movie frames, glyph
//! atlases. Such a texture lives in console memory in its tiled layout;
//! before a submission samples its host copy, the memory is detiled into a
//! staging buffer when its content changed, and the staging buffer is
//! copied into the host texture.
//!
//! "Changed" means a page of the memory was written since the last detiling
//! ([`crate::watch`]), in write-watched memory; in physical-page views,
//! which cannot be watched, a content hash of the whole memory at every
//! submission that samples it.
//!
//! shortcut: a change detiles the whole texture, not the pages written.
//! Only textures read through descriptor tables are brought up to date
//! (directly indexed views are not known per draw); plane 0 is uploaded
//! (every mip and array slice), depth and stencil planes are not.

pub(crate) mod ahead;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use windows::Win32::Graphics::Direct3D12::*;

use crate::host::{HostList, host};
use crate::object::This;
use windows_sys::Win32::System::ProcessStatus::PSAPI_WORKING_SET_EX_INFORMATION;

macro_rules! once {
    ($($arg:tt)*) => {{
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!($($arg)*));
    }};
}

/// A texture's upload state: the staging buffer laid out as the host
/// texture's subresources, and what was last detiled.
pub(crate) struct Staging {
    /// A buffer of its own, or the block [`Staging::piece`] is part of.
    buffer: ID3D12Resource,
    /// Where in `buffer` it begins (the footprints count from there).
    base: u64,
    /// Back in the pool with the last list that names it.
    _piece: Option<crate::pool::StagingPiece>,
    /// Its bytes.
    #[cfg(feature = "diagnostics")]
    size: u64,
    data: *mut u8,
    footprints: Vec<D3D12_PLACED_SUBRESOURCE_FOOTPRINT>,
    rows: Vec<u32>,
    layout: victory_formats::texture::Layout,
    /// Mips per array slice, of the title's texture.
    mips: u32,
    /// The first of them that is read and uploaded
    /// (`crate::resource::held_only`), the one the host copy begins at, and
    /// the bytes of title memory read.
    first: u32,
    level0: u32,
    read: usize,
    /// Which host copy it uploads into, and what that is told to hold.
    serial: u64,
    holds: Arc<crate::resource::Holds>,
    /// Made by the pass over textures picked by index, for one upload
    /// ([`once`]): read when the list is submitted, and never looked at again.
    once: std::sync::atomic::AtomicBool,
    /// Whether the staging buffer holds a whole detile of all of the
    /// texture's memory, read in place ([`partial`]'s precondition: the
    /// bytes a partial refresh leaves are still that detile's). Cleared at
    /// every detile and set only after a whole one read in place; a failed
    /// or incomplete one leaves it clear, so the next refresh is whole.
    complete: std::sync::atomic::AtomicBool,
    /// The staging buffer's bytes (counted in `STAGED` while it lives).
    bytes: u64,
    memory: *const u8,
    last: Mutex<Last>,
    /// Whether the staging buffer was detiled since a submitted list last
    /// uploaded it, and whether one has uploaded it at all: a list records
    /// the upload only then. (Every list that sampled a title texture
    /// uploaded all of it again, changed or not: 5,411 subresource copies
    /// of 1,120 textures in one frame of run 18.)
    dirty: std::sync::atomic::AtomicBool,
    uploaded: std::sync::atomic::AtomicBool,
    /// When a list last recorded a use of it (`crate::host::moment`).
    used: std::sync::atomic::AtomicU64,
    /// How many bytes of the texture's memory were mapped when a list last
    /// recorded an upload of it ([`fill_unlocked`]; 0: not asked).
    expected: std::sync::atomic::AtomicU64,
    /// Levels on demand (`crate::tiles`): the texture's host copy was made
    /// without memory of its own when the staging buffer was made.
    on_demand: bool,
    /// For such a texture: the levels that were the title's at the last
    /// detiling (a bit a level; the staging buffer holds zeros for the
    /// others), and what that was judged by ([`Staging::judgement`]).
    detiled: std::sync::atomic::AtomicU32,
    judged: [std::sync::atomic::AtomicU64; 2],
    /// For such a texture: when an upload last left a held level without
    /// tiles (`crate::host::moment`, never 0; 0: none did). The upload is
    /// recorded again about a second later if the card has room by then
    /// ([`upload`]).
    waiting: std::sync::atomic::AtomicU64,
    /// Recorded for a one-shot decoration bake (`BAKING`): submission-time
    /// refresh must wait for title memory to stop remapping
    /// (`title_memory_reading`) instead of taking `no_wait()` /
    /// `refresh_unlocked()` or the 30-frame partial-read throttle.
    exact: std::sync::atomic::AtomicBool,
    /// Detiled on the card (`crate::gpudetile`, `VICTORY_GPU_DETILE`):
    /// `buffer` then holds the title's bytes as they lie in its memory
    /// (and the levels' mask and the pattern tables after them), and this
    /// what the card detiles them into and the list copies from.
    gpu: Option<Gpu>,
}

/// A texture's detiling on the card ([`Staging::gpu`]).
struct Gpu {
    /// Device-local, laid out as `footprints`; in the common state between
    /// submissions.
    linear: ID3D12Resource,
    /// Its pool size ([`linear_buffer`]; 0: not pooled).
    pooled: u64,
    raw: crate::gpudetile::Raw,
    jobs: Vec<crate::gpudetile::Job>,
    /// The submission whose prelude last recorded the detiling (one
    /// detiling serves every list of a submission: they all copy what the
    /// staging buffer holds when the submission runs).
    recorded: std::sync::atomic::AtomicU64,
}

/// Device-local buffers of [`Gpu::linear`] nothing holds, by size.
static SPARE_LINEAR: Mutex<(std::collections::BTreeMap<u64, Vec<SpareLinear>>, u64)> =
    Mutex::new((std::collections::BTreeMap::new(), 0));

const LINEAR_ITEM_MOST: u64 = 64 << 20;
const LINEAR_POOL_MOST: u64 = 256 << 20;

struct SpareLinear(ID3D12Resource);
// SAFETY: a device-local buffer only lists name.
unsafe impl Send for SpareLinear {}

/// The spare detile targets, all gone: frees idle device-local detile buffers
/// when the card's memory is under pressure. Buffers re-make on demand
/// ([`linear_buffer`]).
#[allow(dead_code)]
pub(crate) fn trim_spare_linear() {
    let mut all = SPARE_LINEAR.lock().unwrap_or_else(|e| e.into_inner());
    if all.1 == 0 {
        return;
    }
    let spare = std::mem::take(&mut all.0);
    all.1 = 0;
    drop(all);
    drop(spare);
}

/// A device-local buffer of `total` bytes shaders may write, in the common
/// state, and its pool size (0: not pooled). Its contents are whatever the
/// last texture left: the card writes every row's own bytes anew.
fn linear_buffer(host: &crate::host::Host, total: u64) -> Option<(ID3D12Resource, u64)> {
    let size = total.max(64 << 10).next_power_of_two();
    if size > LINEAR_ITEM_MOST {
        return host.uav_buffer(total).map(|b| (b, 0));
    }
    let spare = {
        let mut all = SPARE_LINEAR.lock().unwrap_or_else(|e| e.into_inner());
        let taken = all.0.get_mut(&size).and_then(Vec::pop);
        if taken.is_some() {
            all.1 -= size;
        }
        taken
    };
    match spare {
        Some(SpareLinear(buffer)) => Some((buffer, size)),
        None => host.uav_buffer(size).map(|b| (b, size)),
    }
}

/// Since the last frame-rate line, of detiling on the PC: the time it took
/// (microseconds, all threads), the bytes of title memory detiled, the
/// textures.
pub(crate) static DETILED: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];
/// Since the last frame-rate line: the bytes detiled either way, by
/// swizzle mode (`victory_formats::texture::Swizzle` numbers 0 to 27).
pub(crate) static BY_MODE: [std::sync::atomic::AtomicU64; 28] = [const { std::sync::atomic::AtomicU64::new(0) }; 28];

/// What a texture's staging buffer holds: the hash of the memory detiled
/// (memory not watched), or the write-watch asking it was detiled after.
#[derive(Default)]
struct Last {
    hash: Option<Digest>,
    asked: u64,
    /// The frame a partly mapped texture was last read in.
    partial: Option<u64>,
    /// Until this frame a guarded texture is hashed at every check: its
    /// first checks, and after the hash found a change the guard had not
    /// seen ([`hot_textures`]). 0: not checked under the guard yet.
    hot_until: u64,
    /// `frame + 1` of the last blind hash that found no change (0: none), so
    /// a texture referenced in multiple submissions of the same frame is
    /// blind-hashed at most once per frame.
    blind_frame: u64,
    /// Linear planes the CPU writes ([`Staging::movie_plane`]): digest of
    /// memory at last check ([`Staging::plane_unchanged`]), frame, result,
    /// consecutive changes, and trust-until frame for active video streams.
    plane: Option<Digest>,
    plane_frame: u64,
    plane_same: bool,
    plane_changes: u32,
    plane_trust_until: u64,
    /// A guarded texture is hashed on its turn every `1 << turn_shift` frames
    /// ([`turn_frames`]); 0: not set yet (the first interval, [`TURN_FIRST`]).
    turn_shift: u8,
    /// A partial refresh ([`partial`]) changed the staging buffer without a
    /// new hash of the whole memory: the next hash that differs detiles
    /// whole without counting as a change the guard did not see.
    hash_stale: bool,
}

impl Last {
    /// Tracks whether a linear plane's memory changed since the last check.
    ///
    /// If the plane already changed earlier in `frame`, subsequent checks in the
    /// same frame reuse `false` so every list uploads it. If the earlier check
    /// in `frame` found it unchanged, re-sampling catches any mid-frame write
    /// immediately rather than skipping a list on stale bytes. Four consecutive
    /// changing checks enter a 30-frame video trust window.
    fn plane_step(&mut self, frame: u64, sample: impl FnOnce() -> Digest) -> bool {
        const VIDEO: u32 = 4;
        const TRUST: u64 = 30;
        if frame < self.plane_trust_until {
            return false;
        }
        if self.plane.is_some() && self.plane_frame == frame && !self.plane_same {
            return false;
        }
        let now = sample();
        let same = self.plane == Some(now);
        self.plane = Some(now);
        self.plane_frame = frame;
        self.plane_same = same;
        if same {
            self.plane_changes = 0;
        } else {
            self.plane_changes += 1;
            if self.plane_changes >= VIDEO {
                self.plane_changes = 0;
                self.plane_trust_until = frame + TRUST;
            }
        }
        same
    }
}

/// `VICTORY_TEXTURE_PARTIAL=1` (off): a texture whose write the write watch
/// or the guards named, with a list of the pages written, is read again only
/// in the swizzle blocks those pages touch and detiled only there, into the
/// staging buffer that holds its last whole detile
/// (`victory_formats::texture::Layout::touched`, `detile_rect`).
pub(crate) fn partial() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_PARTIAL").is_some_and(|v| v == "1"))
}

/// The most of a texture, in percent of its bytes (blocks touched), that is
/// detiled partly (`VICTORY_TEXTURE_PARTIAL_MOST`, 50; held to 1..=100).
fn partial_most() -> u64 {
    static MOST: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MOST.get_or_init(|| {
        std::env::var("VICTORY_TEXTURE_PARTIAL_MOST")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(50)
            .clamp(1, 100)
    })
}

/// `VICTORY_TEXTURE_PARTIAL_CHECK=1` (slow; diagnostics): after each partial
/// refresh the texture is also detiled whole into scratch rows and compared
/// with the staging buffer, subresource by subresource; a difference is
/// warned once a texture and counted.
fn partial_check() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_PARTIAL_CHECK").is_some_and(|v| v == "1"))
}

/// Since the last frame-rate line: partial refreshes, the bytes they read,
/// rectangles detiled, microseconds of them; refreshes that went whole for:
/// no page listed, over the share, the layout (linear, XOR, unaddressed),
/// the levels on demand, a failed rectangle; and with
/// [`partial_check`], partial refreshes that differed from a whole detile.
pub(crate) static PARTIAL: [std::sync::atomic::AtomicU64; 10] = [const { std::sync::atomic::AtomicU64::new(0) }; 10];

/// The first interval of a guarded texture's turns (frames, as a shift): every eighth frame.
const TURN_FIRST: u8 = 3;

/// The longest interval of a guarded texture's turns, as a shift (`VICTORY_TEXTURE_TURN_MAX=<frames>`,
/// a power of two from 8 to 1024; 64 by default; 8: every eighth frame for all, as before).
fn turn_max() -> u8 {
    static MAX: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *MAX.get_or_init(|| {
        let frames = std::env::var("VICTORY_TEXTURE_TURN_MAX")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(64);
        (frames.clamp(8, 1024).ilog2() as u8).max(TURN_FIRST)
    })
}

/// The interval in frames of a texture whose turns are `shift` (0: the first).
fn turn_frames(shift: u8) -> u64 {
    1 << if shift == 0 { TURN_FIRST } else { shift }
}

/// Where in the turn's frames a texture's turn falls.
/// `VICTORY_TEXTURE_TURN_SPREAD=1` mixes the page number instead of taking the 64 KiB block index.
fn turn_phase(start: usize) -> u64 {
    static SPREAD: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *SPREAD.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_TURN_SPREAD").is_some_and(|v| v == "1")) {
        (start as u64 >> 12).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 40
    } else {
        (start >> 16) as u64
    }
}

/// Whether frame `frame` is the turn of the texture at `start` with turns every `turn_frames(shift)`.
fn turn_due(frame: u64, start: usize, shift: u8) -> bool {
    frame.wrapping_add(turn_phase(start)).is_multiple_of(turn_frames(shift))
}

/// The shift after a turn that found nothing (its texture's interval doubled, up to `max`).
fn turn_backed_off(shift: u8, max: u8) -> u8 {
    (if shift == 0 { TURN_FIRST } else { shift } + 1).min(max.max(TURN_FIRST))
}

/// Whether an unwritten guarded texture needs a blind hash on `frame`.
fn should_blind_hash(frame: u64, turn: bool, hot: bool, blind_frame: u64) -> bool {
    if blind_frame == frame.saturating_add(1) {
        return false;
    }
    hot || turn
}

#[cfg(test)]
#[test]
fn turns_back_off_while_nothing_changes() {
    assert_eq!(turn_frames(0), 8);
    assert_eq!([0, 3, 4, 5, 6, 6].map(|s| turn_backed_off(s, 6)), [4, 4, 5, 6, 6, 6]);
    assert_eq!(turn_backed_off(0, 3), 3);
    let at = 5 << 16;
    assert_eq!((0..64).filter(|&f| turn_due(f, at, 0)).count(), 8);
    assert_eq!((0..64).filter(|&f| turn_due(f, at, 6)).count(), 1);
    assert!(turn_due(3, at, 0) && turn_due(59, at, 6));
}

/// Every how many frames a partly mapped texture is read while the guards
/// see no write to it (reading around unmapped pages is slow).
const PARTIAL_EVERY: u64 = 30;

/// Whether a partly mapped texture last read in frame `at` is read again in
/// `frame`: once a frame while the guards see writes to it, else every
/// [`PARTIAL_EVERY`]th frame.
fn partial_due(at: Option<u64>, frame: u64, written: bool) -> bool {
    at.is_none_or(|at| if written { frame != at } else { frame >= at + PARTIAL_EVERY })
}

/// Whether a write the guards see makes a partly mapped texture read again
/// the next frame (`VICTORY_PARTIAL_WRITTEN=1`; off by default).
fn partial_written() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PARTIAL_WRITTEN").is_some_and(|v| v == "1"))
}

/// Whether a linear plane the CPU writes is uploaded again only when its
/// memory changed (`VICTORY_PLANE_SAME=0` uploads every frame as before).
fn plane_same() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PLANE_SAME").is_none_or(|v| v != "0"))
}

/// Since the start: plane uploads recorded, skipped as unchanged, and bytes saved.
static PLANES: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// Exact bake refreshes that found title memory remapping: read through the
/// kernel without waiting, vs fell back to waiting ([`exact_unlocked`]).
pub(crate) static EXACT_UNLOCKED: [std::sync::atomic::AtomicU64; 2] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// Whether exact bake refreshes try a non-blocking kernel read before waiting
/// on the remapping lock (`VICTORY_EXACT_NO_WAIT=0`: always wait).
fn exact_unlocked() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_EXACT_NO_WAIT").is_none_or(|v| v != "0"))
}

/// Frames a guarded texture is hashed at every check from its first check,
/// and after the hash found a change the guard did not see.
const HOT_FRAMES: u64 = 64;

/// Whether a guarded texture whose memory the hash found changed although
/// the guard saw no write is hashed at every check for a while
/// ([`HOT_FRAMES`]), not every eighth frame. A title that writes such a
/// texture through another view of its pages (the guard sees none of it)
/// every frame, a video's frames in a ring of three, showed each one up
/// to eight frames late and in turns: the boot logo video and the loading
/// animation flickered between old and new pictures (fx-flicker run 1441:
/// the presented picture cycled through three, a new one every eight
/// frames). A texture also starts hot, for the ones written that way from
/// the start (the six-star screen of the first seconds, which the hash
/// never caught changing). `VICTORY_TEXTURE_HOT=0`: every eighth frame
/// only, as before.
fn hot_textures() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_HOT").is_none_or(|v| v != "0"))
}

// SAFETY: the staging mapping is written only at submission, under
// `last`'s lock; the title memory is only read.
unsafe impl Send for Staging {}
// SAFETY: as above.
unsafe impl Sync for Staging {}

static STAGING: Mutex<Option<HashMap<usize, Arc<Staging>>>> = Mutex::new(None);

/// The buffer a texture the host writes is copied through into the texture
/// of a view the title placed in its memory in another format
/// ([`alias`]): every level of every layer as each of the two formats lays
/// it out for a copy (the same bytes: the texels are as wide), the written
/// texture's layout first. No buffer when the two formats copy straight
/// into each other ([`direct`]).
struct Through {
    buffer: Option<ID3D12Resource>,
    parts: Vec<(
        D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
        D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    )>,
}

impl Through {
    /// Whether it was made for the two textures as they are now
    /// ([`through_fits`]).
    fn fits(&self, written: &D3D12_RESOURCE_DESC, read: &D3D12_RESOURCE_DESC) -> bool {
        through_fits(&self.parts, self.buffer.is_some(), written, read)
    }
}

/// Levels times layers of a texture of `d` (a volume's slices are one part).
fn alias_parts(d: &D3D12_RESOURCE_DESC) -> u32 {
    let layers = if d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D {
        1
    } else {
        u32::from(d.DepthOrArraySize)
    };
    u32::from(d.MipLevels) * layers
}

/// One part of a [`Through`]: its layout in the written texture's format,
/// then in the read one's.
type AliasPart = (D3D12_PLACED_SUBRESOURCE_FOOTPRINT, D3D12_PLACED_SUBRESOURCE_FOOTPRINT);

/// Whether the layouts `parts` (and a buffer, `buffered`) that [`alias`] made
/// once for a view still hold for copies from a written texture of `written`
/// into the view's texture of `read`: as many parts on both sides, each
/// side's format the one its layouts name, and a buffer exactly when the two
/// formats do not copy straight across ([`direct`]).
fn through_fits(
    parts: &[AliasPart],
    buffered: bool,
    written: &D3D12_RESOURCE_DESC,
    read: &D3D12_RESOURCE_DESC,
) -> bool {
    let Some((w, r)) = parts.first() else { return false };
    parts.len() == alias_parts(written) as usize
        && parts.len() == alias_parts(read) as usize
        && w.Footprint.Format == written.Format
        && r.Footprint.Format == read.Format
        && buffered != direct(written.Format, read.Format)
}

#[cfg(test)]
mod alias_layout_tests {
    use super::{AliasPart, through_fits};
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::*;

    fn texture(format: DXGI_FORMAT, levels: u16) -> D3D12_RESOURCE_DESC {
        D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 256,
            Height: 256,
            DepthOrArraySize: 1,
            MipLevels: levels,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        }
    }

    fn layouts(written: &D3D12_RESOURCE_DESC, read: &D3D12_RESOURCE_DESC) -> Vec<AliasPart> {
        let part = |d: &D3D12_RESOURCE_DESC, level: u32| D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
            Offset: 0,
            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                Format: d.Format,
                Width: (d.Width >> level) as u32,
                Height: d.Height >> level,
                Depth: 1,
                RowPitch: 1024,
            },
        };
        (0..u32::from(written.MipLevels))
            .map(|level| (part(written, level), part(read, level)))
            .collect()
    }

    #[test]
    fn alias_layouts_are_made_again_for_other_textures() {
        let written = texture(DXGI_FORMAT_R32_UINT, 3);
        let read = texture(DXGI_FORMAT_R9G9B9E5_SHAREDEXP, 3);
        let parts = layouts(&written, &read);
        assert!(through_fits(&parts, true, &written, &read));
        let other = texture(DXGI_FORMAT_R16G16_FLOAT, 3);
        assert!(!through_fits(&parts, true, &other, &read));
        let fewer = texture(DXGI_FORMAT_R32_UINT, 2);
        assert!(!through_fits(&parts, true, &fewer, &read));
        let held = texture(DXGI_FORMAT_R9G9B9E5_SHAREDEXP, 1);
        assert!(!through_fits(&parts, true, &written, &held));
        assert!(!through_fits(&parts, false, &written, &read));
        assert!(!through_fits(&[], true, &written, &read));
    }
}

/// Since the start: alias layouts made again because the textures they
/// were made for changed ([`through_fits`]).
static THROUGH_STALE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The most levels times layers [`alias`] copies (a cube of nine levels).
const ALIAS_PARTS: u32 = 54;

// SAFETY: a device-local buffer only lists record copies with.
unsafe impl Send for Through {}
// SAFETY: as above.
unsafe impl Sync for Through {}

/// Whether [`alias`] copies texture to texture, without the buffer, when
/// the host may copy the written format into the read one as it is
/// (`VICTORY_ALIAS_DIRECT=1`; off by default).
///
/// D3D12 copies the bits of R32_UINT and R32_SINT into R9G9B9E5_SHAREDEXP
/// and back, so those need no buffer. They are every alias copy of a
/// play run: two copies and three buffer barriers each, where one copy does.
/// The bits land the same, so the picture does not change.
fn direct(
    written: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
    read: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
) -> bool {
    use windows::Win32::Graphics::Dxgi::Common::*;
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let on = *ON.get_or_init(|| std::env::var_os("VICTORY_ALIAS_DIRECT").is_some_and(|v| v == "1"));
    let word = |f| f == DXGI_FORMAT_R32_UINT || f == DXGI_FORMAT_R32_SINT;
    let shared = |f| f == DXGI_FORMAT_R9G9B9E5_SHAREDEXP;
    on && (word(written) && shared(read) || shared(written) && word(read))
}

/// The copy buffers of [`alias`], by the placed view's texture.
static THROUGH: Mutex<Option<HashMap<usize, Arc<Through>>>> = Mutex::new(None);

/// Brings `placed`, the texture of a view the title placed in the memory
/// of `source` in another format (`crate::resource::alias_of`), up to date
/// with what the host wrote to `source`: the texels of every level and
/// layer are copied as they are, through a buffer (the host copies between
/// most formats of one texel width in no other way), or straight across
/// with [`direct`]. Recorded the first time
/// the list reads the view
/// and again whenever the list used `source` in another way since (wrote
/// it, or read it itself). Leaves `placed` in the copy destination state,
/// as [`upload`] does. False if the copy cannot be made: the caller fills
/// the texture from title memory, as before.
pub(crate) fn alias(list: &HostList, placed: This, source: This) -> bool {
    const TARGET_OR_UNORDERED: u32 = 0x4 | 0x8;
    const COPY_DEST: u32 = 0x400;
    const COPY_SOURCE: u32 = 0x800;
    // (All of its levels: the copy is level by level.)
    crate::resource::want_level(placed, 0);
    let (Some(to), Some(from)) = (
        crate::resource::host_resource(placed),
        crate::resource::host_resource(source),
    ) else {
        return false;
    };
    let Some(host) = host() else { return false };
    // SAFETY: live textures.
    let (of_from, of_to) = unsafe { (from.GetDesc(), to.GetDesc()) };
    let through = {
        let mut map = THROUGH.lock().unwrap_or_else(|e| e.into_inner());
        let map = map.get_or_insert_with(HashMap::new);
        let stale = match map.get(&(placed as usize)) {
            Some(through) if through.fits(&of_from, &of_to) => None,
            Some(_) => map.remove(&(placed as usize)),
            None => None,
        };
        if let Some(stale) = stale {
            let n = THROUGH_STALE.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            if n <= 8 || n.is_power_of_two() {
                let formats = |(w, r): &AliasPart| (w.Footprint.Format.0, r.Footprint.Format.0);
                tracing::info!(
                    times = n,
                    view = ?placed,
                    texture = ?source,
                    parts = stale.parts.len(),
                    made_for = ?stale.parts.first().map(formats),
                    formats_now = ?(of_from.Format.0, of_to.Format.0),
                    parts_now = ?(alias_parts(&of_from), alias_parts(&of_to)),
                    "an alias copy's layouts were made for other textures: made again"
                );
            }
        }
        match map.get(&(placed as usize)) {
            Some(through) => through.clone(),
            None => {
                let parts = alias_parts(&of_from);
                if parts == 0 || parts > ALIAS_PARTS || parts != alias_parts(&of_to) {
                    return false;
                }
                let mut rows = [(); 2]
                    .map(|()| vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); parts as usize]);
                let mut bytes = [0u64; 2];
                // SAFETY: plain queries; the out pointers are ours and
                // hold `parts` layouts each.
                unsafe {
                    host.device.GetCopyableFootprints(
                        &of_from,
                        0,
                        parts,
                        0,
                        Some(rows[0].as_mut_ptr()),
                        None,
                        None,
                        Some(&mut bytes[0]),
                    );
                    host.device.GetCopyableFootprints(
                        &of_to,
                        0,
                        parts,
                        0,
                        Some(rows[1].as_mut_ptr()),
                        None,
                        None,
                        Some(&mut bytes[1]),
                    );
                }
                let alike = rows[0].iter().zip(&rows[1]).all(|(a, b)| {
                    let (fa, fb) = (a.Footprint, b.Footprint);
                    a.Offset == b.Offset
                        && (fa.Width, fa.Height, fa.Depth, fa.RowPitch)
                            == (fb.Width, fb.Height, fb.Depth, fb.RowPitch)
                });
                if bytes[0] == 0 || bytes[0] != bytes[1] || !alike {
                    return false;
                }
                let buffer = if direct(of_from.Format, of_to.Format) {
                    None
                } else {
                    let Some(buffer) = host.uav_buffer(bytes[0]) else {
                        return false;
                    };
                    crate::host::name(&buffer, || {
                        format!(
                            "alias copy {}x{} f{} to f{}",
                            of_from.Width, of_from.Height, of_from.Format.0, of_to.Format.0
                        )
                    });
                    Some(buffer)
                };
                tracing::info!(
                    view = ?placed,
                    texture = ?source,
                    width = of_from.Width,
                    height = of_from.Height,
                    parts,
                    written_as = of_from.Format.0,
                    read_as = of_to.Format.0,
                    direct = buffer.is_none(),
                    "a view placed in the memory of a texture the host writes, in another format: read from that texture by a copy on the host"
                );
                let [of_written, of_read] = rows;
                let through = Arc::new(Through {
                    buffer,
                    parts: of_written.into_iter().zip(of_read).collect(),
                });
                map.insert(placed as usize, through.clone());
                through
            }
        }
    };
    let first = list.first_use(placed as usize);
    // The source's first use in the list records nothing (its prelude
    // brings it to the state); a use in another way since the last copy
    // shows as a change of state.
    let before = list.transition(source, COPY_SOURCE).map(|(texture, before)| {
        let state = crate::host::legal_state(texture, COPY_SOURCE);
        let barrier = crate::host::transition(
            texture,
            D3D12_RESOURCE_STATES(before as i32),
            D3D12_RESOURCE_STATES(state as i32),
        );
        // SAFETY: an open list and a live texture.
        unsafe { list.list.ResourceBarrier(&[barrier]) };
        before
    });
    if !first && before.is_none() {
        return true;
    }
    card_writes(list, placed, to, None);
    crate::list::ensure_state(list, placed, COPY_DEST);
    let part = |texture: &ID3D12Resource, index: usize| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: a borrowed pointer the location never releases.
        pResource: unsafe { std::mem::transmute_copy(texture) },
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            SubresourceIndex: index as u32,
        },
    };
    #[cfg(feature = "diagnostics")]
    list.note_op(|| format!("alias copy of {source:?} into {placed:?}"));
    let Some(buffer) = &through.buffer else {
        for index in 0..through.parts.len() {
            // SAFETY: an open list and live textures whose formats the
            // host copies into each other ([`direct`]), part for part alike.
            unsafe {
                list.list
                    .CopyTextureRegion(&part(to, index), 0, 0, 0, &part(from, index), None);
            }
        }
        if let Some(before) = before
            && before & TARGET_OR_UNORDERED != 0
        {
            crate::list::ensure_state(list, source, before);
        }
        return true;
    };
    let rows = |row: &D3D12_PLACED_SUBRESOURCE_FOOTPRINT| D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: as above.
        pResource: unsafe { std::mem::transmute_copy(buffer) },
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: *row,
        },
    };
    let (common, read, written) = (
        D3D12_RESOURCE_STATE_COMMON,
        D3D12_RESOURCE_STATE_COPY_SOURCE,
        D3D12_RESOURCE_STATE_COPY_DEST,
    );
    // SAFETY: an open list and live resources; the buffer is as big as
    // the footprints and rests in the common state between copies.
    unsafe {
        list.list
            .ResourceBarrier(&[crate::host::transition(buffer, common, written)]);
        for (index, (of_written, _)) in through.parts.iter().enumerate() {
            list.list
                .CopyTextureRegion(&rows(of_written), 0, 0, 0, &part(from, index), None);
        }
        list.list
            .ResourceBarrier(&[crate::host::transition(buffer, written, read)]);
        for (index, (_, of_read)) in through.parts.iter().enumerate() {
            list.list
                .CopyTextureRegion(&part(to, index), 0, 0, 0, &rows(of_read), None);
        }
        list.list
            .ResourceBarrier(&[crate::host::transition(buffer, read, common)]);
    }
    list.keep(buffer);
    // A draw that also writes the source (a view of it handled before
    // this one) needs it in that state again; the next read of the alias
    // then copies once more, as it must after a write.
    if let Some(before) = before
        && before & TARGET_OR_UNORDERED != 0
    {
        crate::list::ensure_state(list, source, before);
    }
    true
}

/// Whether a texture refresh that finds the runtime remapping title memory
/// goes on without waiting for it (`VICTORY_TEXTURE_NO_WAIT=1`; off by
/// default).
///
/// A texture whose memory is all mapped is read in place, under a lock
/// the runtime takes alone while it changes a mapping
/// (`crate::watch::title_memory_reading`), so that no page goes away under
/// the read. While the world streams in the runtime remaps all the time,
/// and each of the frame's 150-360 refreshes waited for it: runs 99-101
/// have 4, 15 and 16 frame lines with over 300 ms of "textures", up to
/// 3,708 ms, and on every one of them the wait for this lock is the whole
/// of it (1,345 of 1,381 ms; 3,630 of 3,708; the write-watch askings 3-12
/// ms, the texture's own lock 0).
///
/// With the switch the refresh asks for the lock without waiting. If the
/// runtime has it, the texture is read through the kernel instead, which
/// needs no lock: it fails if a page is not there, and then the texture is
/// left as it is and read at its next refresh, a frame later. A read
/// through the kernel costs about 0.6 ms a megabyte against 0.3 in place.
///
/// What changes for the picture: a texture that arrives while the runtime
/// is remapping may show a frame later. A staging buffer that holds nothing
/// yet is filled with what is there all the same ([`fill_unlocked`]): a list
/// has recorded the upload from it by then.
fn no_wait() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_NO_WAIT").is_some_and(|v| v == "1"))
}

/// Whether a refresh that does not wait ([`no_wait`]) and finds a page
/// missing fills a staging buffer that was never filled from the pages that
/// are there (`VICTORY_TEXTURE_FILL=0`: it was left as it was made).
///
/// Left for the next refresh, it was uploaded as it was: the upload is
/// recorded before the refresh, and a texture picked by index has no next
/// refresh (its staging buffer goes with the upload). A texture the title
/// holds only the smaller levels of is never all there, so whenever the
/// runtime was remapping at that moment, its levels became zeros on the
/// card, good ones too: of 16,135 textures a recorded frame's slots show,
/// 2,382 had zeros in the first level shown; 137 of that frame's 787 repeated
/// uploads put zeros over a filled level (run pic1-1; 68,700 refreshes left
/// in the 150 s of world of run play1).
fn fill_unlocked() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_FILL").is_none_or(|v| v != "0"))
}

/// Since the last frame-rate line, with [`no_wait`]: refreshes that read
/// through the kernel because title memory was being remapped, and those
/// left for the next refresh because a page was not there; staging buffers
/// filled from the pages there ([`fill_unlocked`]), and of them those that
/// got less than was mapped (their slots are looked at again).
pub(crate) static UNLOCKED: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Since the last frame-rate line, of texture refreshes on every thread, in
/// microseconds: waiting for the texture's own lock (another thread is
/// refreshing the same texture), asking the write watch and the guards,
/// waiting for title memory to hold still (the lock the runtime takes
/// alone while it remaps, `crate::watch::title_memory_reading`), and the
/// refreshes in all.
///
/// While the world streams in, the frame line's "textures" is seconds a
/// frame in some runs and tenths in others for the same megabytes (2,566
/// ms for 110 MB in run 93, 314 ms for 132 MB in run 91; before these
/// counters, runs 81, 83, 85 and 94 each had lines of 1.5-2.9 s), and the
/// submitting thread is not running while it lasts (run 93: 240-310 ms of
/// its own time a frame beside 1,100-1,800 ms of "textures"): it waits.
/// These say for what.
/// Since the last frame-rate line: textures detiled, their bytes; and with
/// `VICTORY_DETILE_COUNT=1`, of the detiles after a write the write watch or
/// the guards named: how many, their pages, the pages written of them, and
/// how many had at most 1/16, at most 1/4, at most 1/2 or more of their
/// pages written.
pub(crate) static DETILES: [std::sync::atomic::AtomicU64; 9] = [const { std::sync::atomic::AtomicU64::new(0) }; 9];

/// `VICTORY_DETILE_COUNT=1` (off): [`DETILES`]' written share, at the cost
/// of one more look at the write watch's journal for each detile it names.
pub(crate) fn detile_count() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_DETILE_COUNT").is_some_and(|v| v == "1"))
}

thread_local! {
    /// With [`detile_count`]: the pages written and all the pages of the
    /// texture this thread is refreshing, for its [`Staging::detile`].
    static WRITTEN_SHARE: std::cell::Cell<Option<(usize, usize)>> = const { std::cell::Cell::new(None) };
}

pub(crate) static REFRESH_WAITS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// `f`'s result, its time added to [`REFRESH_WAITS`]' place `slot`.
fn waited<T>(slot: usize, f: impl FnOnce() -> T) -> T {
    let started = std::time::Instant::now();
    let out = f();
    REFRESH_WAITS[slot].fetch_add(started.elapsed().as_micros() as u64, std::sync::atomic::Ordering::Relaxed);
    out
}

thread_local! {
    /// Room to read a texture's memory into: one buffer per submitting
    /// thread. Each texture kept its own, a second copy in memory of every
    /// write-watched or partly mapped texture ever sampled, for the run.
    static READ: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The most bytes a thread's read buffer keeps between reads
/// (`VICTORY_READ_KEEP_MB`; unset, all it ever grew to). A buffer grows to
/// the largest texture its thread read and stays that size for the run; one
/// over this is let go after the read, and the next read makes it anew.
fn read_keep() -> Option<usize> {
    static MOST: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    *MOST.get_or_init(|| {
        std::env::var("VICTORY_READ_KEEP_MB")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .map(|mb| mb.saturating_mul(1 << 20))
    })
}

/// Calls `f` with `size` bytes of this thread's read buffer (their
/// contents are whatever the last texture left).
fn with_read<R>(size: usize, f: impl FnOnce(&mut [u8]) -> R) -> R {
    with_read_keeping(size, read_keep(), f)
}

/// [`with_read`], the buffer let go after `f` if it holds more than `keep`
/// bytes.
fn with_read_keeping<R>(size: usize, keep: Option<usize>, f: impl FnOnce(&mut [u8]) -> R) -> R {
    READ.with(|read| {
        let mut read = read.borrow_mut();
        if read.len() < size {
            read.resize(size, 0);
        }
        let out = f(&mut read[..size]);
        if keep.is_some_and(|most| read.capacity() > most) {
            *read = Vec::new();
        }
        out
    })
}

/// Whether a texture all of whose memory is mapped is read through the
/// kernel's copy instead of in place (`VICTORY_TEXTURE_COPY=1`; off by
/// default). Round 3 of the memory work read every such texture that way
/// to be safe from pages taken away under the read; it cost 0.6 ms per MB
/// against 0.3 in place (90-105 ms a frame while the world streams in, runs
/// 72 and 73, against 20-40), and both runs with it lost the graphics
/// device, for a reason not found. The read in place is safe now for
/// another reason (`crate::watch::title_memory_reading`); this switch is
/// left to tell whether the copy was what lost the device.
fn through_copy() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_COPY").is_some_and(|v| v == "1"))
}

/// Calls `f` with the `size` bytes of title memory at `memory`, read
/// through the kernel into this thread's read buffer; pages that are not
/// there read as zeros. The bytes are those a read in place would see.
fn with_title<R>(memory: *const u8, size: usize, f: impl FnOnce(&[u8]) -> R) -> R {
    with_read(size, |read| {
        crate::host::copy_mapped(read.as_mut_ptr(), memory, size, false);
        f(read)
    })
}

/// Staging buffers alive (also those only a list still holds) and their
/// bytes.
static STAGED: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

pub(crate) fn live_staging_bytes() -> u64 {
    STAGED[1].load(std::sync::atomic::Ordering::Relaxed)
}

impl Drop for Staging {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering::Relaxed;
        STAGED[0].fetch_sub(1, Relaxed);
        STAGED[1].fetch_sub(self.bytes, Relaxed);
        if let Some(gpu) = &self.gpu
            && gpu.pooled != 0
        {
            let mut all = SPARE_LINEAR.lock().unwrap_or_else(|e| e.into_inner());
            if all.1 + gpu.pooled <= LINEAR_POOL_MOST {
                all.1 += gpu.pooled;
                all.0.entry(gpu.pooled).or_default().push(SpareLinear(gpu.linear.clone()));
            }
        }
    }
}

/// For the memory line: staging buffers alive, their bytes, and how many
/// of them their texture still has (the others wait for a list's reset).
#[cfg(any(test, feature = "diagnostics"))]
pub(crate) fn memory() -> [u64; 3] {
    use std::sync::atomic::Ordering::Relaxed;
    let kept = STAGING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map_or(0, |map| map.len() as u64);
    [STAGED[0].load(Relaxed), STAGED[1].load(Relaxed), kept]
}

/// Staging buffers let go as idle since the start, and their bytes.
static LET_GO: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// For the memory line: staging buffers let go as idle, and their bytes.
#[cfg(any(test, feature = "diagnostics"))]
pub(crate) fn let_go() -> [u64; 2] {
    use std::sync::atomic::Ordering::Relaxed;
    [LET_GO[0].load(Relaxed), LET_GO[1].load(Relaxed)]
}

/// How long a staging buffer no list used is kept, in milliseconds, in place
/// of what free memory decides (`VICTORY_STAGING_IDLE_MS`; unset, that).
/// With 12 GiB or more free that is five minutes, which kept 40-46 GB alive
/// in long runs; a shorter time lets go of them sooner.
fn staging_idle_ms() -> Option<u64> {
    static MS: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *MS.get_or_init(|| {
        std::env::var("VICTORY_STAGING_IDLE_MS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
    })
}

/// The idle time to use: `over` if one was set, no shorter than the 2 s
/// free memory alone can come down to (`crate::host::ram_idle_ms` under
/// high pressure), else `computed`.
pub(crate) fn idle_ms(over: Option<u64>, computed: u64) -> u64 {
    over.map_or(computed, |ms| ms.max(2_000))
}

/// Lets go of the staging buffers no list recorded a use of for `IDLE_MS`
/// and `IDLE_FRAMES` frames and no list holds: a staging buffer is system memory the size of its
/// texture, kept so that an unchanged texture is not uploaded again, and
/// those of textures no longer sampled were kept for the run (2,246 of
/// them, 2.1 GB, at the end of run 24). The next list that samples such a
/// texture makes a staging buffer anew, detiles and uploads once more.
/// Called before a submission starts, by the thread that submits.
pub(crate) fn let_go_idle() {
    let idle = idle_ms(
        staging_idle_ms(),
        crate::host::ram_idle_ms(crate::residency::headroom()),
    );
    let_go_staging(idle);
}

/// [`let_go_idle`] with the idle time given; how many went and their bytes.
pub(crate) fn let_go_staging(idle_ms: u64) -> (u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    const IDLE_FRAMES: u64 = 4;
    let mut map = STAGING.lock().unwrap_or_else(|e| e.into_inner());
    let Some(map) = map.as_mut() else {
        return (0, 0);
    };
    if map.is_empty() {
        return (0, 0);
    }
    // A list that recorded an upload or a check holds the staging until it
    // is reset: one only the table holds is named by no list, recorded or
    // running.
    let (mut went, mut bytes) = (0u64, 0u64);
    map.retain(|_, s| {
        let keep = Arc::strong_count(s) > 1
            || !crate::host::long_ago(s.used.load(Relaxed), idle_ms, IDLE_FRAMES);
        if !keep {
            LET_GO[0].fetch_add(1, Relaxed);
            LET_GO[1].fetch_add(s.bytes, Relaxed);
            went += 1;
            bytes += s.bytes;
        }
        keep
    });
    // The kept-mip ceiling and the card-budget valve (N5): the buffers no
    // list holds are the cache of unused mips; cap them and, when the card
    // is over its budget, let the oldest go until the free space is met.
    if kept_trim_on() {
        trim_kept_staging(map, &mut went, &mut bytes);
    }
    if went > 0 {
        crate::host::trail(|| format!("sweep: {went} staging buffers of textures let go ({} KiB), held by no list", bytes >> 10));
    }
    (went, bytes)
}

/// The ceiling of the kept staging cache (the unused mips, N5): an explicit
/// `VICTORY_KEPT_MIPS_MB` takes precedence; else a twenty-fourth of the card's
/// budget, held between 128 MiB and 512 MiB; with no budget reported, nothing
/// is kept unless the override asks for it. `cap == 0` disables the cache.
fn kept_limit(target: Option<u64>, cap: Option<u64>) -> u64 {
    match (cap, target) {
        (Some(cap), _) => cap,
        (None, Some(target)) => (target / 24).clamp(128 << 20, 512 << 20),
        (None, None) => 0,
    }
}

/// `VICTORY_KEPT_MIPS_MB=<n>`: an optional override of [`kept_limit`], in MiB
/// (up to 1 TiB; `0` disables the cache; unset or unreadable: no override).
fn kept_cap() -> Option<u64> {
    static CAP: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *CAP.get_or_init(|| {
        let cap = parse_kept_cap(std::env::var("VICTORY_KEPT_MIPS_MB").ok().as_deref());
        if let Some(bytes) = cap {
            tracing::info!(mb = bytes >> 20, "kept mip levels: no more than this kept (VICTORY_KEPT_MIPS_MB)");
        }
        cap
    })
}

fn parse_kept_cap(value: Option<&str>) -> Option<u64> {
    let mb: u64 = value?.trim().parse().ok()?;
    Some(mb.min(1 << 20) << 20)
}

/// Whether the kept-mip ceiling trim runs. `VICTORY_KEPT_MIPS_MB=off` disables
/// it entirely: the staging cache is kept by idle time alone, as before (the
/// rollback). Unset or a number: on (the ceiling is the new default).
fn kept_trim_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        !std::env::var("VICTORY_KEPT_MIPS_MB").is_ok_and(|v| v.trim().eq_ignore_ascii_case("off"))
    })
}

/// The card's budget as the target the kept-mip ceiling scales with; `None`
/// when the system reports no figures.
fn kept_target() -> Option<u64> {
    crate::host::host().and_then(|h| h.video_memory()).map(|[budget, ..]| budget)
}

/// What the card asks the texture heaps to free (N5): `used + reserve - target`,
/// with the free space `heaps - taken + going`. The target and reserve are a
/// sixteenth of the budget (the margin the layer keeps under it, between
/// 256 MiB and 1 GiB), as the reference does. With no figures, nothing is asked.
fn card_pressure() -> (u64, u64) {
    let Some([budget, used, ..]) = crate::host::host().and_then(|h| h.video_memory()) else {
        return (0, 0);
    };
    let margin = (budget / 16).max(256 << 20);
    let target = budget.saturating_sub(margin);
    let reserve = (budget / 16).clamp(256 << 20, 1 << 30);
    let asked = used.saturating_add(reserve).saturating_sub(target);
    let free = crate::pool::texture_room().saturating_add(going_bytes());
    (asked, free)
}

/// Oldest-first eviction of the kept cache (N5). `kept` is the droppable
/// entries, oldest first: (moment last used, bytes). Drops from the front
/// while the kept bytes exceed `limit` (`0`: nothing is kept) or the free
/// space is under `asked`; each drop adds its bytes to `free`. Returns how
/// many entries to drop and their bytes.
fn kept_evict(kept: &[(u64, u64)], limit: u64, asked: u64, free: u64) -> (usize, u64) {
    let mut total: u64 = kept.iter().map(|&(_, b)| b).sum();
    let mut free = free;
    let (mut n, mut dropped) = (0usize, 0u64);
    for &(_, bytes) in kept {
        if !(limit == 0 || total > limit || free < asked) {
            break;
        }
        total = total.saturating_sub(bytes);
        free = free.saturating_add(bytes);
        dropped += bytes;
        n += 1;
    }
    (n, dropped)
}

/// Bytes of staging let go in the last [`GOING_FRAMES`] frames: their memory
/// may not be free in the card's figures yet, so they count as free (as the
/// reference's `going` does), lest the valve ask for the same bytes again.
static GOING: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());
const GOING_FRAMES: u64 = 3;

fn going_add(bytes: u64) {
    let frame = crate::frame::current();
    GOING.lock().unwrap_or_else(|e| e.into_inner()).push((frame, bytes));
}

fn going_bytes() -> u64 {
    let frame = crate::frame::current();
    let mut going = GOING.lock().unwrap_or_else(|e| e.into_inner());
    going.retain(|&(at, _)| frame < at + GOING_FRAMES);
    going.iter().map(|&(_, b)| b).sum()
}

/// Applies [`kept_evict`] to the staging cache: the buffers no list holds
/// (`Arc::strong_count == 1`), oldest first, under the ceiling and the card's
/// ask. Updates the sweep's counters as the idle retain does.
fn trim_kept_staging(map: &mut HashMap<usize, Arc<Staging>>, went: &mut u64, bytes: &mut u64) {
    use std::sync::atomic::Ordering::Relaxed;
    let limit = kept_limit(kept_target(), kept_cap());
    let (asked, free) = card_pressure();
    let total: u64 = map
        .values()
        .filter(|s| Arc::strong_count(s) == 1)
        .map(|s| s.bytes)
        .sum();
    if !(limit == 0 || total > limit || free < asked) {
        return;
    }
    let mut kept: Vec<(u64, u64, usize)> = map
        .iter()
        .filter(|(_, s)| Arc::strong_count(s) == 1)
        .map(|(&at, s)| (s.used.load(Relaxed), s.bytes, at))
        .collect();
    kept.sort_unstable();
    let pairs: Vec<(u64, u64)> = kept.iter().map(|&(m, b, _)| (m, b)).collect();
    let (n, _) = kept_evict(&pairs, limit, asked, free);
    for &(_, _, at) in kept.iter().take(n) {
        if let Some(s) = map.remove(&at) {
            LET_GO[0].fetch_add(1, Relaxed);
            LET_GO[1].fetch_add(s.bytes, Relaxed);
            *went += 1;
            *bytes += s.bytes;
            going_add(s.bytes);
        }
    }
}

/// Textures the host GPU wrote by a copy or resolve: their contents are on
/// the host, not in title memory, which stays as it was.
static HOST_WRITTEN: std::sync::RwLock<
    Option<std::collections::HashSet<usize, std::hash::BuildHasherDefault<crate::host::AddressHash>>>,
> = std::sync::RwLock::new(None);
static HOST_WRITTEN_ANY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A host copy or resolve writes `resource`.
pub(crate) fn host_written(resource: This) {
    let new = {
        let mut set = HOST_WRITTEN.write().unwrap_or_else(|e| e.into_inner());
        let inserted = set.get_or_insert_with(Default::default).insert(resource as usize);
        HOST_WRITTEN_ANY.store(true, std::sync::atomic::Ordering::Release);
        inserted
    };
    // Diagnostics (run 177): where its title memory is, for placed views
    // the title reads that memory through ([`placed_in_host_written`]).
    if new && let Some((at, desc)) = crate::resource::texture_memory(resource) {
        // SAFETY: 56 bytes in the description's layout.
        let words = unsafe { std::ptr::from_ref(&desc).cast::<[u32; 14]>().read_unaligned() };
        let bytes = crate::resource::placed_bytes(&words).unwrap_or(0);
        if !at.is_null() && bytes > 0 {
            HOST_WRITTEN_AT
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(at as u64, (bytes, words[4], words[6], words[7], words[8], resource as usize));
        }
    }
}

/// The title memory of textures the host copied into, by address: bytes
/// and description words 4, 6, 7 and 8 (width, height, layers and levels,
/// format).
static HOST_WRITTEN_AT: Mutex<std::collections::BTreeMap<u64, (u64, u32, u32, u32, u32, usize)>> =
    Mutex::new(std::collections::BTreeMap::new());

/// The title texture the host copied into whose memory starts at `address`
/// and that is laid out as description words `desc` say (width, height,
/// layers and levels, a format of the same family): a view the title
/// places there reads what the copy wrote ([`crate::resource::texture_at`]).
pub(crate) fn host_written_like(address: u64, desc: &[u32; 14]) -> Option<This> {
    let map = HOST_WRITTEN_AT.lock().unwrap_or_else(|e| e.into_inner());
    let &(_, width, height, layers_levels, format, resource) = map.get(&address)?;
    let family = |f: u32| crate::resource::family(crate::resource::pc_format(f));
    (desc[5] == 0
        && (desc[4], desc[6], desc[7]) == (width, height, layers_levels)
        && family(desc[8]) == family(format))
    .then_some(resource as This)
}

/// Views made after the host copied into the texture at their memory, of
/// another block format (`crate::resource::texture_at`): by view, the
/// texture their levels are taken from at their first use ([`seed_pending`]).
/// Behind a `RwLock`: asked of every texture read on every recording
/// thread, written only when a view is seeded or forgotten.
static SEEDS: std::sync::RwLock<Option<HashMap<usize, usize>>> = std::sync::RwLock::new(None);

/// A title texture the host copied into at `address` whose levels a view
/// with description words `desc` can take: the same width, height and
/// layers, the same bytes per element or block, no fewer levels.
pub(crate) fn host_written_block_like(address: u64, desc: &[u32; 14]) -> Option<This> {
    let map = HOST_WRITTEN_AT.lock().unwrap_or_else(|e| e.into_inner());
    let &(_, width, height, layers_levels, format, resource) = map.get(&address)?;
    let block = |f: u32| crate::resource::element(crate::resource::pc_format(f));
    (desc[5] == 0
        && (desc[4], desc[6]) == (width, height)
        && desc[7] & 0xFFFF == layers_levels & 0xFFFF
        && (1..=layers_levels >> 16).contains(&(desc[7] >> 16))
        && block(desc[8]).is_some()
        && block(desc[8]) == block(format))
    .then_some(resource as This)
}

/// View resource `view` takes its levels from `source` at its first use, and
/// never from title memory (which the host's copies into `source` did not
/// reach).
pub(crate) fn seed_later(view: This, source: This) {
    SEEDS
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(HashMap::new)
        .insert(view as usize, source as usize);
    host_written(view);
    tracing::info!(view = ?view, source = ?source, "a view over a texture the host copied into takes its levels from it");
}

/// If `view` is waiting for its levels ([`seed_later`]): they are copied
/// now, through a buffer. Whether something was recorded.
#[allow(dead_code)]
pub(crate) fn seed_pending(list: &HostList, view: This) -> bool {
    let source = {
        let seeds = SEEDS.read().unwrap_or_else(|e| e.into_inner());
        let Some(waiting) = seeds.as_ref().filter(|s| !s.is_empty()) else { return false };
        match waiting.get(&(view as usize)) {
            Some(s) => *s as This,
            None => return false,
        }
    };
    let _ = SEEDS
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
        .map(|seeds| seeds.remove(&(view as usize)));
    const COPY_DEST: u32 = 0x400;
    const COPY_SOURCE: u32 = 0x800;
    crate::resource::want_level(view, 0);
    let (Some(to), Some(from), Some(host)) = (
        crate::resource::host_resource(view),
        crate::resource::host_resource(source),
        host(),
    ) else {
        return false;
    };
    // SAFETY: live textures.
    let (of_to, of_from) = unsafe { (to.GetDesc(), from.GetDesc()) };
    let layers = u32::from(of_to.DepthOrArraySize.max(1));
    let (levels_to, levels_from) = (u32::from(of_to.MipLevels.max(1)), u32::from(of_from.MipLevels.max(1)));
    let base = |r: This| crate::resource::made_copy(r).map_or(0, |c| c.base);
    let (base_to, base_from) = (base(view), base(source));
    let Some(shift) = base_to.checked_sub(base_from) else { return false };
    if levels_to + shift > levels_from || layers != u32::from(of_from.DepthOrArraySize.max(1)) {
        return false;
    }
    let mut parts = Vec::new();
    let mut at = 0u64;
    for layer in 0..layers {
        for level in 0..levels_to {
            let (mut a, mut b) = (
                D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(),
                D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(),
            );
            let (mut rows, mut total) = (0u32, 0u64);
            let (sf, st) = (level + shift + layer * levels_from, level + layer * levels_to);
            // SAFETY: plain queries of one subresource each.
            unsafe {
                host.device.GetCopyableFootprints(&of_from, sf, 1, 0, Some(&mut a), Some(&mut rows), None, Some(&mut total));
                host.device.GetCopyableFootprints(&of_to, st, 1, 0, Some(&mut b), None, None, None);
            }
            let (fa, fb) = (a.Footprint, b.Footprint);
            if (fa.Width, fa.Height, fa.Depth, fa.RowPitch) != (fb.Width, fb.Height, fb.Depth, fb.RowPitch) {
                return false;
            }
            at = at.next_multiple_of(512);
            a.Offset = at;
            b.Offset = at;
            parts.push((sf, st, a, b));
            at += u64::from(fa.RowPitch) * u64::from(rows) * u64::from(fa.Depth.max(1));
        }
    }
    let Some(buffer) = host.uav_buffer(at.max(512)) else { return false };
    list.keep(&buffer);
    crate::list::ensure_state(list, source, COPY_SOURCE);
    crate::list::ensure_state(list, view, COPY_DEST);
    let location = |r: &ID3D12Resource, kind: D3D12_TEXTURE_COPY_TYPE, any: D3D12_TEXTURE_COPY_LOCATION_0| {
        D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: a borrowed pointer the location never releases.
            pResource: unsafe { std::mem::transmute_copy(r) },
            Type: kind,
            Anonymous: any,
        }
    };
    // SAFETY: an open list; live resources in the states set above; the
    // buffer (common, promoted to a copy destination) holds every part.
    unsafe {
        for &(sf, _, a, _) in &parts {
            let into = location(
                &buffer,
                D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: a },
            );
            let out = location(
                from,
                D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: sf },
            );
            list.list.CopyTextureRegion(&into, 0, 0, 0, &out, None);
        }
        let barrier = crate::host::transition(&buffer, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE);
        list.list.ResourceBarrier(&[barrier]);
        for &(_, st, _, b) in &parts {
            let into = location(
                to,
                D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: st },
            );
            let out = location(
                &buffer,
                D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: b },
            );
            list.list.CopyTextureRegion(&into, 0, 0, 0, &out, None);
        }
    }
    true
}

/// A texture the title placed at `address` (description words `desc`) was
/// made: says so once if it lies in the memory of a texture the host
/// copied into ([`host_written`]). Its own host copy is filled from title
/// memory, which the copy never reached: the copied texels are on the
/// card in the other texture, where no shader that reads this view finds
/// them.
pub(crate) fn placed_in_host_written(address: u64, desc: &[u32; 14]) {
    let hit = {
        let map = HOST_WRITTEN_AT.lock().unwrap_or_else(|e| e.into_inner());
        map.range(..=address)
            .next_back()
            .filter(|(at, d)| address < **at + d.0)
            .map(|(at, d)| (*at, *d))
    };
    if let Some((at, (bytes, width, height, layers_levels, format, _))) = hit {
        static SAID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        if SAID.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 200 {
            tracing::warn!(
                view_address = format_args!("{address:#x}"),
                view_offset = address - at,
                view_width = desc[4],
                view_height = desc[6],
                view_layers_levels = format_args!("{:#x}", desc[7]),
                view_format = desc[8],
                copied_address = format_args!("{at:#x}"),
                copied_bytes = bytes,
                copied_width = width,
                copied_height = height,
                copied_layers_levels = format_args!("{layers_levels:#x}"),
                copied_format = format,
                "HERO LEAD: a placed texture view lies in the memory of a texture the host copied into: it is filled from title memory, which the copy never reached"
            );
        }
    }
}

/// Whether the host GPU wrote `resource` by a copy or resolve
/// ([`host_written`]): its host copy cannot be made again from title
/// memory.
pub(crate) fn host_wrote(resource: usize) -> bool {
    if !HOST_WRITTEN_ANY.load(std::sync::atomic::Ordering::Acquire) {
        return false;
    }
    HOST_WRITTEN
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|set| set.contains(&resource))
}

/// The title released a resource.
pub(crate) fn forget(resource: usize) {
    let mut map = STAGING.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(map) = map.as_mut() {
        map.remove(&resource);
    }
    if HOST_WRITTEN_ANY.load(std::sync::atomic::Ordering::Acquire) {
        let mut set = HOST_WRITTEN.write().unwrap_or_else(|e| e.into_inner());
        if let Some(set) = set.as_mut() {
            set.remove(&resource);
            HOST_WRITTEN_ANY.store(!set.is_empty(), std::sync::atomic::Ordering::Release);
        }
    }
    // Its memory may be given to other textures now (run 177: most of the
    // "HERO LEAD" lines were views in memory a released texture had held).
    HOST_WRITTEN_AT.lock().unwrap_or_else(|e| e.into_inner()).retain(|_, d| d.5 != resource);
    if let Some(seeds) = SEEDS.write().unwrap_or_else(|e| e.into_inner()).as_mut() {
        seeds.retain(|&view, source| view != resource && *source != resource);
    }
    let mut through = THROUGH.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(through) = through.as_mut() {
        through.remove(&resource);
    }
}

/// Whether `resource`'s host copy takes its contents from title memory:
/// a texture the host GPU does not render to or write.
pub(crate) fn title_written(texture: &ID3D12Resource) -> bool {
    const TARGET_DEPTH_UNORDERED: i32 = 0x7;
    // SAFETY: a live resource.
    unsafe { texture.GetDesc() }.Flags.0 & TARGET_DEPTH_UNORDERED == 0
}

/// Records, once per list, the copy of `resource`'s staging buffer into
/// its host copy, and the detiling that refreshes the staging buffer at
/// submission if the memory changed. Leaves the texture in the copy
/// destination state.
pub(crate) fn upload(list: &HostList, resource: This, _texture: &ID3D12Resource) {
    upload_from(list, resource, 0);
}

thread_local! {
    /// The thread records uploads for a draw that bakes from them.
    pub(crate) static BAKING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The thread records the upload of a texture picked by index, of which
    /// that many bytes were found mapped just now (`u64::MAX`: not asked).
    pub(crate) static PICKING: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// Whether a staging buffer made for one upload of a texture picked by index
/// is filled without asking the write watch and the guards
/// (`VICTORY_TEXTURE_ONCE=0`: with, as before). What they say is for the next
/// refresh, and there is none: the buffer goes with the upload. Asking guards
/// the texture's blocks (a change of protection, under the lock every other
/// refresh wants), and the title's next write there faults to open them.
fn once() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_ONCE").is_none_or(|v| v != "0"))
}

/// A 128-bit digest of `bytes`, to tell a texture's memory changed.
/// Uses a 4×256-bit AVX2 SIMD kernel (128 bytes/iteration) on x86-64 for
/// buffers ≥ 128 bytes, falling back to four scalar 128-bit folded lanes.
/// (Not cryptographic — blake3 took 0.27 ms/MB, four times the detiling it
/// was meant to spare; nobody crafts colliding textures.)
pub(crate) fn digest(bytes: &[u8]) -> Digest {
    #[cfg(target_arch = "x86_64")]
    if bytes.len() >= 128 && std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 support verified above.
        return unsafe { digest_avx2(bytes) };
    }
    digest_scalar(bytes)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn digest_avx2(bytes: &[u8]) -> Digest {
    use std::arch::x86_64::*;
    const K: [u64; 8] = [
        0xa076_1d64_78bd_642f,
        0xe703_7ed1_a0b4_28db,
        0x8ebc_6af0_9c88_c6e3,
        0x5899_65cc_7537_4cc3,
        0x1d8e_4e27_c47d_124f,
        0xeb44_acca_b455_d165,
        0x9e37_79b9_7f4a_7c15,
        0xc2b2_ae3d_27d4_eb4f,
    ];
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn mix(acc: __m256i, x: __m256i, p_lo: __m256i, p_hi: __m256i) -> __m256i {
        let d = _mm256_xor_si256(acc, x);
        let lo = _mm256_mul_epu32(d, p_lo);
        let hi = _mm256_mul_epu32(_mm256_srli_epi64::<32>(d), p_hi);
        let rot = _mm256_or_si256(_mm256_slli_epi64::<13>(acc), _mm256_srli_epi64::<51>(acc));
        let sum = _mm256_add_epi64(lo, _mm256_slli_epi64::<7>(hi));
        _mm256_xor_si256(_mm256_add_epi64(sum, x), rot)
    }

    let p_lo = _mm256_setr_epi64x(
        0x9e37_79b1_u64 as i64,
        0x85eb_ca77_u64 as i64,
        0xc2b2_ae3d_u64 as i64,
        0x27d4_eb2f_u64 as i64,
    );
    let p_hi = _mm256_setr_epi64x(
        0x1656_67b1_u64 as i64,
        0x94d0_49bb_u64 as i64,
        0xbf58_476d_u64 as i64,
        0xd1b5_4a35_u64 as i64,
    );
    let mut v0 = _mm256_setr_epi64x(K[0] as i64, K[1] as i64, K[2] as i64, K[3] as i64);
    let mut v1 = _mm256_setr_epi64x(K[4] as i64, K[5] as i64, K[6] as i64, K[7] as i64);
    let mut v2 = _mm256_setr_epi64x(K[1] as i64, K[3] as i64, K[5] as i64, K[7] as i64);
    let mut v3 = _mm256_setr_epi64x(K[0] as i64, K[2] as i64, K[4] as i64, K[6] as i64);

    let mut ptr = bytes.as_ptr();
    let mut left = bytes.len();
    while left >= 128 {
        // SAFETY: `left >= 128`, so all four unaligned 32-byte loads are in bounds.
        let (x0, x1, x2, x3) = unsafe {
            (
                _mm256_loadu_si256(ptr.cast()),
                _mm256_loadu_si256(ptr.add(32).cast()),
                _mm256_loadu_si256(ptr.add(64).cast()),
                _mm256_loadu_si256(ptr.add(96).cast()),
            )
        };
        // SAFETY: AVX2 enabled on caller.
        unsafe {
            v0 = mix(v0, x0, p_lo, p_hi);
            v1 = mix(v1, x1, p_lo, p_hi);
            v2 = mix(v2, x2, p_lo, p_hi);
            v3 = mix(v3, x3, p_lo, p_hi);
            ptr = ptr.add(128);
        }
        left -= 128;
    }
    if left > 0 {
        let mut tail = [0u8; 128];
        // SAFETY: `left < 128`, non-overlapping stack buffer.
        unsafe {
            std::ptr::copy_nonoverlapping(ptr, tail.as_mut_ptr(), left);
            let x0 = _mm256_loadu_si256(tail.as_ptr().cast());
            let x1 = _mm256_loadu_si256(tail.as_ptr().add(32).cast());
            let x2 = _mm256_loadu_si256(tail.as_ptr().add(64).cast());
            let x3 = _mm256_loadu_si256(tail.as_ptr().add(96).cast());
            v0 = mix(v0, x0, p_lo, p_hi);
            v1 = mix(v1, x1, p_lo, p_hi);
            v2 = mix(v2, x2, p_lo, p_hi);
            v3 = mix(v3, x3, p_lo, p_hi);
        }
    }
    let mut s = [0u64; 16];
    // SAFETY: `s` holds 16 u64s (128 bytes).
    unsafe {
        _mm256_storeu_si256(s.as_mut_ptr().cast(), v0);
        _mm256_storeu_si256(s.as_mut_ptr().add(4).cast(), v1);
        _mm256_storeu_si256(s.as_mut_ptr().add(8).cast(), v2);
        _mm256_storeu_si256(s.as_mut_ptr().add(12).cast(), v3);
    }
    let fold = |a: u64, b: u64| {
        let p = u128::from(a) * u128::from(b);
        p as u64 ^ (p >> 64) as u64
    };
    let len = bytes.len() as u64;
    let mut low = len ^ K[0];
    let mut high = len.rotate_left(31) ^ K[7];
    for (i, &w) in s.iter().enumerate() {
        low = fold(low ^ w, K[i & 7]).wrapping_add(w.rotate_left(((i * 7 + 11) & 63) as u32));
        high = fold(high ^ w.rotate_left(19), K[(i + 3) & 7]).wrapping_add(low.rotate_left(29));
    }
    Digest(u128::from(low) << 64 | u128::from(high))
}

fn digest_scalar(bytes: &[u8]) -> Digest {
    const K: [u64; 8] = [
        0xa076_1d64_78bd_642f,
        0xe703_7ed1_a0b4_28db,
        0x8ebc_6af0_9c88_c6e3,
        0x5899_65cc_7537_4cc3,
        0x1d8e_4e27_c47d_124f,
        0xeb44_acca_b455_d165,
        0x9e37_79b9_7f4a_7c15,
        0xc2b2_ae3d_27d4_eb4f,
    ];
    let fold = |a: u64, b: u64| {
        let p = u128::from(a) * u128::from(b);
        p as u64 ^ (p >> 64) as u64
    };
    let word = |b: &[u8]| {
        let mut w = [0; 8];
        w[..b.len()].copy_from_slice(b);
        u64::from_le_bytes(w)
    };
    let mut lanes = [K[0], K[1], K[2], K[3]];
    let mut step = |block: &[u8; 64]| {
        for (i, lane) in lanes.iter_mut().enumerate() {
            let a = word(&block[16 * i..16 * i + 8]);
            let b = word(&block[16 * i + 8..16 * i + 16]);
            // (What went in is added again: a product with a factor of zero
            // forgets neither the lane nor the block.)
            *lane = fold(a ^ K[4 + i], b ^ *lane).wrapping_add(a.rotate_left(23) ^ lane.rotate_left(41)) ^ b;
        }
    };
    let mut blocks = bytes.chunks_exact(64);
    for block in &mut blocks {
        step(block.try_into().unwrap_or(&[0; 64]));
    }
    let rest = blocks.remainder();
    let mut last = [0u8; 64];
    last[..rest.len()].copy_from_slice(rest);
    step(&last);
    let len = bytes.len() as u64;
    let low = fold(lanes[0] ^ K[1], lanes[1] ^ len) ^ fold(lanes[2] ^ K[3], lanes[3] ^ K[5]);
    let high = fold(lanes[0].rotate_left(32) ^ K[6], lanes[2] ^ len) ^ fold(lanes[1].rotate_left(32) ^ K[7], lanes[3] ^ K[2]);
    Digest(u128::from(low) << 64 | u128::from(high))
}

/// See [`digest`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Digest(u128);

/// Whether `list` has recorded [`upload_from`]'s upload of `resource`
/// from level `first` (or been asked to: see [`UPLOAD_STAGED`]).
pub(crate) fn upload_listed(list: &HostList, resource: This, first: u32) -> bool {
    let first = if crate::resource::held_only() { first } else { 0 };
    list.used(upload_key(resource, first))
}

/// The key [`upload_from`] asks `HostList::first_use` with.
fn upload_key(resource: This, first: u32) -> usize {
    1 << 63 | (resource as usize) << 4 | first as usize & 15
}

thread_local! {
    /// Set by [`upload_from`] when it found or made the texture's staging
    /// buffer (its upload is recorded or checked at submission): for a
    /// caller that must know the upload happened.
    pub(crate) static UPLOAD_STAGED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether [`upload_from`] asks the list whether it has seen the upload's key before it takes
/// [`HOST_WRITTEN`]'s lock (on by default; `VICTORY_THIN_SEEN_FIRST=0`: the lock first, as
/// before). Both orders return at once for a key the list has seen; this one spares the list
/// translators a global lookup on every read of a texture already handled in the list.
fn seen_first() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_THIN_SEEN_FIRST").is_none_or(|v| v != "0"))
}

/// [`upload`] of the levels from `first` on, the ones a view shows: of a
/// texture the title placed there may be no memory of the larger ones, and
/// what lies there is another texture's. (After victory-amd 4436f8f1.)
pub(crate) fn upload_from(list: &HostList, resource: This, first: u32) {
    let key_first = if crate::resource::held_only() { first } else { 0 };
    // (Seen in this list: nothing to do, whatever HOST_WRITTEN says; `list.used` asks without
    // marking, so the order below is unchanged for a key not seen yet.)
    if seen_first() && list.used(upload_key(resource, key_first)) {
        return;
    }
    // shortcut: a texture the host copied into keeps the host's contents
    // even if the title later writes its memory too.
    if host_wrote(resource as usize) {
        return;
    }
    let Some(copy) = crate::resource::host_copy(resource) else {
        return;
    };
    // Tiled (`on_demand`) textures stage all levels (`first = 0`) and map
    // tiles dynamically; non-tiled textures trim unmapped upper mips via
    // `held_only()`.
    let first = if crate::resource::held_only() && copy.tiled.is_none() { first } else { 0 };
    // Once a list for each first level; not again for one that the list's
    // upload of larger ones held too.
    if !list.first_use(upload_key(resource, key_first)) {
        return;
    }
    if first != key_first && !list.first_use(upload_key(resource, first)) {
        return;
    }
    if !list.first_use(resource as usize) && staged_from(resource) <= first {
        return;
    }
    let texture = &copy.texture;
    ahead::listed(&copy);
    let Some(staging) = staging(resource, &copy, first) else {
        return;
    };
    UPLOAD_STAGED.set(true);
    use std::sync::atomic::Ordering::Relaxed;
    let baking = BAKING.get();
    if baking {
        staging.exact.store(true, Relaxed);
    }
    let picking = PICKING.get();
    if picking.is_none() {
        // A draw samples it through a table: kept and checked from here on.
        staging.once.store(false, Relaxed);
    }
    staging.used.store(crate::host::moment(), Relaxed);
    // Levels on demand: a view of the texture now starts at another
    // level, or another texture now starts inside its span, with no byte
    // of its memory changed. The levels are judged anew: detiled again at
    // this list's submission, and uploaded by this list.
    if staging.on_demand && staging.judgement() != staging.judged() {
        staging.forget();
        staging.dirty.store(true, Relaxed);
    }
    // Levels on demand: the last upload left a held level without tiles
    // (the card had no room, or no heap could be had), and nothing else
    // would record an upload again until the title writes the texture: the
    // level stayed empty, the texture blurred or black. Asked again about
    // once a second, and only when the card has room; the staging buffer
    // still holds the level's bytes.
    if staging.on_demand {
        let since = staging.waiting.load(Relaxed);
        if since != 0 && crate::host::long_ago(since, 1000, 2) {
            if crate::resource::room_lately() {
                staging.waiting.store(0, Relaxed);
                staging.dirty.store(true, Relaxed);
                crate::tiles::STATS[10].fetch_add(1, Relaxed);
            } else {
                staging.waiting.store(crate::host::moment().max(1), Relaxed);
            }
        }
    }
    // The video decoder cycles CPU-written linear plane buffers. Keep a
    // dedicated per-list upload buffer through the list's GPU fence so
    // concurrent frames never overwrite each other or stall on staging hashes.
    if staging.movie_plane() {
        let (at, len) = staging.memory();
        let footprint = staging.footprints[0].Footprint;
        let pitch = footprint.RowPitch as usize;
        let bytes = pitch * staging.rows[0] as usize;
        if plane_same() && staging.uploaded.load(Relaxed) && staging.plane_unchanged() {
            let n = PLANES[1].fetch_add(1, Relaxed) + 1;
            PLANES[2].fetch_add(bytes as u64, Relaxed);
            if n == 1 || n.is_multiple_of(20_000) {
                tracing::info!(
                    left_out = n,
                    mb = PLANES[2].load(Relaxed) >> 20,
                    uploaded = PLANES[0].load(Relaxed),
                    "linear planes the CPU writes: uploads skipped as unchanged (VICTORY_PLANE_SAME=0 disables)"
                );
            }
            return;
        }
        PLANES[0].fetch_add(1, Relaxed);
        let plane = staging.clone();
        let Some(source) = list.plane_upload(bytes as u64, (at, len), move |dst| {
            fill_plane(&plane.layout, at, len, dst, bytes, pitch);
        }) else {
            once!("no upload buffer for a CPU-written movie plane");
            return;
        };
        record_upload(list, resource, texture, &staging, &source, 0);
        staging.uploaded.store(true, Relaxed);
        return;
    }
    // With `VICTORY_PRELUDE_UPLOADS=1` (or GPU detiling, whose compute
    // dispatch runs on the prelude right before the copy): whether to upload
    // is decided when the list is submitted, after the check that refreshes
    // the staging buffer, and the copy goes on the list's prelude
    // ([`PreludeUpload`]).
    if (prelude_uploads() && !baking) || staging.is_gpu() {
        if baking {
            staging.dirty.store(true, Relaxed);
        }
        if no_wait() && fill_unlocked() {
            let there = match picking {
                Some(there) if there != u64::MAX => there,
                _ => mapped_bytes(staging.memory, staging.read),
            };
            staging.expected.store(there, Relaxed);
        }
        let on_demand = if staging.on_demand { crate::resource::host_tiled(resource) } else { None };
        list.defer_prelude_upload(PreludeUpload {
            staging,
            copy,
            on_demand,
            resource: resource as usize,
        });
        return;
    }
    // The host texture has the staging buffer's contents: only the check
    // at submission is left, and what it finds changed the next list that
    // samples the texture uploads (a frame late where every list of the
    // frame was recorded before that check). During a one-shot bake we
    // always record the copy so any change found at submission lands in
    // VRAM before the bake draw executes.
    if !baking && staging.uploaded.load(Relaxed) && !staging.dirty.load(Relaxed) {
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::TexSkipped, 1);
        list.defer_texture(staging);
        return;
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(crate::copystat::C::TexUploads, 1);
    if no_wait() && fill_unlocked() {
        let there = match picking {
            Some(there) if there != u64::MAX => there,
            _ => mapped_bytes(staging.memory, staging.read),
        };
        staging.expected.store(there, Relaxed);
    }
    record_upload(list, resource, texture, &staging, staging.copy_source(), staging.copy_base());
    // When the list is submitted, its copy takes what the staging buffer
    // holds by then: noted before the check below, which sets `dirty`
    // again if it detiles (the next list then uploads once more).
    {
        let staging = staging.clone();
        list.defer_host(move || {
            staging.uploaded.store(true, Relaxed);
            staging.dirty.store(false, Relaxed);
        });
    }
    // A host copy that took the place of one with fewer levels: the slots
    // that show that one are made again once this upload has run.
    if staging.first == staging.level0 && copy.grown.swap(false, Relaxed) {
        let start = staging.memory as u64;
        list.defer_host(move || crate::descriptor::host::levels_changed_after(start));
    }
    let noted = staging.clone();
    // Levels on demand (`crate::tiles`): after the check below, in the
    // order of this list's steps, and before the list is executed, the
    // levels the staging buffer holds as the title's are given the card's
    // memory if they have none. The list copies every level, so each one
    // given here is written whole by it (the rest are copies into no
    // memory, which the card drops).
    let on_demand = if staging.on_demand { crate::resource::host_tiled(resource) } else { None };
    let Some(on_demand) = on_demand else {
        // Once per submission however many of its lists sample the texture.
        list.defer_texture(staging);
        // Then what the list's copy puts in the host copy is known.
        list.defer_host(move || noted.note_held());
        return;
    };
    list.defer_texture_ready(staging.clone());
    list.defer_host(move || {
        let waiting = on_demand.uploaded(staging.detiled.load(Relaxed), staging.memory as u64);
        staging.waiting.store(if waiting { crate::host::moment().max(1) } else { 0 }, Relaxed);
        // A texture picked by index has no staging buffer after this
        // upload: its slots are made due again by the texture pass.
        if waiting {
            crate::descriptor::host::levels_waiting(staging.memory as u64);
        }
    });
}

/// Whether title textures that lists sample are uploaded on each list's
/// prelude at submission, when the check that refreshes the staging buffer
/// has run (`VICTORY_PRELUDE_UPLOADS=1`; off by default).
pub(crate) fn prelude_uploads() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PRELUDE_UPLOADS").is_some_and(|v| v == "1"))
}

fn claim_upload(
    uploaded: &std::sync::atomic::AtomicBool,
    dirty: &std::sync::atomic::AtomicBool,
) -> Option<bool> {
    use std::sync::atomic::Ordering::AcqRel;
    let was_uploaded = uploaded.swap(true, AcqRel);
    let was_dirty = dirty.swap(false, AcqRel);
    (!was_uploaded || was_dirty).then_some(!was_uploaded)
}

/// `VICTORY_PRELUDE_RECHECK=0`: a prelude upload is not checked again at
/// submission for a host write made after its list was recorded (as before).
fn prelude_recheck() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PRELUDE_RECHECK").is_none_or(|v| v != "0"))
}

/// A title texture a list samples, its upload decided at the list's
/// submission ([`prelude_uploads`]).
#[derive(Clone)]
pub(crate) struct PreludeUpload {
    staging: Arc<Staging>,
    pub(crate) copy: Arc<crate::resource::HostTexture>,
    on_demand: Option<crate::resource::OnDemand>,
    /// The title's texture, for the check at submission that the host has
    /// not written it since the list was recorded ([`host_written`]).
    resource: usize,
}

impl PreludeUpload {
    pub(crate) fn staging(&self) -> Arc<Staging> {
        self.staging.clone()
    }

    pub(crate) fn finish_refresh(&self) -> Option<bool> {
        use std::sync::atomic::Ordering::Relaxed;
        if prelude_recheck() && host_wrote(self.resource) {
            static SKIPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = SKIPPED.fetch_add(1, Relaxed) + 1;
            if n <= 8 || n.is_power_of_two() {
                // SAFETY: a live texture.
                let desc = unsafe { self.copy.texture.GetDesc() };
                tracing::warn!(
                    n,
                    resource = format_args!("{:#x}", self.resource),
                    width = desc.Width,
                    height = desc.Height,
                    format = desc.Format.0,
                    "prelude upload left out: the host wrote the texture after the list that samples it was recorded"
                );
            }
            return None;
        }
        let Some(first_upload) = claim_upload(&self.staging.uploaded, &self.staging.dirty) else {
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::TexSkipped, 1);
            return None;
        };
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::TexUploads, 1);
        if self.staging.first == self.staging.level0 && self.copy.grown.swap(false, Relaxed) {
            crate::descriptor::host::levels_changed_after(self.staging.memory as u64);
        }
        match &self.on_demand {
            Some(on_demand) => {
                let waiting = on_demand.uploaded(self.staging.detiled.load(Relaxed), self.staging.memory as u64);
                self.staging.waiting.store(if waiting { crate::host::moment().max(1) } else { 0 }, Relaxed);
                if waiting {
                    crate::descriptor::host::levels_waiting(self.staging.memory as u64);
                }
            }
            None => self.staging.note_held(),
        }
        Some(first_upload)
    }

    pub(crate) fn record(&self, list: &ID3D12GraphicsCommandList) {
        self.staging.record_detile(list, 0);
        let texture = &self.copy.texture;
        for (i, footprint) in self.staging.footprints.iter().enumerate() {
            let to = D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: a borrowed pointer the location never releases.
                pResource: unsafe { std::mem::transmute_copy(texture) },
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    SubresourceIndex: self.staging.first - self.staging.level0 + i as u32,
                },
            };
            let from = D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: as above.
                pResource: unsafe { std::mem::transmute_copy(self.staging.copy_source()) },
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: self.staging.copy_base() + footprint.Offset,
                        ..*footprint
                    },
                },
            };
            // SAFETY: an open list; both locations name live resources.
            unsafe { list.CopyTextureRegion(&to, 0, 0, 0, &from, None) };
        }
    }
}

fn record_upload(
    list: &HostList,
    resource: This,
    texture: &ID3D12Resource,
    staging: &Staging,
    source: &ID3D12Resource,
    base: u64,
) {
    use std::sync::atomic::Ordering::Relaxed;
    const COPY_DEST: u32 = 0x400;
    // A texture cut from a block may lie where another did: what the card
    // holds of that one is done with before the first upload into this one.
    // (Not one of its own: no barrier of that kind is allowed on it.)
    if crate::pool::on() && !staging.uploaded.load(Relaxed) && crate::pool::in_block(texture) {
        let aliasing = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_ALIASING,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Aliasing: std::mem::ManuallyDrop::new(D3D12_RESOURCE_ALIASING_BARRIER {
                    pResourceBefore: std::mem::ManuallyDrop::new(None),
                    // SAFETY: a borrowed pointer the barrier never releases.
                    pResourceAfter: unsafe { std::mem::transmute_copy(texture) },
                }),
            },
        };
        // SAFETY: an open list and a live texture.
        unsafe { list.list.ResourceBarrier(&[aliasing]) };
    }
    crate::list::ensure_state(list, resource, COPY_DEST);
    // The staging/plane upload buffer lives until the list is reset.
    for (i, footprint) in staging.footprints.iter().enumerate() {
        #[cfg(feature = "diagnostics")]
        {
            let f = footprint.Footprint;
            // SAFETY: live resources.
            let (gpu, d) = unsafe { (source.GetGPUVirtualAddress(), texture.GetDesc()) };
            let len = u64::from(f.RowPitch) * u64::from(staging.rows[i]) * u64::from(f.Depth);
            list.note_read(
                || {
                    format!(
                        "texture upload {resource:?} ({}x{}x{} f{} mips {}) sub {i} of {} from staging {gpu:#x}+{:#x}: offset {:#x} {}x{}x{} pitch {}",
                        d.Width,
                        d.Height,
                        d.DepthOrArraySize,
                        d.Format.0,
                        d.MipLevels,
                        staging.footprints.len(),
                        staging.size,
                        base + footprint.Offset,
                        f.Width,
                        f.Height,
                        f.Depth,
                        f.RowPitch
                    )
                },
                (gpu + base + footprint.Offset, len),
            );
        }
        let to = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: a borrowed pointer the location never releases.
            pResource: unsafe { std::mem::transmute_copy(texture) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: staging.first - staging.level0 + i as u32,
            },
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: as above.
            pResource: unsafe { std::mem::transmute_copy(source) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: base + footprint.Offset,
                    ..*footprint
                },
            },
        };
        // SAFETY: an open list; both locations name live resources.
        unsafe { list.list.CopyTextureRegion(&to, 0, 0, 0, &from, None) };
    }
}

fn fill_plane(
    layout: &victory_formats::texture::Layout,
    at: usize,
    len: usize,
    dst: usize,
    bytes: usize,
    pitch: usize,
) {
    // SAFETY: the list owns this full upload allocation until its GPU work completes.
    let out = unsafe { std::slice::from_raw_parts_mut(dst as *mut u8, bytes) };
    let mip = &layout.mips[0];
    let straight = mip.offset == 0
        && mip.pitch as usize * layout.desc.element_bytes as usize == pitch
        && bytes <= len;
    // First without the runtime's lock on its mappings: a read that has every
    // page reads the plane's bytes safely, and one that misses a page fails and
    // retries below with the mapping lock held. Avoids submitting-thread waits
    // behind XMemMapPhysicalPages. `VICTORY_PLANE_PIN=1`: always take the lock first.
    static PIN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*PIN.get_or_init(|| std::env::var_os("VICTORY_PLANE_PIN").is_some_and(|v| v == "1")) {
        let read = if straight {
            crate::host::read_into(at as *const _, out)
        } else {
            with_read(len, |read| {
                crate::host::read_into(at as *const _, read)
                    && layout.detile(read, 0, 0, out, pitch, bytes).is_ok()
            })
        };
        if read {
            return;
        }
    }
    let _pin = crate::watch::title_memory_reading();
    if straight && crate::host::read_into(at as *const _, out) {
        return;
    }
    with_read(len, |read| {
        crate::host::copy_mapped(read.as_mut_ptr(), at as *const u8, len, false);
        if let Err(error) = layout.detile(read, 0, 0, out, pitch, bytes) {
            out.fill(0);
            once!("could not copy the linear plane into the list's upload buffer: {error:?}");
        }
    });
}

/// Levels on demand: the levels a list claimed for its zeros
/// (`crate::tiles::Tiled::claim`), held by the list's submission-time
/// step. A list that is reset without having been submitted gives the
/// claim up, or the next list that writes those levels would send no zeros
/// and what its write does not cover would be what the tiles' last owner
/// left.
struct Claimed {
    on_demand: crate::resource::OnDemand,
    fresh: u32,
    ran: std::sync::atomic::AtomicBool,
}

impl Drop for Claimed {
    fn drop(&mut self) {
        if self.fresh != 0
            && !*self.ran.get_mut()
            && let Some(tiled) = self.on_demand.tiled()
        {
            tiled.unclaim(self.fresh);
        }
    }
}

/// Records copies of zeros into every subresource of `texture`, which is in
/// the copy destination state.
pub(crate) fn zeros(list: &HostList, host: &crate::host::Host, texture: &ID3D12Resource) {
    // SAFETY: a live resource.
    let d = unsafe { texture.GetDesc() };
    let layers = if d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D { 1 } else { u32::from(d.DepthOrArraySize) };
    let count = u32::from(d.MipLevels) * layers;
    let mut footprints = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); count as usize];
    let mut rows = vec![0u32; count as usize];
    let mut bytes = 0u64;
    // SAFETY: outputs for `count` subresources.
    unsafe {
        host.device.GetCopyableFootprints(
            &d,
            0,
            count,
            0,
            Some(footprints.as_mut_ptr()),
            Some(rows.as_mut_ptr()),
            None,
            Some(&mut bytes),
        );
    }
    if bytes == 0 || bytes == u64::MAX {
        return;
    }
    let most = footprints
        .iter()
        .zip(&rows)
        .map(|(f, &rows)| u64::from(f.Footprint.RowPitch) * u64::from(rows) * u64::from(f.Footprint.Depth))
        .max()
        .unwrap_or(0);
    let buffer = match shared_zeros(host, most) {
        Some(buffer) => {
            // Each subresource reads the same zeros from the start.
            for footprint in &mut footprints {
                footprint.Offset = 0;
            }
            buffer
        }
        None => {
            let Some((buffer, data)) = list.upload(host, bytes) else {
                return;
            };
            // SAFETY: a mapped buffer of `bytes` bytes, just made.
            unsafe { std::ptr::write_bytes(data, 0, bytes as usize) };
            buffer
        }
    };
    for (i, footprint) in footprints.iter().enumerate() {
        let to = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: a borrowed pointer the location never releases.
            pResource: unsafe { std::mem::transmute_copy(texture) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: i as u32 },
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: as above; the list holds an upload buffer until it is
            // reset, and the shared zeros are never let go.
            pResource: unsafe { std::mem::transmute_copy(&buffer) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: *footprint },
        };
        // SAFETY: an open list; both locations name live resources.
        unsafe { list.list.CopyTextureRegion(&to, 0, 0, 0, &from, None) };
    }
}

/// A buffer of at least `size` bytes of zeros in card memory, which every
/// [`zeros`] copy reads and nothing writes; `None` past 256 MB or with
/// `VICTORY_SHARED_ZEROS=0`. The buffer grows by powers of two; one outgrown
/// stays, as a list recorded with it may not have run.
fn shared_zeros(host: &crate::host::Host, size: u64) -> Option<ID3D12Resource> {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_SHARED_ZEROS").is_none_or(|v| v != "0")) || size > 256 << 20 {
        return None;
    }
    static ZEROS: Mutex<(Option<(ID3D12Resource, u64)>, Vec<ID3D12Resource>)> = Mutex::new((None, Vec::new()));
    let mut zeros = ZEROS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((buffer, len)) = &zeros.0
        && *len >= size
    {
        return Some(buffer.clone());
    }
    let len = size.next_power_of_two().max(4 << 20);
    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: len,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut buffer: Option<ID3D12Resource> = None;
    // SAFETY: plain creation; memory made without CREATE_NOT_ZEROED holds zeros.
    let made = unsafe {
        host.device
            .CreateCommittedResource(
                &heap,
                crate::host::not_resident(),
                &desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut buffer,
            )
            .and_then(|()| crate::host::resident(&host.device, buffer.as_ref().ok_or_else(windows::core::Error::empty)?))
    };
    let buffer = match made {
        Ok(()) => buffer?,
        Err(e) => {
            tracing::warn!(error = %e, len, "no buffer of zeros");
            return None;
        }
    };
    crate::host::name(&buffer, || format!("zeros {len:#x}"));
    if let Some((outgrown, _)) = zeros.0.take() {
        zeros.1.push(outgrown);
    }
    zeros.0 = Some((buffer.clone(), len));
    Some(buffer)
}

/// Levels on demand (`crate::tiles`): the card itself is about to write
/// title texture `resource` in `list` (a copy or a resolve into level
/// `level`, or into every level). If its host copy `texture` was made
/// without memory, the levels written get theirs when the list is
/// submitted, ahead of it on the queue; the ones that have none yet are
/// first written with zeros, here in the same list, so that what the
/// card's write does not cover is not what the tiles' last owner left.
/// To be called before the list is brought to the state of that write.
/// shortcut: two lists that write the same new level, submitted in the
/// other order than recorded, lose the first one's write under the zeros
/// of the other; so does an upload recorded and not yet submitted.
pub(crate) fn card_writes(list: &HostList, resource: This, texture: &ID3D12Resource, level: Option<u32>) {
    let Some(on_demand) = crate::resource::host_tiled(resource) else {
        return;
    };
    let Some(tiled) = on_demand.tiled() else {
        return;
    };
    let levels = match level {
        Some(level) => tiled.with_level(level),
        None => tiled.every_level(),
    };
    if levels == 0 {
        return;
    }
    let fresh = tiled.claim(levels);
    // Of them, the ones whose zeros could not be recorded.
    let mut unzeroed = if host().is_none() { fresh } else { 0 };
    if fresh != 0
        && let Some(host) = host()
    {
        const COPY_DEST: u32 = 0x400;
        crate::list::ensure_state(list, resource, COPY_DEST);
        // SAFETY: a live resource.
        let d = unsafe { texture.GetDesc() };
        for level in (0..u32::from(d.MipLevels).min(32)).filter(|&level| fresh & (1u32 << level) != 0) {
            let mut footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
            let mut bytes = 0u64;
            // SAFETY: outputs for one subresource.
            unsafe {
                host.device
                    .GetCopyableFootprints(&d, level, 1, 0, Some(&mut footprint), None, None, Some(&mut bytes));
            }
            let made = shared_zeros(host, bytes).or_else(|| {
                let (buffer, data) = list.upload(host, bytes)?;
                // SAFETY: a mapped buffer of `bytes` bytes, just made.
                unsafe { std::ptr::write_bytes(data, 0, bytes as usize) };
                Some(buffer)
            });
            let Some(buffer) = made else {
                // (With the levels that share its tiles, if it is one of
                // the small ones.)
                unzeroed |= tiled.with_level(level);
                continue;
            };
            let to = D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: a borrowed pointer the location never releases.
                pResource: unsafe { std::mem::transmute_copy(texture) },
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: level },
            };
            let from = D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: as above; as in [`zeros`].
                pResource: unsafe { std::mem::transmute_copy(&buffer) },
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
            };
            // SAFETY: an open list; both locations name live resources.
            unsafe { list.list.CopyTextureRegion(&to, 0, 0, 0, &from, None) };
        }
    }
    // A new level without its zeros gets no tiles from this list: the
    // card's write into it is lost (the level reads zeros, as before the
    // write), which is less wrong than a part write over what the tiles'
    // last owner left. The next list that writes it claims it again.
    unzeroed &= fresh;
    if unzeroed != 0 {
        tiled.unclaim(unzeroed);
    }
    let levels = levels & !unzeroed;
    if levels == 0 {
        return;
    }
    let memory = crate::resource::texture_memory(resource).map_or(0, |(memory, _)| memory as u64);
    let step = Claimed {
        on_demand,
        fresh: fresh & !unzeroed,
        ran: std::sync::atomic::AtomicBool::new(false),
    };
    list.defer_host(move || {
        step.ran.store(true, std::sync::atomic::Ordering::Relaxed);
        step.on_demand.card_wrote(levels, memory);
    });
}

impl Staging {
    /// Levels on demand: what says, beside the mapping, which levels of
    /// the texture are the title's now. First the lowest level a live view
    /// of the texture shows (0 without a view that says): the title's own
    /// word, a texture it holds from level 3 on is viewed from level 3.
    /// Then where the next texture placed in this one's span starts, in
    /// bytes from this one's start (`u64::MAX`: none does): for a texture
    /// viewed from level 0 although a neighbour sits where its large
    /// levels would be.
    fn judgement(&self) -> [u64; 2] {
        let start = self.memory as u64;
        let first = crate::descriptor::host::first_viewed(start).map_or(0, u64::from);
        let limit = crate::descriptor::host::next_start(start, start.saturating_add(self.layout.size))
            .map_or(u64::MAX, |at| at - start);
        [first, limit]
    }

    /// What [`Staging::judgement`] said at the last detiling.
    fn judged(&self) -> [u64; 2] {
        use std::sync::atomic::Ordering::Relaxed;
        [self.judged[0].load(Relaxed), self.judged[1].load(Relaxed)]
    }

    /// Levels on demand: the levels that are the title's now, a bit a
    /// level. A level is held if no view starts above it, its bytes end
    /// before the next texture starts, and all of them are mapped. The
    /// smallest levels share the texture's first block and are held
    /// together. (The console layout: that block first, then the other
    /// levels from the smallest up, level 0 last:
    /// `victory_formats::texture::Layout`.) A texture this cannot tell
    /// the levels of holds them all.
    fn held_levels(&self, [first, limit]: [u64; 2]) -> u32 {
        let mips = &self.layout.mips;
        if self.layout.slices != 1 || mips.is_empty() || mips.len() > 32 {
            return u32::MAX;
        }
        let tail = (self.layout.first_tail_mip as usize).min(mips.len());
        let there = |from: u64, to: u64| {
            to > from && to <= limit && committed(self.memory.wrapping_add(from as usize), (to - from) as usize)
        };
        let mut held = 0u32;
        for (level, m) in mips.iter().enumerate().take(tail) {
            let end = if level == 0 { self.layout.slice_size } else { mips[level - 1].offset };
            if level as u64 >= first && there(m.offset, end) {
                held |= 1 << level;
            }
        }
        if tail < mips.len() && there(0, self.layout.alignment.min(self.layout.slice_size)) {
            for level in tail..mips.len() {
                if level as u64 >= first {
                    held |= 1 << level;
                }
            }
        }
        held
    }

    /// Forgets what the staging buffer was last filled from: the next
    /// refresh detiles anew, whether the memory changed or not.
    fn forget(&self) {
        *self.last.lock().unwrap_or_else(|e| e.into_inner()) = Last::default();
    }

    /// The title memory the texture is read from: address and bytes.
    pub(crate) fn memory(&self) -> (usize, usize) {
        (self.memory as usize, self.read)
    }

    /// The title's level and the array slice of the staging buffer's part
    /// `i`.
    fn part(&self, i: usize) -> (u32, u32) {
        let mips = self.mips - self.first;
        (self.first + i as u32 % mips, i as u32 / mips)
    }

    /// The host copy holds what the staging buffer was filled from
    /// ([`unchanged`]).
    fn note_held(&self) {
        let hash = self.last.lock().unwrap_or_else(|e| e.into_inner()).hash;
        *self.holds.lock().unwrap_or_else(|e| e.into_inner()) = hash.map(|hash| (self.first, hash));
    }

    /// Detiles the texture memory into the staging buffer if it changed
    /// since the last time (and is mapped at all).
    pub(crate) fn refresh(&self) {
        use std::sync::atomic::Ordering::Relaxed;
        let started = std::time::Instant::now();
        let _texture = crate::timeline::span("a texture's refresh");
        let read = self.refresh_now();
        let preparing = &crate::host::PREPARING;
        preparing[2].fetch_add(started.elapsed().as_micros() as u64, Relaxed);
        preparing[3].fetch_add(read as u64, Relaxed);
    }

    fn movie_plane(&self) -> bool {
        use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8_UNORM;
        let desc = &self.layout.desc;
        !self.on_demand
            && desc.dimension == victory_formats::texture::Dimension::Tex2d
            && desc.swizzle.0 == 0
            && desc.depth == 1
            && desc.mips == 1
            && desc.samples == 1
            && self.footprints.len() == 1
            && self.footprints[0].Offset == 0
            && self.footprints[0].Footprint.Format == DXGI_FORMAT_R8_UNORM
    }

    /// Whether a linear plane's memory ([`Staging::movie_plane`]) matches the
    /// digest from an earlier frame ([`plane_same`]).
    fn plane_unchanged(&self) -> bool {
        let frame = crate::frame::current();
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        last.plane_step(frame, || {
            let (at, len) = self.memory();
            with_title(at as *const u8, len, digest)
        })
    }

    /// Returns the bytes of title memory read.
    fn refresh_now(&self) -> usize {
        let whole = std::time::Instant::now();
        let read = self.refresh_timed();
        REFRESH_WAITS[3].fetch_add(whole.elapsed().as_micros() as u64, std::sync::atomic::Ordering::Relaxed);
        read
    }

    fn refresh_timed(&self) -> usize {
        let size = self.read;
        let start = self.memory as usize;
        let mut last = waited(0, || self.last.lock().unwrap_or_else(|e| e.into_inner()));
        let last = &mut *last;
        let exact = self.exact.swap(false, std::sync::atomic::Ordering::Relaxed);
        let alone = self.once.load(std::sync::atomic::Ordering::Relaxed);
        if detile_count() {
            WRITTEN_SHARE.set(None);
        }
        if alone && !exact && last.hash.is_some() {
            return 0;
        }
        // `VICTORY_TEXTURE_ONE_QUERY=0`: the write watch is asked first and the guards after, each
        // with a list of its own, as before (on by default: one query answers both).
        static ONE_QUERY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let one_query = *ONE_QUERY.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_ONE_QUERY").is_none_or(|v| v != "0"));
        if !one_query && !alone && let Some((now, written)) = waited(1, || crate::watch::writes(start, start + size, false)) {
            if !exact && last.asked != 0 && written.iter().all(|&(_, w)| w <= last.asked) {
                return 0;
            }
            last.asked = now;
            // Read through the copy, which stands unmapped pages: memory of
            // big pools is too slow to ask page by page.
            with_read(size, |read| {
                crate::host::copy_mapped(read.as_mut_ptr(), self.memory, size, false);
                self.detile(read);
            });
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::TexWatched, size as u64);
            return size;
        }
        // View memory has no write-watch, and a texture there was hashed
        // whole at every check: 229 MB and 51 ms a frame in a gameplay view
        // where two textures change (run 58). It is guarded now, as buffers
        // in view memory are: a write of the title's to it faults once and
        // is noted, a mapping is announced by the runtime. While neither
        // happened the texture is as it was. What the guard cannot see (a
        // write to the same pages through another view) is still found by
        // the hash, which is taken on its turn (every 8th frame at first,
        // backing off up to `VICTORY_TEXTURE_TURN_MAX`), by the texture's
        // address, so the textures take turns.
        // `VICTORY_TEXTURE_GUARD=0` hashes at every check, as before.
        static GUARD: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let allow_guard = *GUARD.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_GUARD").is_none_or(|v| v != "0"));
        // The guard saw no write: a change the hash finds came another way.
        let mut blind = false;
        // The guard saw a write since the last check (for `VICTORY_PARTIAL_WRITTEN`).
        let mut seen = false;
        // `VICTORY_TEXTURE_PARTIAL`: the asking after which the pages to read
        // again were written (set below for a guarded texture with a named
        // write and a complete staging buffer).
        let mut partial_since: Option<u64> = None;
        let mut guard_frame = 0u64;
        let asked = last.asked;
        if !alone
            && let Some((now, any_written, guarded)) = if one_query {
                waited(1, || crate::watch::any_write_since(start, start + size, asked, allow_guard))
            } else if allow_guard {
                waited(1, || crate::watch::writes(start, start + size, true))
                    .map(|(now, written)| (now, !(asked != 0 && written.iter().all(|&(_, w)| w <= asked)), true))
            } else {
                None
            }
        {
            if detile_count() && any_written {
                WRITTEN_SHARE.set(Some(crate::watch::pages_written_after(start, start + size, asked)));
            }
            if !guarded {
                if !exact && !any_written {
                    return 0;
                }
                last.asked = now;
                // Read through the copy, which stands unmapped pages: memory of
                // big pools is too slow to ask page by page.
                with_read(size, |read| {
                    crate::host::copy_mapped(read.as_mut_ptr(), self.memory, size, false);
                    self.detile(read);
                });
                #[cfg(feature = "diagnostics")]
                crate::copystat::add(crate::copystat::C::TexWatched, size as u64);
                return size;
            }
            let unwritten = !any_written;
            if partial()
                && any_written
                && !exact
                && asked != 0
                && self.complete.load(std::sync::atomic::Ordering::Relaxed)
            {
                partial_since = Some(asked);
            }
            last.asked = now;
            let frame = crate::frame::current();
            let turn = turn_due(frame, start, last.turn_shift);
            guard_frame = frame;
            // A texture starts hot: one written that way from its first
            // frames on changes before the hash has ever caught it.
            if last.hot_until == 0 {
                last.hot_until = frame + HOT_FRAMES;
            }
            let hot = hot_textures() && frame < last.hot_until;
            if !exact && unwritten && !should_blind_hash(frame, turn, hot, last.blind_frame) {
                return 0;
            }
            // Read on its turn alone: the next turn comes later, unless this one finds a change
            // (`found_blind` takes it back to the first interval).
            if !exact && unwritten && turn && !hot {
                last.turn_shift = turn_backed_off(last.turn_shift, turn_max());
            }
            blind = unwritten;
            seen = !unwritten && partial_written();
        }
        // A change the guard did not see: hashed at every check for a while.
        let found_blind = |last: &mut Last| {
            if blind {
                last.turn_shift = TURN_FIRST;
                last.blind_frame = 0;
                if hot_textures() {
                    last.hot_until = crate::frame::current() + HOT_FRAMES;
                    #[cfg(feature = "diagnostics")]
                    crate::copystat::add(crate::copystat::C::TexHot, 1);
                }
            }
        };
        let note_blind_unchanged = |last: &mut Last| {
            if blind {
                last.blind_frame = guard_frame.saturating_add(1);
            }
        };
        // From here on the texture's memory may be read in place. Held until
        // that read is done: the runtime changes what title memory shows
        // only with this taken alone, so what `committed` finds mapped
        // stays mapped (see `crate::watch::title_memory_reading`; without
        // it a page went between the asking and the read in runs 71 and
        // 74).
        let _mapped = if no_wait() && !exact {
            // Not waited for: while the runtime remaps title memory the
            // texture is read through the kernel instead, whole or not at
            // all (`no_wait`).
            let Some(mapped) = crate::watch::title_memory_reading_now() else {
                let (bytes, changed) = self.refresh_unlocked(last, size);
                if bytes > 0 {
                    if changed {
                        found_blind(last);
                    } else {
                        note_blind_unchanged(last);
                    }
                }
                return bytes;
            };
            mapped
        } else if exact && exact_unlocked() {
            match crate::watch::title_memory_reading_now() {
                Some(mapped) => mapped,
                None => match self.refresh_exact_unlocked(last, size) {
                    Some(changed) => {
                        if changed {
                            found_blind(last);
                        }
                        return size;
                    }
                    None => waited(2, crate::watch::title_memory_reading),
                },
            }
        } else {
            waited(2, crate::watch::title_memory_reading)
        };
        if !committed(self.memory, size) {
            // Partly mapped: a streamed texture with only some mips' pages
            // there, the usual state while it streams in. Read through the
            // copy, which stands unmapped pages (zeros), and upload what
            // is there; nothing at all mapped changes nothing.
            // shortcut: read again at most every 30 frames while the guards
            // see no write ([`partial_due`]): a change they miss shows up
            // to 30 frames late.
            let frame = crate::frame::current();
            if !exact && !partial_due(last.partial, frame, seen) {
                if seen {
                    // Read in the next frame: the write is not forgotten.
                    last.asked = 0;
                }
                return 0;
            }
            last.partial = Some(frame);
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::TexHashed, size as u64);
            let changed = with_read(size, |read| {
                crate::host::copy_mapped(read.as_mut_ptr(), self.memory, size, false);
                let hash = digest(read);
                if last.hash == Some(hash) {
                    return false;
                }
                last.hash = Some(hash);
                if read.iter().all(|&b| b == 0) {
                    return false;
                }
                self.detile(read);
                true
            });
            #[cfg(feature = "diagnostics")]
            if changed {
                crate::copystat::add(crate::copystat::C::TexChanged, size as u64);
            }
            if changed {
                found_blind(last);
            } else {
                note_blind_unchanged(last);
            }
            return size;
        }
        // (A texture with pages in views the runtime keeps in its books
        // alone, `VICTORY_SOFT_VIEWS`, has no memory to read in place: its
        // bytes come from the pages, through the copy. `_mapped` is held: no
        // view becomes one of those before the read in place below is done.)
        if through_copy() || !crate::watch::soft_runs(start, size).is_empty() {
            return with_title(self.memory, size, |tiled| {
                let hash = digest(tiled);
                #[cfg(feature = "diagnostics")]
                crate::copystat::add(crate::copystat::C::TexHashed, size as u64);
                if last.hash == Some(hash) {
                    note_blind_unchanged(last);
                    return size;
                }
                last.hash = Some(hash);
                found_blind(last);
                self.detile(tiled);
                #[cfg(feature = "diagnostics")]
                crate::copystat::add(crate::copystat::C::TexChanged, size as u64);
                size
            });
        }
        // `VICTORY_TEXTURE_PARTIAL`: the blocks the written pages touch alone.
        if let Some(since) = partial_since.filter(|_| !blind)
            && let Some(read) = self.refresh_partial(last, start, size, since)
        {
            return read;
        }
        // SAFETY: committed memory of the texture's layout size, and it
        // stays committed while `_mapped` is held.
        let tiled = unsafe { std::slice::from_raw_parts(self.memory, size) };
        let hash = digest(tiled);
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::TexHashed, size as u64);
        if last.hash == Some(hash) {
            note_blind_unchanged(last);
            return size;
        }
        last.hash = Some(hash);
        if std::mem::take(&mut last.hash_stale) {
            note_blind_unchanged(last);
        } else {
            found_blind(last);
        }
        self.detile(tiled);
        self.complete.store(true, std::sync::atomic::Ordering::Relaxed);
        #[cfg(feature = "diagnostics")]
        crate::copystat::add(crate::copystat::C::TexChanged, size as u64);
        size
    }

    /// [`partial`]: reads again only the swizzle blocks of the pages written
    /// after asking `since` and detiles only those into the staging buffer,
    /// which holds the last whole detile ([`Staging::complete`]). `None`:
    /// the caller refreshes whole (counted by reason). Called with title
    /// memory held still (`_mapped`), after the asking that found the writes.
    fn refresh_partial(&self, last: &mut Last, start: usize, size: usize, since: u64) -> Option<usize> {
        use std::sync::atomic::Ordering::Relaxed;
        let whole = |reason: usize| {
            PARTIAL[reason].fetch_add(1, Relaxed);
            None
        };
        let layout = &self.layout;
        // GPU-detiled staging buffers store raw tiled bytes (not linear footprints)
        // in `self.data`, so partial CPU detiling into footprints is not applicable.
        if self.gpu.is_some() || layout.desc.swizzle == victory_formats::texture::Swizzle::LINEAR {
            return whole(6);
        }
        let written = crate::watch::written_ranges_after(start, start + size, since);
        if written.is_empty() {
            return whole(4);
        }
        // Whole blocks: a block detiled is read whole, changed bytes or not.
        let align = layout.alignment.max(1);
        let mut ranges: Vec<(u64, u64)> = Vec::with_capacity(written.len());
        for (a, b) in written {
            let (a, b) = (a / align * align, b.div_ceil(align).saturating_mul(align).min(size as u64));
            match ranges.last_mut() {
                Some(last) if last.1 >= a => last.1 = last.1.max(b),
                _ => ranges.push((a, b)),
            }
        }
        let bytes: u64 = ranges.iter().map(|&(a, b)| b - a).sum();
        if bytes * 100 > size as u64 * partial_most() {
            return whole(5);
        }
        // The levels on demand as the last whole detile judged them.
        let held = if self.on_demand {
            let held = self.held_levels(self.judgement());
            if held != self.detiled.load(Relaxed) {
                return whole(7);
            }
            held
        } else {
            u32::MAX
        };
        let Some(rects) = layout.touched(&ranges) else {
            return whole(6);
        };
        let began = std::time::Instant::now();
        let mips = self.mips - self.first;
        let done = with_read(size, |read| {
            for &(a, b) in &ranges {
                // SAFETY: inside the texture's memory, held still by the caller; inside the read buffer.
                unsafe { crate::host::copy_mapped(read.as_mut_ptr().add(a as usize), self.memory.add(a as usize), (b - a) as usize, false) };
            }
            for r in &rects {
                if r.mip < self.first || (r.mip < 32 && held & (1 << r.mip) == 0) {
                    continue;
                }
                let i = (r.slice * mips + (r.mip - self.first)) as usize;
                let (Some(footprint), Some(&rows)) = (self.footprints.get(i), self.rows.get(i)) else {
                    return false;
                };
                let f = footprint.Footprint;
                let pitch = f.RowPitch as usize;
                let len = (pitch * rows as usize * f.Depth as usize).min(self.bytes.saturating_sub(footprint.Offset) as usize);
                // SAFETY: the subresource's part of the mapped staging buffer, as `detile` takes it.
                let linear = unsafe { std::slice::from_raw_parts_mut(self.data.add(footprint.Offset as usize), len) };
                if let Err(e) = layout.detile_rect(read, r, linear, pitch, pitch * rows as usize) {
                    static SAID: std::sync::Once = std::sync::Once::new();
                    SAID.call_once(|| tracing::warn!(?e, ?r, "a partial texture detile failed: detiled whole (VICTORY_TEXTURE_PARTIAL)"));
                    return false;
                }
            }
            true
        });
        if !done {
            // (What it wrote is overwritten by the whole detile that follows.)
            return whole(8);
        }
        self.dirty.store(true, Relaxed);
        last.hash_stale = true;
        last.hash = None;
        PARTIAL[0].fetch_add(1, Relaxed);
        PARTIAL[1].fetch_add(bytes, Relaxed);
        PARTIAL[2].fetch_add(rects.len() as u64, Relaxed);
        PARTIAL[3].fetch_add(began.elapsed().as_micros() as u64, Relaxed);
        if partial_check() {
            self.check_partial(size);
        }
        Some(bytes as usize)
    }

    /// [`partial_check`]: the whole detile of the memory as it is now,
    /// compared with the staging buffer subresource by subresource.
    fn check_partial(&self, size: usize) {
        // Through the copy, which stands unmapped pages, as the refreshes read.
        let mut tiled = vec![0u8; size];
        crate::host::copy_mapped(tiled.as_mut_ptr(), self.memory, size, false);
        let held = if self.on_demand { self.detiled.load(std::sync::atomic::Ordering::Relaxed) } else { u32::MAX };
        for (i, (footprint, &rows)) in self.footprints.iter().zip(&self.rows).enumerate() {
            let (mip, slice) = self.part(i);
            if mip < 32 && held & (1 << mip) == 0 {
                continue;
            }
            let f = footprint.Footprint;
            let pitch = f.RowPitch as usize;
            let len = (pitch * rows as usize * f.Depth as usize).min(self.bytes.saturating_sub(footprint.Offset) as usize);
            let mut scratch = vec![0u8; len];
            // SAFETY: the subresource's part of the mapped staging buffer.
            let staged = unsafe { std::slice::from_raw_parts(self.data.add(footprint.Offset as usize), len) };
            scratch.copy_from_slice(staged);
            if self.layout.detile(&tiled, mip, slice, &mut scratch, pitch, pitch * rows as usize).is_err() {
                continue;
            }
            if let Some(at) = scratch.iter().zip(staged).position(|(a, b)| a != b) {
                PARTIAL[9].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                static SAID: std::sync::Once = std::sync::Once::new();
                SAID.call_once(|| {
                    tracing::warn!(memory = ?self.memory, mip, slice, at, "a partial texture detile differs from a whole one (VICTORY_TEXTURE_PARTIAL_CHECK)")
                });
                return;
            }
        }
    }

    /// Exact bake refresh while title memory is remapping ([`exact_unlocked`]):
    /// reads whole through the kernel without blocking on the remapping lock.
    /// Returns `None` if a page is currently unmapped so the caller waits.
    fn refresh_exact_unlocked(&self, last: &mut Last, size: usize) -> Option<bool> {
        use std::sync::atomic::Ordering::Relaxed;
        let mut changed = false;
        let read = with_read(size, |read| {
            if !crate::host::read_into(self.memory, read) {
                return false;
            }
            let hash = digest(read);
            if last.hash != Some(hash) {
                last.hash = Some(hash);
                self.detile(read);
                changed = true;
            }
            true
        });
        EXACT_UNLOCKED[usize::from(!read)].fetch_add(1, Relaxed);
        read.then_some(changed)
    }

    /// A refresh while the runtime is remapping title memory ([`no_wait`]):
    /// the texture is read through the kernel, which fails if a page of it
    /// is not there at this moment. Then a staging buffer that was filled
    /// before keeps what it holds and the texture is looked at again at its
    /// next refresh (what was learnt about writes to it is forgotten, so
    /// that it is not passed over as unwritten); one never filled takes the
    /// pages that are there ([`Staging::fill`]). Returns `(bytes_read, changed)`.
    fn refresh_unlocked(&self, last: &mut Last, size: usize) -> (usize, bool) {
        use std::sync::atomic::Ordering::Relaxed;
        let mut changed = false;
        let read = with_read(size, |read| {
            if !crate::host::read_into(self.memory, read) {
                return false;
            }
            let hash = digest(read);
            if last.hash != Some(hash) {
                last.hash = Some(hash);
                self.detile(read);
                changed = true;
            }
            true
        });
        if read {
            UNLOCKED[0].fetch_add(1, Relaxed);
            (size, changed)
        } else if last.hash.is_none() && (fill_unlocked() || self.on_demand) {
            // Unmapped mip levels are expected in a sparse texture. Its
            // first upload must fill the mapped pages even when ordinary
            // committed textures wait for a complete source snapshot.
            (self.fill(last, size), true)
        } else {
            UNLOCKED[1].fetch_add(1, Relaxed);
            last.asked = 0;
            (0, false)
        }
    }

    /// The first filling of the staging buffer while the runtime is
    /// remapping title memory, of a texture not all of which can be read:
    /// with the pages that are there, zeros for the others, as a partly
    /// mapped texture is filled under the lock. Pages that are away only
    /// for the moment of a change (the runtime unmaps the rest of a view to
    /// change one page of it) are read when that change is over. If less
    /// was read than was mapped when the upload was recorded, or is mapped
    /// now, the texture's slots are looked at again.
    fn fill(&self, last: &mut Last, size: usize) -> usize {
        use std::sync::atomic::Ordering::Relaxed;
        let start = self.memory as u64;
        let mut there = 0;
        let got = with_read(size, |read| {
            let mut got = 0;
            for _ in 0..4 {
                got = crate::host::read_there(self.memory, read) as u64;
                there = mapped_bytes(self.memory, size);
                if got >= there.max(self.expected.load(Relaxed)) {
                    break;
                }
                crate::watch::change_over();
            }
            if got != 0 {
                last.hash = Some(digest(read));
                self.detile(read);
            }
            got
        });
        last.partial = Some(crate::frame::current());
        UNLOCKED[2].fetch_add(1, Relaxed);
        if got < there.max(self.expected.load(Relaxed)) {
            UNLOCKED[3].fetch_add(1, Relaxed);
            last.asked = 0;
            crate::descriptor::host::read_short(start);
        } else {
            crate::descriptor::host::read_all(start);
        }
        size
    }

    /// Whether this staging buffer is detiled on the card (`VICTORY_GPU_DETILE`).
    pub(super) fn is_gpu(&self) -> bool {
        self.gpu.is_some()
    }

    /// The buffer the list copies the texture's subresources from.
    fn copy_source(&self) -> &ID3D12Resource {
        self.gpu.as_ref().map_or(&self.buffer, |g| &g.linear)
    }

    /// Offset in [`Staging::copy_source`] where the footprints begin.
    fn copy_base(&self) -> u64 {
        if self.gpu.is_some() { 0 } else { self.base }
    }

    /// On the card's way: records in `list` (the prelude of a list of
    /// submission `submission`) the detiling of the staging buffer, unless
    /// a prelude of the same non-zero submission already did. False if nothing
    /// was recorded.
    pub(crate) fn record_detile(&self, list: &ID3D12GraphicsCommandList, submission: u64) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        let (Some(gpu), Some(detiler)) = (&self.gpu, crate::gpudetile::detiler()) else {
            return false;
        };
        if submission != 0 && gpu.recorded.swap(submission, Relaxed) == submission {
            return false;
        }
        crate::gpudetile::record(list, detiler, &self.buffer, &gpu.linear, &gpu.jobs);
        crate::gpudetile::STATS[0].fetch_add(1, Relaxed);
        crate::gpudetile::STATS[1].fetch_add(gpu.jobs.len() as u64, Relaxed);
        true
    }

    /// Detiles `tiled` (the texture's memory) into the staging buffer.
    fn detile(&self, tiled: &[u8]) {
        use std::sync::atomic::Ordering::Relaxed;
        self.dirty.store(true, Relaxed);
        self.complete.store(false, Relaxed);
        {
            DETILES[0].fetch_add(1, Relaxed);
            DETILES[1].fetch_add(tiled.len() as u64, Relaxed);
            if let Some((written, pages)) = WRITTEN_SHARE.take()
                && pages > 0
            {
                DETILES[2].fetch_add(1, Relaxed);
                DETILES[3].fetch_add(pages as u64, Relaxed);
                DETILES[4].fetch_add(written as u64, Relaxed);
                let bucket = if written * 16 <= pages {
                    5
                } else if written * 4 <= pages {
                    6
                } else if written * 2 <= pages {
                    7
                } else {
                    8
                };
                DETILES[bucket].fetch_add(1, Relaxed);
            }
        }
        // Levels on demand: which levels are the title's is judged here,
        // once, for what the staging buffer holds from now on. The step
        // that gives levels their memory goes by this answer.
        let held = if self.on_demand {
            let judged = self.judgement();
            self.judged[0].store(judged[0], Relaxed);
            self.judged[1].store(judged[1], Relaxed);
            let held = self.held_levels(judged);
            self.detiled.store(held, Relaxed);
            held
        } else {
            u32::MAX
        };
        #[cfg(feature = "diagnostics")]
        if tiled.iter().all(|&b| b == 0) {
            tracing::debug!(
                memory = ?self.memory,
                desc = ?self.layout.desc,
                "a sampled texture's memory is all zero (not streamed yet, or a failed BCPack read)"
            );
        }
        let started = std::time::Instant::now();
        let size = (self.layout.size as usize).min(tiled.len());
        if let Some(mode) = BY_MODE.get(self.layout.desc.swizzle.0 as usize) {
            mode.fetch_add(size as u64, Relaxed);
        }
        if let Some(gpu) = &self.gpu {
            // The card's way: the bytes as they are, and which levels are
            // the title's; the prelude's shader does the rest.
            // SAFETY: the staging buffer's mapping holds `gpu.raw.bytes`
            // (the layout's size, then the mask and the tables), written
            // only here, under `last`'s lock.
            unsafe {
                std::ptr::copy_nonoverlapping(tiled.as_ptr(), self.data, size);
                crate::gpudetile::write_mask(&gpu.raw, self.data, held);
            }
            crate::gpudetile::STATS[2].fetch_add(size as u64, Relaxed);
            crate::gpudetile::STATS[3].fetch_add(started.elapsed().as_micros() as u64, Relaxed);
            return;
        }
        DETILED[1].fetch_add(size as u64, Relaxed);
        DETILED[2].fetch_add(1, Relaxed);
        let _timed = DetileTimed(started);
        for (i, (footprint, &rows)) in self.footprints.iter().zip(&self.rows).enumerate() {
            let (mip, slice) = self.part(i);
            let f = footprint.Footprint;
            let pitch = f.RowPitch as usize;
            // The last row of the last subresource is not padded to its pitch
            // (VIctory 4fc9d70): to the end of the buffer at most, where a
            // block of the pool goes on with another texture's.
            let len = (pitch * rows as usize * f.Depth as usize)
                .min(self.bytes.saturating_sub(footprint.Offset) as usize);
            // SAFETY: the subresource's part of the mapped staging buffer.
            let linear = unsafe {
                std::slice::from_raw_parts_mut(self.data.add(footprint.Offset as usize), len)
            };
            if mip < 32 && held & (1 << mip) == 0 {
                // Not the title's: zeros, not what lies in that memory.
                linear.fill(0);
                continue;
            }
            if let Err(e) =
                self.layout
                    .detile(tiled, mip, slice, linear, pitch, pitch * rows as usize)
            {
                tracing::warn!(?e, mip, slice, "texture not detiled");
                return;
            }
        }
    }
}

/// Adds the time since its start to [`DETILED`] when dropped (the PC's
/// detile returns early on a refused subresource).
struct DetileTimed(std::time::Instant);

impl Drop for DetileTimed {
    fn drop(&mut self) {
        DETILED[0].fetch_add(self.0.elapsed().as_micros() as u64, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Lets go of a title texture's staging buffer (lists that recorded an
/// upload from it hold it until they have run); the next upload makes one
/// anew.
pub(crate) fn unstage(resource: This) {
    let mut map = STAGING.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(map) = map.as_mut() {
        map.remove(&(resource as usize));
    }
}

/// Where a staged title texture's memory is: address and bytes.
pub(crate) fn staged_memory(resource: This) -> Option<(u64, u64)> {
    let map = STAGING.lock().unwrap_or_else(|e| e.into_inner());
    let (at, len) = map.as_ref()?.get(&(resource as usize))?.memory();
    Some((at as u64, len as u64))
}

/// `VICTORY_FULL_FINGERPRINT=1` (off by default): [`fingerprint`] hashes
/// all of a texture's memory a megabyte at a time instead of three 16 KiB
/// windows.
fn full_fingerprint() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_FULL_FINGERPRINT").is_some_and(|v| v == "1"))
}

/// A fingerprint of the title memory `[at, at + len)`, never 0: of all of
/// it up to 48 KiB, else of 16 KiB at its start, its middle and its end
/// (a texture streams in whole mips; the small ones lie first), or of all
/// of it a megabyte at a time with [`full_fingerprint`]. Read through the
/// kernel, so pages not there count as zeros.
pub(crate) fn fingerprint(at: u64, len: u64) -> u64 {
    const WINDOW: usize = 16 << 10;
    const PIECE: usize = 1 << 20;
    thread_local! {
        static READ: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    let len = len as usize;
    let full = full_fingerprint();
    let mut print = 0u128;
    READ.with(|read| {
        let mut read = read.borrow_mut();
        read.resize(if full { PIECE } else { 3 * WINDOW }, 0);
        let mut take = |from: usize, bytes: usize| {
            read[..bytes].fill(0);
            crate::host::copy_mapped(read.as_mut_ptr(), (at as usize + from) as *const u8, bytes, false);
            print = print.rotate_left(37) ^ digest(&read[..bytes]).0;
        };
        if full {
            for from in (0..len).step_by(PIECE) {
                take(from, PIECE.min(len - from));
            }
        } else if len <= 3 * WINDOW {
            take(0, len);
        } else {
            take(0, WINDOW);
            take((len / 2) & !0xfff, WINDOW);
            take(len - WINDOW, WINDOW);
        }
    });
    let first = (print as u64 ^ (print >> 64) as u64).to_le_bytes();
    u64::from_le_bytes(first) | 1
}

/// Whether a title texture has a staging buffer: a list recorded its
/// upload, and the lists that sample it check it at submission.
/// For the frame listing: whether a list has uploaded `resource`'s staging
/// buffer, and whether it was detiled since. None: it has none.
#[cfg(feature = "diagnostics")]
pub(crate) fn staged_state(resource: This) -> Option<(bool, bool)> {
    use std::sync::atomic::Ordering::Relaxed;
    let map = STAGING.lock().unwrap_or_else(|e| e.into_inner());
    let staging = map.as_ref()?.get(&(resource as usize))?;
    Some((staging.uploaded.load(Relaxed), staging.dirty.load(Relaxed)))
}

/// The first level a title texture's staging buffer holds; `u32::MAX`
/// without one.
fn staged_from(resource: This) -> u32 {
    let map = STAGING.lock().unwrap_or_else(|e| e.into_inner());
    map.as_ref()
        .and_then(|map| map.get(&(resource as usize)))
        .map_or(u32::MAX, |s| s.first)
}

/// Whether the levels from `first` on of `resource`'s host copy were filled
/// from the bytes title memory holds now: an upload would bring nothing new.
/// (Of 787 repeated uploads of a frame that streams 398 were equal in every
/// byte, and a texture uploaded again costs a staging buffer, a detiling and
/// a copy more than this look.) `VICTORY_TEXTURE_SAME=0`: not asked.
pub(crate) fn unchanged(resource: This, first: u32) -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_SAME").is_none_or(|v| v != "0")) {
        return false;
    }
    let Some(copy) = crate::resource::made_copy(resource) else {
        return false;
    };
    let Some((from, held)) = *copy.holds.lock().unwrap_or_else(|e| e.into_inner()) else {
        return false;
    };
    let Some((memory, desc)) = crate::resource::texture_memory(resource) else {
        return false;
    };
    let Some(layout) = crate::resource::texture_layout(&desc) else {
        return false;
    };
    let layout = &layout.planes[0].layout;
    if from > crate::resource::read_from(layout, first).max(copy.base) {
        return false;
    }
    let size = layout.bytes_from(from) as usize;
    with_read(size, |read| {
        if crate::host::read_there(memory, read) == 0 {
            return false;
        }
        digest(read) == held
    })
}

/// Where the levels from `first` on of a title texture are: address and
/// bytes.
pub(crate) fn title_span(resource: This, first: u32) -> Option<(u64, u64)> {
    let (memory, desc) = crate::resource::texture_memory(resource)?;
    let layout = crate::resource::texture_layout(&desc)?;
    let layout = &layout.planes[0].layout;
    Some((memory as u64, layout.bytes_from(crate::resource::read_from(layout, first))))
}

pub(crate) fn is_staged(resource: This) -> bool {
    let map = STAGING.lock().unwrap_or_else(|e| e.into_inner());
    map.as_ref().is_some_and(|map| map.contains_key(&(resource as usize)))
}

/// The bytes of a title texture's memory, and whether all of it is mapped,
/// if the texture has been staged for upload.
/// (Whether it is mapped is asked only if `ask`; else it counts as mapped.)
///
/// Only textures backed by a title address can be unmapped while alive; for
/// those, the runtime's view table (`all_there`) answers in under a microsecond
/// before falling back to kernel queries. Set `VICTORY_STAGED_ASK_ALL=1` to
/// query Windows for every texture as before.
pub(crate) fn staged(resource: This, ask: bool) -> Option<(u64, bool)> {
    static ALL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let s = {
        let map = STAGING.lock().unwrap_or_else(|e| e.into_inner());
        map.as_ref()?.get(&(resource as usize))?.clone()
    };
    let whole = !ask
        || if *ALL.get_or_init(|| std::env::var_os("VICTORY_STAGED_ASK_ALL").is_some_and(|v| v == "1")) {
            committed(s.memory, s.read)
        } else {
            !crate::resource::at_title_address(resource) || all_there(s.memory, s.read)
        };
    Some((s.read as u64, whole))
}

/// Physical views can prove full coverage. Check ordinary committed
/// memory as well when the views do not cover the range.
fn all_there(at: *const u8, len: usize) -> bool {
    (mapped_by_views() && crate::inplace::shown_bytes(at as usize, len).is_some_and(|there| there >= len as u64))
        || committed(at, len)
}

/// Whether mapped-page queries (`committed`, `mapped_bytes`) consult the
/// runtime's physical-page view table before issuing kernel queries
/// (`VICTORY_MAPPED_BY_VIEWS=0`: always ask the host).
pub(crate) fn mapped_by_views() -> bool {
    static BY_VIEWS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *BY_VIEWS.get_or_init(|| std::env::var_os("VICTORY_MAPPED_BY_VIEWS").is_none_or(|v| v != "0"))
}

/// Whether [`committed`] answers from the runtime's record of contiguous
/// physical-page views before asking Windows (`VICTORY_COMMITTED_BY_VIEWS=0`:
/// always ask Windows).
fn committed_by_views() -> bool {
    static BY_VIEWS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *BY_VIEWS.get_or_init(|| std::env::var_os("VICTORY_COMMITTED_BY_VIEWS").is_none_or(|v| v != "0"))
}

/// Whether `[at, at + len)` is committed memory (streamed textures may be
/// unmapped until their pages arrive).
pub(crate) fn committed(at: *const u8, len: usize) -> bool {
    if crate::watch::soft().is_some() {
        let runs = crate::watch::soft_runs(at as usize, len);
        if !runs.is_empty() {
            let (mut from, end) = (at as usize, at as usize + len);
            for (run, bytes) in runs {
                if run > from && !committed_there(from as *const u8, run - from) {
                    return false;
                }
                from = run + bytes;
            }
            return from >= end || committed_there(from as *const u8, end - from);
        }
    }
    // Memory the runtime mapped lazily is committed as far as the title
    // goes: made real before Windows is asked.
    let _ = crate::watch::materialize(at as usize, len);
    committed_there(at, len)
}

fn committed_there(at: *const u8, len: usize) -> bool {
    // Physical-page views registered by the runtime stay mapped while callers
    // hold `title_memory_reading()` (and are removed on `title_memory_remapped`);
    // checking them avoids `K32QueryWorkingSetEx` / `VirtualQuery` syscalls.
    if committed_by_views() && mapped_by_views() && crate::inplace::shown_committed(at as usize, len) {
        return true;
    }
    if by_query() {
        return committed_by_query(at, len);
    }
    if len == 0 {
        return true;
    }
    let (there, of) = readable(at as usize, len, true);
    there == of
}

/// Whether the two questions above and below are put to `VirtualQuery`, as
/// they were (`VICTORY_COMMITTED_QUERY=1`). `VirtualQuery` answers with the
/// length of the run of pages in the same state, which it finds by walking
/// the page tables to the run's end: 8.8 ms for one question in the title's
/// 1.1 GB block (round 6). The pass over the heap's views asks three or
/// more of them for every texture slot that is due, 3,000 slots a frame
/// when the card has no room (run 75): that pass then ran 208-264 ms, and
/// while it ran the submitting thread's write-watch askings waited behind
/// the walks (run 76: 8-22 askings a frame of 6-21 ms each, 46-172 ms).
fn by_query() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_COMMITTED_QUERY").is_some_and(|v| v == "1"))
}

const KERNEL_PAGE: usize = 4096;

fn query_working_set(info: &mut [PSAPI_WORKING_SET_EX_INFORMATION]) -> bool {
    use windows_sys::Win32::System::ProcessStatus::K32QueryWorkingSetEx;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: a valid nonempty slice of the structures the query fills, in our own process.
    unsafe { K32QueryWorkingSetEx(GetCurrentProcess(), info.as_mut_ptr().cast(), size_of_val(info) as u32) != 0 }
}

fn working_set_page_readable(entry: &PSAPI_WORKING_SET_EX_INFORMATION, asked: bool) -> bool {
    // SAFETY: bit 0 of the flags says whether the query found the page resident.
    let resident = asked && unsafe { entry.VirtualAttributes.Flags } & 1 != 0;
    resident || crate::host::read_into(entry.VirtualAddress.cast(), &mut [0])
}

/// Of the kernel's pages that hold `[at, at + len)` (`len > 0`): how many
/// can be read, and how many there are; with `all`, it stops at the first
/// that cannot. One question to the kernel for up to 256 pages at once
/// (`QueryWorkingSetEx`: the state of each page asked about, no walk); a
/// page not in the working set may still be there (never touched, or
/// trimmed), and a one-byte read through the kernel says.
/// A page that is committed and may not be read counts as not there, which
/// is what the callers ask for: they read or write the memory next.
fn readable(at: usize, len: usize, all: bool) -> (usize, usize) {
    let (first, last) = (at / KERNEL_PAGE, at.saturating_add(len - 1) / KERNEL_PAGE);
    let of = last - first + 1;
    let mut there = 0;
    // SAFETY: plain data.
    let mut info: [PSAPI_WORKING_SET_EX_INFORMATION; 256] = unsafe { std::mem::zeroed() };
    let mut page = first;
    while page <= last {
        let n = (last - page + 1).min(info.len());
        for (i, entry) in info[..n].iter_mut().enumerate() {
            entry.VirtualAddress = ((page + i) * KERNEL_PAGE) as *mut _;
        }
        let asked = query_working_set(&mut info[..n]);
        for entry in &info[..n] {
            if working_set_page_readable(entry, asked) {
                there += 1;
            } else if all {
                return (there, of);
            }
        }
        page += n;
    }
    (there, of)
}

/// A texture poll samples one kernel page per 64 KiB block. Batch the
/// same sparse addresses, and clip the first and last blocks to the span.
fn mapped_blocks(start: usize, end: usize) -> u64 {
    const BLOCK: usize = 64 << 10;
    let (mut block, mut there) = (start & !(BLOCK - 1), 0);
    // SAFETY: plain input/output data for the query.
    let mut info: [PSAPI_WORKING_SET_EX_INFORMATION; 256] = unsafe { std::mem::zeroed() };
    while block < end {
        let count = (1 + (end - 1 - block) / BLOCK).min(info.len());
        let entries = &mut info[..count];
        for (i, entry) in entries.iter_mut().enumerate() {
            let lo = (block + i * BLOCK).max(start);
            entry.VirtualAddress = (lo & !(KERNEL_PAGE - 1)) as *mut _;
        }
        let asked = query_working_set(entries);
        for entry in entries {
            let lo = block.max(start);
            let hi = block.saturating_add(BLOCK).min(end);
            // A failed batch may still be answerable one page at a time.
            let mapped = if asked || count == 1 {
                working_set_page_readable(entry, asked)
            } else {
                readable(lo, 1, true).0 == 1
            };
            if mapped {
                there += (hi - lo) as u64;
            }
            block = block.saturating_add(BLOCK);
        }
    }
    there
}

fn committed_by_query(at: *const u8, len: usize) -> bool {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEMORY_BASIC_INFORMATION, VirtualQuery};
    let mut p = at as usize;
    let end = p + len;
    while p < end {
        // SAFETY: plain data filled in by the query.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        let n = unsafe { VirtualQuery(p as *const _, &mut info, size_of_val(&info)) };
        if n == 0 || info.State != MEM_COMMIT {
            return false;
        }
        p = info.BaseAddress as usize + info.RegionSize;
    }
    true
}

/// Proves the whole extent is absent, including views kept only in the
/// runtime's books. The caller pins mappings until it detaches the host copy.
pub(crate) fn wholly_unmapped(at: usize, len: usize, _reading: &crate::watch::Reading) -> bool {
    use windows_sys::Win32::System::Memory::{MEM_FREE, MEM_RESERVE, MEMORY_BASIC_INFORMATION, VirtualQuery};
    let Some(end) = at.checked_add(len) else { return false };
    if at == 0 || len == 0 || crate::inplace::shown_bytes(at, len).is_some() {
        return false;
    }
    let mut cursor = at;
    // Skip highly fragmented candidates instead of walking without a bound
    // on the submitting thread. Any uncertain region keeps the host copy.
    for _ in 0..64 {
        if cursor >= end {
            return true;
        }
        // SAFETY: the query fills this structure and does not read cursor.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        let n = unsafe { VirtualQuery(cursor as *const _, &mut info, size_of_val(&info)) };
        let base = info.BaseAddress as usize;
        let Some(next) = base.checked_add(info.RegionSize) else { return false };
        if n != size_of_val(&info) || base > cursor || next <= cursor || !matches!(info.State, MEM_FREE | MEM_RESERVE) {
            return false;
        }
        cursor = next;
    }
    cursor >= end
}

#[cfg(test)]
#[test]
fn a_committed_middle_page_is_not_wholly_unmapped() {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_DECOMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE, VirtualAlloc, VirtualFree,
    };
    const PAGE: usize = 4096;
    // SAFETY: reserve a new private range for this test.
    let base = unsafe { VirtualAlloc(std::ptr::null(), 3 * PAGE, MEM_RESERVE, PAGE_NOACCESS) };
    assert!(!base.is_null());
    let middle = (base as usize + PAGE) as *mut std::ffi::c_void;
    // SAFETY: the middle page is part of the reservation above.
    assert_eq!(unsafe { VirtualAlloc(middle, PAGE, MEM_COMMIT, PAGE_READWRITE) }, middle);
    {
        let reading = crate::watch::title_memory_reading();
        assert!(!wholly_unmapped(base as usize, 3 * PAGE, &reading));
    }
    // SAFETY: the middle page is this test's committed page.
    assert_ne!(unsafe { VirtualFree(middle, PAGE, MEM_DECOMMIT) }, 0);
    {
        let reading = crate::watch::title_memory_reading();
        assert!(wholly_unmapped(base as usize, 3 * PAGE, &reading));
    }
    // SAFETY: release the entire private reservation.
    assert_ne!(unsafe { VirtualFree(base, 0, MEM_RELEASE) }, 0);
}

/// How many bytes of `[at, at + len)` are committed memory: all of a
/// texture that is there, some of one streaming in (its smaller mips lie
/// at the start of its memory, and their pages are mapped first), none of
/// one not there. With neither the first nor the last page committed the
/// answer is none without a look at the pages between (two queries for the
/// slots whose texture is away, which are asked again and again).
pub(crate) fn mapped_bytes(at: *const u8, len: usize) -> u64 {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEMORY_BASIC_INFORMATION, VirtualQuery};
    if len == 0 {
        return 0;
    }
    let start = at as usize;
    let end = start.saturating_add(len);
    // Streamed textures lie in views of physical pages, of which the runtime
    // knows which are there: one look, where the host was asked for every
    // 64 KiB of the texture (and once more for each that is not there).
    // `VICTORY_MAPPED_BY_VIEWS=0`: the host is asked, as before.
    if mapped_by_views()
        && let Some(there) = crate::inplace::shown_bytes(start, len)
    {
        return there;
    }
    if !committed(at, 1) && !committed((end - 1) as *const u8, 1) {
        return 0;
    }
    if !by_query() {
        static BY_PAGE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *BY_PAGE.get_or_init(|| std::env::var_os("VICTORY_MAPPED_BY_PAGE").is_some_and(|v| v == "1")) {
            // By page, without the walk: whole pages, cut to the range.
            let (there, _) = readable(start, len, false);
            return (there as u64 * 4096).min(len as u64);
        }
        // By 64 KiB block, one page sampled in each: the title's memory is
        // mapped in blocks of that size (the console's page), and the
        // answer is a measure of how much of a texture has arrived, not a
        // promise that every byte can be read (the upload reads through the
        // kernel). `VICTORY_MAPPED_BY_PAGE=1`: by page.
        return mapped_blocks(start, end);
    }
    let (mut p, mut there) = (start, 0u64);
    while p < end {
        // SAFETY: plain data filled in by the query.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        let n = unsafe { VirtualQuery(p as *const _, &mut info, size_of_val(&info)) };
        let next = (info.BaseAddress as usize).saturating_add(info.RegionSize).min(end);
        if n == 0 || next <= p {
            break;
        }
        if info.State == MEM_COMMIT {
            there += (next - p) as u64;
        }
        p = next;
    }
    there
}

/// The staging state of a title texture, made on first use.
fn staging(resource: This, copy: &crate::resource::HostTexture, first: u32) -> Option<Arc<Staging>> {
    let texture = &copy.texture;
    // Asked before the table is locked: the sweep lets go of a staging
    // buffer with its texture's host side locked, in that order.
    let on_demand = crate::resource::host_tiled(resource).is_some();
    let first = if on_demand { 0 } else { first };
    let mut map = STAGING.lock().unwrap_or_else(|e| e.into_inner());
    let map = map.get_or_insert_with(HashMap::new);
    if let Some(s) = map.get(&(resource as usize))
        && s.first <= first.max(copy.base)
        && s.serial == copy.serial
    {
        return Some(s.clone());
    }
    let (memory, desc) = crate::resource::texture_memory(resource)?;
    let Some(layout) = crate::resource::texture_layout(&desc).map(|t| t.planes[0].layout.clone())
    else {
        once!(
            ?desc,
            "texture contents without a console layout not uploaded"
        );
        return None;
    };
    if layout.desc.swizzle.xor() {
        once!(?desc, "texture contents in an XOR mode not uploaded");
        return None;
    }
    let host = host()?;
    // SAFETY: a live resource.
    let d = unsafe { texture.GetDesc() };
    let level0 = copy.base;
    let mips = level0 + u32::from(d.MipLevels);
    let first = crate::resource::read_from(&layout, first).max(level0).min(mips - 1);
    let read = layout.bytes_from(first) as usize;
    let count = if d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D {
        mips - first
    } else {
        (mips - first) * u32::from(d.DepthOrArraySize)
    };
    let mut footprints = vec![D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); count as usize];
    let mut rows = vec![0u32; count as usize];
    let mut total = 0;
    // SAFETY: outputs for `count` subresources.
    unsafe {
        host.device.GetCopyableFootprints(
            &d,
            first - level0,
            count,
            0,
            Some(footprints.as_mut_ptr()),
            Some(rows.as_mut_ptr()),
            None,
            Some(&mut total),
        );
    }
    // On the card's way (`VICTORY_GPU_DETILE`): the dispatches, if every
    // subresource can be detiled so, and the buffer they write. Only full
    // textures starting at mip 0 outside one-shot bakes use the GPU path so
    // `footprints` matches `0..mips` per slice and the upload buffer begins at
    // GPU offset 0.
    let gpu = if first == 0
        && level0 == 0
        && !BAKING.get()
        && crate::gpudetile::on()
        && crate::gpudetile::detiler().is_some()
    {
        let raw = crate::gpudetile::raw_layout(&layout);
        let jobs = crate::gpudetile::jobs(&layout, &footprints, &rows, mips, &raw);
        let linear = jobs.as_ref().and_then(|_| linear_buffer(host, total));
        match (jobs, linear) {
            (Some(jobs), Some((linear, pooled))) => {
                crate::gpudetile::STATS[4].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Some(Gpu {
                    linear,
                    pooled,
                    raw,
                    jobs,
                    recorded: std::sync::atomic::AtomicU64::new(0),
                })
            }
            _ => {
                crate::gpudetile::STATS[5].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                None
            }
        }
    } else {
        None
    };
    let upload_bytes = gpu.as_ref().map_or(total, |g| g.raw.bytes);
    let pooled_piece = if gpu.is_some() {
        None
    } else {
        crate::pool::staging(host, upload_bytes)
    };
    let (piece, buffer, base, data) = match pooled_piece {
        Some((piece, buffer, base, data)) => (Some(piece), buffer, base, data),
        None => {
            let speculative = PICKING.get().is_some() && !BAKING.get();
            if crate::residency::upload_refused()
                || (speculative && !crate::residency::allow_staging_growth(false))
            {
                crate::residency::note_staging_deferred();
                return None;
            }
            let (buffer, data) = host.upload_buffer(upload_bytes)?;
            crate::host::name(&buffer, || {
                format!(
                    "staging of {resource:?} {}x{}x{} f{}",
                    d.Width, d.Height, d.DepthOrArraySize, d.Format.0
                )
            });
            (None, buffer, 0, data)
        }
    };
    if let Some(gpu) = &gpu {
        // SAFETY: a new staging buffer of `raw.bytes` (all zeros: the
        // texture reads as zeros until its first detiling, as on the PC's
        // way) that nothing else holds.
        unsafe { crate::gpudetile::write_tables(&layout, &gpu.raw, data) };
    }
    tracing::debug!(?desc, total, "texture contents uploaded from title memory");
    STAGED[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    STAGED[1].fetch_add(upload_bytes, std::sync::atomic::Ordering::Relaxed);
    let s = Arc::new(Staging {
        buffer,
        base,
        _piece: piece,
        #[cfg(feature = "diagnostics")]
        size: upload_bytes,
        data,
        footprints,
        rows,
        layout,
        mips,
        first,
        level0,
        read,
        serial: copy.serial,
        holds: copy.holds.clone(),
        once: std::sync::atomic::AtomicBool::new(once() && !on_demand && PICKING.get().is_some()),
        complete: std::sync::atomic::AtomicBool::new(false),
        bytes: upload_bytes,
        memory,
        last: Mutex::default(),
        dirty: std::sync::atomic::AtomicBool::new(true),
        uploaded: std::sync::atomic::AtomicBool::new(false),
        used: std::sync::atomic::AtomicU64::new(crate::host::moment()),
        expected: std::sync::atomic::AtomicU64::new(0),
        on_demand,
        detiled: std::sync::atomic::AtomicU32::new(0),
        judged: [const { std::sync::atomic::AtomicU64::new(0) }; 2],
        waiting: std::sync::atomic::AtomicU64::new(0),
        exact: std::sync::atomic::AtomicBool::new(BAKING.get()),
        gpu,
    });
    map.insert(resource as usize, s.clone());
    Some(s)
}

#[cfg(test)]
mod title_memory_tests {
    use super::with_title;

    /// No override leaves free memory's time as it was; one under 2 s is 2 s.
    #[test]
    fn an_idle_override_is_two_seconds_or_more() {
        use super::idle_ms;
        assert_eq!(idle_ms(None, 300_000), 300_000);
        assert_eq!(idle_ms(None, 2_000), 2_000);
        assert_eq!(idle_ms(Some(10_000), 300_000), 10_000);
        assert_eq!(idle_ms(Some(0), 300_000), 2_000);
        assert_eq!(idle_ms(Some(1_999), 10_000), 2_000);
    }

    /// A read buffer over the most kept is let go after the read; the next,
    /// smaller read still gets its bytes.
    #[test]
    fn a_read_buffer_over_the_most_is_let_go() {
        use super::{READ, with_read_keeping};
        const MOST: usize = 1 << 20;
        with_read_keeping(4 * MOST, Some(MOST), |bytes| {
            assert_eq!(bytes.len(), 4 * MOST)
        });
        assert_eq!(READ.with(|read| read.borrow().capacity()), 0);
        with_read_keeping(1000, Some(MOST), |bytes| assert_eq!(bytes.len(), 1000));
        let kept = READ.with(|read| read.borrow().capacity());
        assert!((1000..=MOST).contains(&kept), "{kept}");
    }

    #[test]
    fn mapped_blocks_matches_individual_reads_across_batches() {
        use super::{KERNEL_PAGE, mapped_blocks, readable};
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_DECOMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE,
            VirtualAlloc, VirtualFree,
        };
        const BLOCK: usize = 64 << 10;
        const SIZE: usize = 258 * BLOCK;
        // SAFETY: this reservation belongs to the test.
        let base = unsafe { VirtualAlloc(std::ptr::null(), SIZE, MEM_RESERVE, PAGE_NOACCESS) } as usize;
        assert_ne!(base, 0);
        assert!(base.is_multiple_of(BLOCK));
        let start = base + KERNEL_PAGE + 17;
        let end = base + SIZE - BLOCK + 23;
        let pages = [base + KERNEL_PAGE, base + 4 * BLOCK, base + 256 * BLOCK, base + 257 * BLOCK];
        for page in pages {
            // SAFETY: each page lies inside our reservation.
            assert_eq!(unsafe { VirtualAlloc(page as *const _, KERNEL_PAGE, MEM_COMMIT, PAGE_READWRITE) } as usize, page);
        }
        let reference = || {
            (base..end).step_by(BLOCK).map(|block| {
                let lo = block.max(start);
                if readable(lo, 1, true).0 == 1 {
                    (block + BLOCK).min(end) - lo
                } else {
                    0
                }
            }).sum::<usize>() as u64
        };
        let expected = (3 * BLOCK - KERNEL_PAGE - 17 + 23) as u64;
        assert_eq!(mapped_blocks(start, end), expected);
        assert_eq!(mapped_blocks(start, end), reference());
        // SAFETY: the page and the entire reservation are still ours.
        unsafe {
            assert_ne!(VirtualFree(pages[2] as *mut _, KERNEL_PAGE, MEM_DECOMMIT), 0);
            assert_eq!(mapped_blocks(start, end), expected - BLOCK as u64);
            assert_eq!(mapped_blocks(start, end), reference());
            assert_ne!(VirtualFree(base as *mut _, 0, MEM_RELEASE), 0);
        }
    }

    /// Whether memory is all there is answered by the runtime's views of
    /// physical pages where they lie, and by Windows where none does.
    #[test]
    fn all_there_asks_the_views_where_they_lie() {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree};
        const BLOCK: usize = 64 << 10;
        // SAFETY: a reservation of our own, its first two blocks committed.
        let at = unsafe {
            let at = VirtualAlloc(std::ptr::null(), 4 * BLOCK, MEM_RESERVE, PAGE_READWRITE);
            VirtualAlloc(at, 2 * BLOCK, MEM_COMMIT, PAGE_READWRITE);
            at as usize
        };
        let there = |len| super::all_there(at as *const u8, len);
        assert!(there(2 * BLOCK));
        assert!(!there(3 * BLOCK));
        // The runtime's views of the first two blocks answer for them.
        for block in 0..2 {
            crate::title_memory_view(at + block * BLOCK, BLOCK, 9, 0);
        }
        assert!(there(2 * BLOCK));
        assert!(!there(3 * BLOCK));
        crate::inplace::views_gone(at, 4 * BLOCK);
        // SAFETY: our reservation, released whole.
        unsafe { VirtualFree(at as *mut _, 0, MEM_RELEASE) };
    }

    #[test]
    fn sparse_read_keeps_committed_bytes_outside_registered_views() {
        use windows_sys::Win32::System::Memory::*;
        const BLOCK: usize = 64 << 10;
        // SAFETY: this test owns the reservation and only writes committed blocks.
        unsafe {
            let at = VirtualAlloc(std::ptr::null(), 5 * BLOCK, MEM_RESERVE, PAGE_NOACCESS).cast::<u8>();
            assert!(!at.is_null());
            for (block, value) in [(0, 0x11), (2, 0x22), (3, 0x33), (4, 0x44)] {
                let page = at.add(block * BLOCK);
                assert_eq!(VirtualAlloc(page.cast(), BLOCK, MEM_COMMIT, PAGE_READWRITE), page.cast());
                page.write_bytes(value, BLOCK);
            }
            crate::title_memory_view(at as usize + 2 * BLOCK, BLOCK, at as usize, 0);
            crate::title_memory_view(at as usize + 4 * BLOCK, BLOCK, at as usize, BLOCK as u64);
            let mut out = vec![0xee; 5 * BLOCK];
            let got = crate::host::read_there(at, &mut out);
            let all_there = super::all_there(at.add(2 * BLOCK), 3 * BLOCK);
            let with_hole = super::all_there(at, 5 * BLOCK);
            crate::inplace::views_gone(at as usize, 5 * BLOCK);
            assert_ne!(VirtualFree(at.cast(), 0, MEM_RELEASE), 0);

            assert_eq!(got, 4 * BLOCK);
            for (part, value) in out.chunks_exact(BLOCK).zip([0x11, 0, 0x22, 0x33, 0x44]) {
                assert!(part.iter().all(|&byte| byte == value));
            }
            assert!(all_there);
            assert!(!with_hole);
        }
    }

    #[test]
    fn mapped_bytes_counts_sparse_blocks_across_batches() {
        use windows_sys::Win32::System::Memory::*;
        const BLOCK: usize = 64 << 10;
        const BLOCKS: usize = 270;
        // SAFETY: our own reservation; committed blocks are freed below.
        unsafe {
            let base =
                VirtualAlloc(std::ptr::null(), BLOCKS * BLOCK, MEM_RESERVE, PAGE_NOACCESS)
                    .cast::<u8>();
            assert!(!base.is_null());
            assert_eq!(super::mapped_bytes(base, BLOCKS * BLOCK), 0);

            for idx in [0, 130, 265] {
                let ptr = base.add(idx * BLOCK);
                assert_eq!(
                    VirtualAlloc(ptr.cast(), BLOCK, MEM_COMMIT, PAGE_READWRITE),
                    ptr.cast()
                );
                if idx == 130 {
                    ptr.write(1);
                }
            }
            let skip = 123usize;
            let cut = 500usize;
            assert_eq!(
                super::mapped_bytes(base.add(skip), BLOCKS * BLOCK - skip - cut),
                (3 * BLOCK - skip) as u64
            );
            assert_ne!(VirtualFree(base.cast(), 0, MEM_RELEASE), 0);
        }
    }

    /// Title memory whose tail is reserved and not committed reads through
    /// the copy as its bytes and then zeros, without a fault; so does
    /// memory a page of which is taken away between two reads, and the
    /// zeros are zeros whatever the read buffer held before.
    #[test]
    fn an_uncommitted_tail_reads_as_zeros() {
        use windows_sys::Win32::System::Memory::*;
        const HEAD: usize = 0xb_0000;
        const SIZE: usize = 0x20_0000;
        // SAFETY: a private reservation of our own; only committed pages
        // are written in place, and nothing else reads them in place.
        unsafe {
            // The read buffer holds something else first.
            let other = vec![0x77u8; SIZE];
            with_title(other.as_ptr(), SIZE, |bytes| assert!(bytes.iter().all(|&b| b == 0x77)));
            let base = VirtualAlloc(std::ptr::null(), SIZE, MEM_RESERVE, PAGE_NOACCESS).cast::<u8>();
            assert!(!base.is_null());
            assert_eq!(VirtualAlloc(base.cast(), HEAD, MEM_COMMIT, PAGE_READWRITE), base.cast());
            base.write_bytes(0x5a, HEAD);
            with_title(base, SIZE, |bytes| {
                assert!(bytes[..HEAD].iter().all(|&b| b == 0x5a), "what is mapped");
                assert!(bytes[HEAD..].iter().all(|&b| b == 0), "what is not: zeros");
            });
            // The title takes a page in the middle away: zeros from then
            // on, the rest as before.
            assert_ne!(VirtualFree(base.add(0x4_0000).cast(), 0x1_0000, MEM_DECOMMIT), 0);
            with_title(base, SIZE, |bytes| {
                assert!(bytes[..0x4_0000].iter().all(|&b| b == 0x5a));
                assert!(bytes[0x4_0000..0x5_0000].iter().all(|&b| b == 0));
                assert!(bytes[0x5_0000..HEAD].iter().all(|&b| b == 0x5a));
                assert!(bytes[HEAD..].iter().all(|&b| b == 0));
            });
            assert_ne!(VirtualFree(base.cast(), 0, MEM_RELEASE), 0);
        }
    }

    /// The texture both device-loss runs named last (16 texels wide, 4 or 8
    /// high, format 10, layout 0x100, console flags 0x300000; its memory
    /// began 0x300 into a page in run 73 and 0x700 in run 72, and here also
    /// 0xf00, so that a page line runs through it): what the detiling is
    /// given and what it writes are the same read in place and read through
    /// the copy, and the rows it writes end where the staging buffer the
    /// host sizes for it ends (896 bytes for 4 rows of 128 bytes 256 apart,
    /// 1,920 for 8).
    #[test]
    fn the_small_texture_of_runs_72_and_73_detiles_the_same_both_ways() {
        use windows_sys::Win32::System::Memory::*;
        for (height, within) in [(4u32, 0x300usize), (8, 0x700), (4, 0xf00), (8, 0xf00)] {
            // The description as the log printed it, word for word.
            let words: [u32; 14] = [3, 0, 0, 0, 16, 0, height, 65537, 10, 1, 0, 256, 3_145_728, 0];
            // SAFETY: fourteen words are a resource description (56 bytes,
            // plain numbers).
            let desc: crate::resource::ResourceDesc = unsafe { std::mem::transmute(words) };
            let layout = crate::resource::texture_layout(&desc)
                .expect("a console layout")
                .planes[0]
                .layout
                .clone();
            let size = layout.size as usize;
            let (row, pitch) = (16 * 8, 256usize);
            assert!(size >= row * height as usize, "the layout holds every texel");
            // Committed pages and a reserved one after them; the texture
            // begins `within` bytes into the first, as the title placed it.
            // SAFETY: our own reservation; the committed part is written
            // and read in place, by this thread alone.
            unsafe {
                let pages = size.div_ceil(4096) + 1;
                let base = VirtualAlloc(std::ptr::null(), (pages + 1) * 4096, MEM_RESERVE, PAGE_NOACCESS).cast::<u8>();
                assert!(!base.is_null());
                assert_eq!(VirtualAlloc(base.cast(), pages * 4096, MEM_COMMIT, PAGE_READWRITE), base.cast());
                for i in 0..pages * 4096 {
                    base.add(i).write((i * 7 + i / 251) as u8);
                }
                let memory = base.add(within);
                let in_place = std::slice::from_raw_parts(memory, size);
                // The bytes: the same in place and through the copy.
                with_title(memory, size, |copied| assert_eq!(copied, in_place));
                // What the detiling writes: the same, and inside the bytes
                // the host's staging buffer for this texture has.
                let staged = (height as usize - 1) * pitch + row;
                assert_eq!(staged, if height == 4 { 896 } else { 1920 });
                let detile = |tiled: &[u8]| {
                    // The slice `Staging::detile` hands over: whole rows.
                    let mut linear = vec![0xeeu8; pitch * height as usize];
                    layout
                        .detile(tiled, 0, 0, &mut linear, pitch, pitch * height as usize)
                        .expect("detiled");
                    linear
                };
                let direct = detile(in_place);
                let through = with_title(memory, size, |copied| detile(copied));
                assert_eq!(direct, through);
                for y in 0..height as usize {
                    assert!(direct[y * pitch..][..row].iter().any(|&b| b != 0xee), "row {y} written");
                    assert!(direct[y * pitch + row..(y + 1) * pitch].iter().all(|&b| b == 0xee), "nothing past row {y}");
                }
                // A buffer of exactly the staged bytes is enough.
                let mut exact = vec![0u8; staged];
                layout
                    .detile(in_place, 0, 0, &mut exact, pitch, pitch * height as usize)
                    .expect("the staging buffer's bytes are enough");
                assert_ne!(VirtualFree(base.cast(), 0, MEM_RELEASE), 0);
            }
        }
    }
}

/// How long this PC's card takes to make the allocations a staged texture needs, for
/// `cargo test -p victory-gpu allocation_costs -- --ignored --nocapture`.
#[cfg(test)]
mod allocation_costs {
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::*;

    fn texture(size: u32) -> D3D12_RESOURCE_DESC {
        D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: u64::from(size),
            Height: size,
            DepthOrArraySize: 1,
            MipLevels: 0,
            Format: DXGI_FORMAT_BC7_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        }
    }

    fn buffer(size: u64) -> D3D12_RESOURCE_DESC {
        D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: size,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        }
    }

    fn committed(device: &ID3D12Device, kind: D3D12_HEAP_TYPE, flags: D3D12_HEAP_FLAGS, desc: &D3D12_RESOURCE_DESC) -> ID3D12Resource {
        let heap = D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() };
        let state = if kind == D3D12_HEAP_TYPE_UPLOAD { D3D12_RESOURCE_STATE_GENERIC_READ } else { D3D12_RESOURCE_STATE_COMMON };
        let mut out = None;
        // SAFETY: plain creation.
        unsafe { device.CreateCommittedResource(&heap, flags, desc, state, None, &mut out) }.expect("committed");
        out.unwrap()
    }

    fn timed(what: &str, n: usize, threads: usize, make: &(dyn Fn(usize) -> ID3D12Resource + Sync)) {
        let began = std::time::Instant::now();
        let all: Vec<_> = std::thread::scope(|s| {
            (0..threads)
                .map(|t| s.spawn(move || (t..n).step_by(threads).map(make).collect::<Vec<_>>()))
                .collect::<Vec<_>>()
                .into_iter()
                .flat_map(|h| h.join().unwrap())
                .collect()
        });
        let took = began.elapsed().as_secs_f64() * 1e3;
        println!("{what}, {threads} thread(s): {n} in {took:.1} ms, {:.0} us each", took * 1e3 / n as f64);
        drop(all);
    }

    /// What a look at how much of a texture is there costs: by questions to
    /// the host, and by the runtime's record of its views.
    #[test]
    #[ignore = "a measurement, not a check"]
    fn look_costs() {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
        const BLOCK: usize = 64 << 10;
        for (name, blocks, there) in [("350 KB, all there", 6, 6), ("22 MB, all there", 350, 350), ("22 MB, 1 MB there", 350, 16)] {
            let make = || {
                // SAFETY: a reservation of our own, of which the first part
                // is committed and touched.
                unsafe {
                    let at = VirtualAlloc(std::ptr::null(), blocks * BLOCK, MEM_RESERVE, PAGE_READWRITE);
                    VirtualAlloc(at, there * BLOCK, MEM_COMMIT, PAGE_READWRITE);
                    std::ptr::write_bytes(at.cast::<u8>(), 1, there * BLOCK);
                    at as usize
                }
            };
            let (asked, noted) = (make(), make());
            for block in 0..there {
                crate::title_memory_view(noted + block * BLOCK, BLOCK, 9, 0);
            }
            for (how, at) in [("asking the host", asked), ("by the views", noted)] {
                const N: u32 = 200;
                let began = std::time::Instant::now();
                for _ in 0..N {
                    assert_eq!(super::mapped_bytes(at as *const u8, blocks * BLOCK), (there * BLOCK) as u64);
                }
                println!("{name}, {how}: {:.1} us a look", began.elapsed().as_secs_f64() * 1e6 / f64::from(N));
            }
            crate::inplace::views_gone(noted, blocks * BLOCK);
        }
    }

    /// The digest tells every length and every changed byte apart, zeros
    /// among them.
    #[test]
    fn a_digest_tells_bytes_apart() {
        use super::digest;
        let zeros = [0u8; 400];
        let mut seen: Vec<super::Digest> = (0..400).map(|n| digest(&zeros[..n])).collect();
        for at in 0..400 {
            for value in [1u8, 0x80, 0xff] {
                let mut bytes = zeros;
                bytes[at] = value;
                seen.push(digest(&bytes));
            }
        }
        let text: Vec<u8> = (0..400u32).map(|i| ((i * 37) >> 2) as u8).collect();
        for at in 0..399 {
            let mut bytes = text.clone();
            bytes.swap(at, at + 1);
            if bytes != text {
                seen.push(digest(&bytes));
            }
        }
        seen.push(digest(&text));
        let n = seen.len();
        seen.sort_unstable_by_key(|d| d.0);
        seen.dedup();
        assert_eq!(seen.len(), n);
        assert_eq!(digest(&text), digest(&text.clone()));
    }

    /// What a texture met for the first time costs, by step, in
    /// milliseconds a megabyte on one thread: for whether a store of
    /// detiled copies on disk could be worth it (its key is a hash of the
    /// title's bytes, so reading and hashing them stay; `VICTORY_BENCH_FILE`
    /// is a big file to read past the system's cache).
    #[test]
    #[ignore = "a measurement, not a check"]
    fn cold_texture_costs() {
        let Some(host) = crate::host::host() else { return };
        let desc = [3u32, 0, 0, 0, 1024, 0, 1024, 0xb_0001, 98, 1, 0, 0x105, 0, 0];
        // SAFETY: 56 bytes in the description's layout.
        let desc = unsafe { desc.as_ptr().cast::<crate::resource::ResourceDesc>().read_unaligned() };
        let layout = crate::resource::texture_layout(&desc).unwrap().planes[0].layout.clone();
        let size = layout.size as usize;
        let title: Vec<u8> = (0..size).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect();
        let (_buffer, up) = host.upload_buffer(2 * layout.size).unwrap();
        // SAFETY: the mapping.
        let up = unsafe { std::slice::from_raw_parts_mut(up, 2 * size) };
        let mut read = vec![0u8; size];
        const N: u32 = 200;
        let per_mb = |t: std::time::Duration| t.as_secs_f64() * 1e3 / (f64::from(N) * size as f64 / 1e6);
        let timed = |what: &str, f: &mut dyn FnMut()| {
            f();
            let started = std::time::Instant::now();
            (0..N).for_each(|_| f());
            println!("{what}: {:.3} ms/MB", per_mb(started.elapsed()));
        };
        timed("read through the kernel or a safe copy", &mut || {
            std::hint::black_box(crate::host::read_into(title.as_ptr(), &mut read));
        });
        timed("blake3", &mut || {
            std::hint::black_box(blake3::hash(&title));
        });
        timed("digest", &mut || {
            std::hint::black_box(super::digest(&title));
        });
        timed("detiled into upload memory", &mut || {
            let mut at = 0;
            for (mip, m) in layout.mips.iter().enumerate() {
                let pitch = (m.width as usize * 16).next_multiple_of(256);
                let len = pitch * m.height as usize;
                layout.detile(&title, mip as u32, 0, &mut up[at..at + len], pitch, len).unwrap();
                at += len.next_multiple_of(512);
            }
        });
        timed("copied into upload memory", &mut || up[..size].copy_from_slice(&title));
        if let Some(file) = std::env::var_os("VICTORY_BENCH_FILE") {
            use std::os::windows::fs::{FileExt, OpenOptionsExt};
            const NO_BUFFERING: u32 = 0x2000_0000;
            let file = std::fs::OpenOptions::new().read(true).custom_flags(NO_BUFFERING).open(file).unwrap();
            let len = file.metadata().unwrap().len();
            let mut block = vec![0u8; size + 4096];
            let skew = block.as_ptr().align_offset(4096);
            let n = size / 4096 * 4096;
            let mut at = 0u64;
            timed("read from the disk, one request at a time", &mut || {
                at = (at + 7919 * 4096 * 64) % (len - n as u64) / 4096 * 4096;
                file.seek_read(&mut block[skew..skew + n], at).unwrap();
            });
        }
    }

    #[test]
    #[ignore = "a measurement, not a check"]
    fn allocation_costs() {
        let Some(host) = crate::host::host() else { return };
        let device = &host.device;
        let not_zeroed = D3D12_HEAP_FLAG_CREATE_NOT_ZEROED;
        const N: usize = 1000;
        for size in [128u32, 512, 1024] {
            let (t, b) = (texture(size), buffer(u64::from(size * size) * 4 / 3 + 65536));
            println!("-- BC7 {size}x{size}");
            for threads in [1, 4, 8] {
                timed("texture committed", N, threads, &|_| committed(device, D3D12_HEAP_TYPE_DEFAULT, D3D12_HEAP_FLAG_NONE, &t));
                timed("texture committed not zeroed", N, threads, &|_| committed(device, D3D12_HEAP_TYPE_DEFAULT, not_zeroed, &t));
                let mapped = |flags| {
                    let b = &b;
                    move |_| {
                        let r = committed(device, D3D12_HEAP_TYPE_UPLOAD, flags, b);
                        let mut data = std::ptr::null_mut();
                        // SAFETY: a live upload buffer.
                        unsafe { r.Map(0, None, Some(&mut data)) }.unwrap();
                        // SAFETY: the first byte of the mapping (its first touch).
                        unsafe { data.cast::<u8>().write_volatile(1) };
                        r
                    }
                };
                timed("staging committed and mapped", N, threads, &mapped(D3D12_HEAP_FLAG_NONE));
                timed("staging committed and mapped, not zeroed", N, threads, &mapped(not_zeroed));
            }
            // SAFETY: plain query.
            let info = unsafe { device.GetResourceAllocationInfo(0, &[t]) };
            let per_heap = ((64u64 << 20) / info.SizeInBytes).max(1) as usize;
            let heaps: Vec<ID3D12Heap> = (0..N.div_ceil(per_heap))
                .map(|_| {
                    let desc = D3D12_HEAP_DESC {
                        SizeInBytes: per_heap as u64 * info.SizeInBytes,
                        Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES | not_zeroed,
                        ..Default::default()
                    };
                    let mut heap = None;
                    // SAFETY: plain creation.
                    unsafe { device.CreateHeap(&desc, &mut heap) }.expect("heap");
                    heap.unwrap()
                })
                .collect();
            let place = |i: usize| {
                let mut out: Option<ID3D12Resource> = None;
                let at = (i % per_heap) as u64 * info.SizeInBytes;
                // SAFETY: a part of a live heap no other texture has.
                unsafe { device.CreatePlacedResource(&heaps[i / per_heap], at, &t, D3D12_RESOURCE_STATE_COMMON, None, &mut out) }.expect("placed");
                out.unwrap()
            };
            timed("texture placed in 64 MB heaps", N, 1, &place);
            timed("texture placed in 64 MB heaps", N, 8, &place);
        }
    }
}

#[cfg(test)]
mod alias_copy_tests {
    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::*;

    const WIDTH: u64 = 37;
    const HEIGHT: u32 = 19;
    const LEVELS: u16 = 3;
    const LAYERS: u16 = 2;
    const PARTS: usize = (LEVELS * LAYERS) as usize;

    fn texture(
        device: &ID3D12Device,
        format: DXGI_FORMAT,
        flags: D3D12_RESOURCE_FLAGS,
    ) -> ID3D12Resource {
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: WIDTH,
            Height: HEIGHT,
            DepthOrArraySize: LAYERS,
            MipLevels: LEVELS,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Flags: flags,
            ..Default::default()
        };
        let mut texture = None;
        unsafe {
            device
                .CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES {
                        Type: D3D12_HEAP_TYPE_DEFAULT,
                        ..Default::default()
                    },
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &mut texture,
                )
                .unwrap();
        }
        texture.unwrap()
    }

    fn buffer(
        device: &ID3D12Device,
        heap: D3D12_HEAP_TYPE,
        bytes: u64,
        state: D3D12_RESOURCE_STATES,
        flags: D3D12_RESOURCE_FLAGS,
    ) -> ID3D12Resource {
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: bytes,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: flags,
            ..Default::default()
        };
        let mut buffer = None;
        unsafe {
            device
                .CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES {
                        Type: heap,
                        ..Default::default()
                    },
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    state,
                    None,
                    &mut buffer,
                )
                .unwrap();
        }
        buffer.unwrap()
    }

    fn subresource(texture: &ID3D12Resource, index: usize) -> D3D12_TEXTURE_COPY_LOCATION {
        D3D12_TEXTURE_COPY_LOCATION {
            pResource: unsafe { std::mem::transmute_copy(texture) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: index as u32,
            },
        }
    }

    fn placed(
        buffer: &ID3D12Resource,
        row: &D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    ) -> D3D12_TEXTURE_COPY_LOCATION {
        D3D12_TEXTURE_COPY_LOCATION {
            pResource: unsafe { std::mem::transmute_copy(buffer) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: *row,
            },
        }
    }

    /// Every word a different one, the first few the edges of the shared
    /// exponent format (exponent 0 and 31, all mantissas set, the top bit).
    fn word(part: usize, texel: usize) -> u32 {
        const EDGES: [u32; 8] = [
            0,
            u32::MAX,
            0xf800_0000,
            0x07ff_ffff,
            0x8000_0000,
            0x0000_01ff,
            0x0003_fe00,
            0x07fc_0000,
        ];
        if part == 0 && texel < EDGES.len() {
            return EDGES[texel];
        }
        let mut x = (part as u64) << 32 | texel as u64;
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (x ^ (x >> 31)) as u32
    }

    /// Fills a `written` texture with [`word`]s, copies it into a `read`
    /// one as [`super::alias`] does, straight across or through a buffer,
    /// and reads every level and layer of the result back.
    fn copied(
        written: (DXGI_FORMAT, D3D12_RESOURCE_FLAGS),
        read: (DXGI_FORMAT, D3D12_RESOURCE_FLAGS),
        direct: bool,
    ) -> Vec<Vec<u32>> {
        let host = crate::host::host().unwrap();
        let device = &host.device;
        let from = texture(device, written.0, written.1);
        let to = texture(device, read.0, read.1);
        let mut rows = [[D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default(); PARTS]; 2];
        let mut bytes = [0u64; 2];
        unsafe {
            for (i, texture) in [&from, &to].into_iter().enumerate() {
                device.GetCopyableFootprints(
                    &texture.GetDesc(),
                    0,
                    PARTS as u32,
                    0,
                    Some(rows[i].as_mut_ptr()),
                    None,
                    None,
                    Some(&mut bytes[i]),
                );
            }
        }
        assert_eq!(bytes[0], bytes[1]);
        for (a, b) in rows[0].iter().zip(&rows[1]) {
            assert_eq!(a.Offset, b.Offset);
            let (a, b) = (a.Footprint, b.Footprint);
            assert_eq!((a.Width, a.Height, a.RowPitch), (b.Width, b.Height, b.RowPitch));
        }
        let rows = rows[0];
        let bytes = bytes[0];
        let upload = buffer(
            device,
            D3D12_HEAP_TYPE_UPLOAD,
            bytes,
            D3D12_RESOURCE_STATE_GENERIC_READ,
            D3D12_RESOURCE_FLAG_NONE,
        );
        let back = buffer(
            device,
            D3D12_HEAP_TYPE_READBACK,
            bytes,
            D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_FLAG_NONE,
        );
        let between = buffer(
            device,
            D3D12_HEAP_TYPE_DEFAULT,
            bytes,
            D3D12_RESOURCE_STATE_COMMON,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        );
        unsafe {
            let mut data = std::ptr::null_mut();
            upload.Map(0, None, Some(&mut data)).unwrap();
            for (part, row) in rows.iter().enumerate() {
                let f = row.Footprint;
                for y in 0..f.Height as usize {
                    let line = data
                        .cast::<u8>()
                        .add(row.Offset as usize + y * f.RowPitch as usize)
                        .cast::<u32>();
                    for x in 0..f.Width as usize {
                        line.add(x).write_unaligned(word(part, y * f.Width as usize + x));
                    }
                }
            }
            upload.Unmap(0, None);
        }
        let list = host.new_list().unwrap();
        let cmds = &list.list;
        let (copy_dest, copy_source, common) = (
            D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
            D3D12_RESOURCE_STATE_COMMON,
        );
        unsafe {
            for (part, row) in rows.iter().enumerate() {
                cmds.CopyTextureRegion(&subresource(&from, part), 0, 0, 0, &placed(&upload, row), None);
            }
            cmds.ResourceBarrier(&[crate::host::transition(&from, copy_dest, copy_source)]);
            if direct {
                for part in 0..PARTS {
                    cmds.CopyTextureRegion(&subresource(&to, part), 0, 0, 0, &subresource(&from, part), None);
                }
            } else {
                cmds.ResourceBarrier(&[crate::host::transition(&between, common, copy_dest)]);
                for (part, row) in rows.iter().enumerate() {
                    cmds.CopyTextureRegion(&placed(&between, row), 0, 0, 0, &subresource(&from, part), None);
                }
                cmds.ResourceBarrier(&[crate::host::transition(&between, copy_dest, copy_source)]);
                for (part, row) in rows.iter().enumerate() {
                    cmds.CopyTextureRegion(&subresource(&to, part), 0, 0, 0, &placed(&between, row), None);
                }
            }
            cmds.ResourceBarrier(&[crate::host::transition(&to, copy_dest, copy_source)]);
            for (part, row) in rows.iter().enumerate() {
                cmds.CopyTextureRegion(&placed(&back, row), 0, 0, 0, &subresource(&to, part), None);
            }
        }
        list.close();
        host.execute(&[&list]);
        unsafe { device.GetDeviceRemovedReason().unwrap() };
        let mut parts = Vec::new();
        unsafe {
            let mut data = std::ptr::null_mut();
            back.Map(0, Some(&D3D12_RANGE { Begin: 0, End: bytes as usize }), Some(&mut data))
                .unwrap();
            for row in &rows {
                let f = row.Footprint;
                let mut words = Vec::new();
                for y in 0..f.Height as usize {
                    let line = data
                        .cast::<u8>()
                        .add(row.Offset as usize + y * f.RowPitch as usize)
                        .cast::<u32>();
                    words.extend((0..f.Width as usize).map(|x| line.add(x).read_unaligned()));
                }
                parts.push(words);
            }
            back.Unmap(0, None);
        }
        parts
    }

    /// A copy straight across between the alias formats must leave the
    /// same bits as the copy through a buffer, in both directions, from a
    /// texture the host writes as a render target or with a shader too.
    #[test]
    fn a_direct_alias_copy_keeps_every_bit() {
        if crate::host::host().is_none() {
            eprintln!("skipping alias copy readback: no D3D12 device");
            return;
        }
        let none = D3D12_RESOURCE_FLAG_NONE;
        let shared = DXGI_FORMAT_R9G9B9E5_SHAREDEXP;
        let cases = [
            ((DXGI_FORMAT_R32_UINT, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS), (shared, none)),
            ((DXGI_FORMAT_R32_UINT, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET), (shared, none)),
            ((DXGI_FORMAT_R32_SINT, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS), (shared, none)),
            ((shared, none), (DXGI_FORMAT_R32_UINT, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS)),
            ((shared, none), (DXGI_FORMAT_R32_UINT, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET)),
            ((shared, none), (DXGI_FORMAT_R32_SINT, none)),
        ];
        for (written, read) in cases {
            let direct = copied(written, read, true);
            let through = copied(written, read, false);
            let mut texels = 0;
            for (part, (direct, through)) in direct.iter().zip(&through).enumerate() {
                for (texel, (&d, &t)) in direct.iter().zip(through).enumerate() {
                    let want = word(part, texel);
                    assert_eq!(t, want, "through a buffer, {written:?} to {read:?}, part {part} texel {texel}");
                    assert_eq!(d, want, "straight across, {written:?} to {read:?}, part {part} texel {texel}");
                    texels += 1;
                }
            }
            assert!(texels > 0);
        }
    }
}

#[cfg(test)]
mod prelude_upload_tests {
    use super::claim_upload;
    use std::sync::atomic::{AtomicBool, Ordering::Release};

    #[test]
    fn first_upload_clean_skip_and_immediate_same_frame_reupload() {
        let uploaded = AtomicBool::new(false);
        let dirty = AtomicBool::new(true);
        assert_eq!(claim_upload(&uploaded, &dirty), Some(true));
        assert_eq!(claim_upload(&uploaded, &dirty), None);
        assert_eq!(claim_upload(&uploaded, &dirty), None);
        dirty.store(true, Release);
        assert_eq!(claim_upload(&uploaded, &dirty), Some(false));
        dirty.store(true, Release);
        assert_eq!(claim_upload(&uploaded, &dirty), Some(false));
    }

    #[test]
    fn three_buffer_ring_never_displays_stale_frame() {
        let ring: [(AtomicBool, AtomicBool); 3] =
            std::array::from_fn(|_| (AtomicBool::new(false), AtomicBool::new(true)));
        let mut shown = [0u32; 3];
        let schedule = [
            (0, 1, true),
            (1, 2, true),
            (2, 3, true),
            (0, 4, true),
            (1, 5, true),
            (1, 5, false),
            (2, 6, true),
            (0, 7, true),
            (1, 8, true),
            (2, 9, true),
            (0, 10, true),
            (1, 11, true),
        ];
        for (slot, picture, changed) in schedule {
            let (uploaded, dirty) = &ring[slot];
            if changed {
                dirty.store(true, Release);
            }
            if claim_upload(uploaded, dirty).is_some() {
                shown[slot] = picture;
            }
            assert_eq!(
                shown[slot], picture,
                "slot {slot} shows picture {} instead of {picture}",
                shown[slot]
            );
        }
    }

    #[test]
    fn blind_hash_dedups_within_frame() {
        let turn = |frame: u64| super::turn_due(frame, 0, 0);
        assert!(super::should_blind_hash(10, turn(10), true, 0));
        assert!(!super::should_blind_hash(10, turn(10), true, 11));
        assert!(super::should_blind_hash(11, turn(11), true, 11));
        assert!(super::should_blind_hash(16, turn(16), false, 0));
        assert!(!super::should_blind_hash(16, turn(16), false, 17));
        assert!(!super::should_blind_hash(17, turn(17), false, 17));
        assert!(super::should_blind_hash(24, turn(24), false, 17));
    }

    #[test]
    fn plane_step_skips_static_and_trusts_active_video() {
        let mut last = super::Last::default();
        let d = |seed: u8| super::digest(&[seed; 16]);
        let samples = std::cell::Cell::new(0usize);
        let mut step = |frame: u64, val: u8| {
            last.plane_step(frame, || {
                samples.set(samples.get() + 1);
                d(val)
            })
        };
        assert!(!step(1, 10));
        assert_eq!(samples.get(), 1);
        assert!(!step(1, 10));
        assert_eq!(samples.get(), 1);
        assert!(step(2, 10));
        assert!(step(2, 10));
        assert_eq!(samples.get(), 3);
        assert!(!step(2, 99));
        assert_eq!(samples.get(), 4);
        assert!(!step(2, 99));
        assert_eq!(samples.get(), 4);
        assert!(!step(3, 11));
        assert!(!step(4, 12));
        assert!(!step(5, 13));
        assert_eq!(samples.get(), 7);
        assert!(!step(6, 13));
        assert!(!step(34, 13));
        assert_eq!(samples.get(), 7);
        assert!(step(35, 13));
        assert_eq!(samples.get(), 8);
    }

    #[test]
    fn a_partly_mapped_texture_is_read_again_after_a_write() {
        use super::partial_due;
        assert!(partial_due(None, 100, false));
        assert!(partial_due(None, 100, true));
        assert!(!partial_due(Some(100), 100, true));
        assert!(partial_due(Some(100), 101, true));
        assert!(!partial_due(Some(100), 101, false));
        assert!(!partial_due(Some(100), 129, false));
        assert!(partial_due(Some(100), 130, false));
    }
}

#[cfg(test)]
mod kept_mip_tests {
    use super::{kept_evict, kept_limit, parse_kept_cap};

    #[test]
    fn the_mip_ceiling_scales_with_the_target_and_honours_explicit_limits() {
        assert_eq!(kept_limit(Some(0), None), 128 << 20);
        assert_eq!(kept_limit(Some(7680 << 20), None), 320 << 20);
        assert_eq!(kept_limit(Some(u64::MAX), None), 512 << 20);
        assert_eq!(kept_limit(Some(7680 << 20), Some(0)), 0);
        assert_eq!(kept_limit(Some(7680 << 20), Some(1024 << 20)), 1024 << 20);
    }

    #[test]
    fn with_no_card_budget_only_an_explicit_limit_keeps_anything() {
        assert_eq!(kept_limit(None, None), 0);
        // VICTORY_KEPT_MIPS_MB still takes precedence.
        assert_eq!(kept_limit(None, Some(256 << 20)), 256 << 20);
        assert_eq!(kept_limit(None, Some(0)), 0);
    }

    #[test]
    fn the_cap_is_megabytes_and_unset_or_unreadable_is_no_cap() {
        assert_eq!(parse_kept_cap(None), None);
        assert_eq!(parse_kept_cap(Some("")), None);
        assert_eq!(parse_kept_cap(Some("lots")), None);
        assert_eq!(parse_kept_cap(Some("-1")), None);
        assert_eq!(parse_kept_cap(Some(" 512 ")), Some(512 << 20));
        assert_eq!(parse_kept_cap(Some("0")), Some(0));
        assert_eq!(parse_kept_cap(Some("128")), Some(128 << 20));
        // Never overflows: a huge value is held to 1 TiB.
        assert_eq!(parse_kept_cap(Some("18446744073709551615")), Some(1 << 40));
    }

    #[test]
    fn eviction_is_oldest_first_and_stops_at_the_ask() {
        // (moment, bytes), oldest first.
        let kept = [(1u64, 100u64), (2, 200), (3, 300)];
        // Under the ceiling and nothing asked: nothing goes.
        assert_eq!(kept_evict(&kept, 1000, 0, 0), (0, 0));
        // The ceiling alone: drop oldest until the rest fits (600 > 250 drops
        // 100, 500 > 250 drops 200, 300 > 250 drops 300, 0 fits).
        assert_eq!(kept_evict(&kept, 250, 0, 0), (3, 600));
        // The ask alone: free 0 < 250 drops 100 (free 100), then 200 (free
        // 300 >= 250): stops, oldest first, the newest stays.
        assert_eq!(kept_evict(&kept, 1000, 250, 0), (2, 300));
        // Free already meets the ask: nothing goes.
        assert_eq!(kept_evict(&kept, 1000, 250, 250), (0, 0));
        // A starting free counts toward the ask.
        assert_eq!(kept_evict(&kept, 1000, 250, 150), (1, 100));
    }

    #[test]
    fn a_zero_ceiling_disables_the_cache_and_an_empty_one_drops_nothing() {
        let kept = [(1u64, 100u64), (2, 200)];
        assert_eq!(kept_evict(&kept, 0, 0, 0), (2, 300));
        assert_eq!(kept_evict(&[], 0, 1000, 0), (0, 0));
        assert_eq!(kept_evict(&[], 100, 0, 0), (0, 0));
    }
}
