//! A stand-in for the indirect light the title traces rays for.
//!
//! With the ray-tracing structure builder off (`crate::pipeline::builder_runs`)
//! the title's rays find nothing. Its program that resolves the diffuse light
//! of its screen probes (its temporal resolve) then leaves the
//! sky's light outdoors, nothing indoors (walls are black where no lamp or
//! sun reaches) and, in blocks of the picture's tiles, what the probes'
//! memory held. Right after that program the light is raised to an estimate
//! and bounded by a multiple of it.
//!
//! That a stand-in can be put there, and in which of the program's images,
//! is beloooo's find (VIctory-Belobug-AMD, 06031237, 4f45ab88, cd9f78ce,
//! GPL-3.0-or-later), which puts a constant there, shaded in creases from the
//! scene's depth. The estimate here is worked out from the frame instead, so
//! it follows the hour, the room and its lamps by itself: the light the
//! visible surfaces send out (the title keeps it for its own screen traces:
//! its radiance cache, the frame before) is averaged in 64x36
//! cells, and every point gets the mean of the cells weighted by the share of
//! its surroundings they cover, as a directional value (first-order harmonics
//! at 160x90 points, taken between them by depth).
//!
//! What it assumes: what is not on screen sends out what is (with a slow
//! mean of the last seconds, so that turning into a dark corner is not black
//! at once). No occlusion but the creases'.
//!
//! `VICTORY_AMBIENT`:
//! - unset or `0`/`off`: the title's own output.
//! - a number: that share of the estimate (1: all of it).
//! - `constant:<level>`: the constant, as beloooo's fork has it.
//!
//! `VICTORY_AMBIENT_SHADE=<strength>,<radius in metres>` sets the creases.
//! `VICTORY_AMBIENT_ONCE=1`: one bounce of the title's own light, without the
//! stand-in's light coming back to it ([`once`]).
//!
//! The air of a room is lit by the same probes: without rays they hold the
//! sky's light indoors too, a brown veil at sunset. `VICTORY_AMBIENT_AIR`
//! bounds what the air scatters by a multiple of the light around.
//!
//! Reflections are traced too, at half the picture's size: rays the
//! title's screen-space march resolves take the
//! light seen on screen; the others go to the structures, find nothing, and
//! The miss program gives each the sky's light from the sky's cube maps (in a
//! heavy scene frame of a capture: 10 to 30 against 0.01 to 0.1 for the room
//! the eyes and floors are in, and blue). `VICTORY_AMBIENT_SPECULAR` puts in,
//! right after that program, the same estimate taken along the reflected
//! direction ([`Role::Miss`]); the screen-space resolve that comes next
//! still writes what it found over it.

use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use std::sync::{LazyLock, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::s;

use crate::host::{HostList, host};

/// Programs of the title the stand-in follows.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Role {
    /// Resolves the diffuse light.
    Resolve,
    /// Keeps the light visible surfaces send out.
    Radiance,
    /// Adds the lamps' light to what the air scatters (the last program
    /// that writes that volume before it is summed up along the view).
    Air,
    /// Gives the reflection rays that found nothing the sky's light (not the
    /// volumetric nor the screen probes' miss programs).
    Miss,
}

/// A program's name in the title's shader container, kept as its length and
/// FNV-1a hash only: no names of the title are in this repository. Every name
/// looked for starts with the compute prefix `CS_`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Name {
    pub len: usize,
    pub fnv: u64,
}

/// FNV-1a, 64 bits.
pub(crate) const fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325_u64;
    let mut i = 0;
    while i < bytes.len() {
        h = (h ^ bytes[i] as u64).wrapping_mul(0x0100_0000_01b3);
        i += 1;
    }
    h
}

/// The places in `container` where `name` starts.
pub(crate) fn starts(container: &[u8], name: Name) -> impl Iterator<Item = usize> + '_ {
    static PREFIX: LazyLock<memchr::memmem::Finder<'static>> = LazyLock::new(|| memchr::memmem::Finder::new(b"CS_"));
    PREFIX
        .find_iter(container)
        .filter(move |&at| container.get(at..at + name.len).is_some_and(|w| fnv1a(w) == name.fnv))
}

/// Whether `container` holds `name` anywhere.
pub(crate) fn holds(container: &[u8], name: Name) -> bool {
    starts(container, name).next().is_some()
}

/// The names the stand-in follows, from the title profile's `ambient.*`
/// roles (`resolve`, `radiance`, `air`, `miss`); a role the profile does not
/// name is followed by nothing.
struct Names {
    resolve: Option<Name>,
    radiance: Option<Name>,
    air: Option<Name>,
    /// Followed by the eight hex digits of a variant's hash and `_`.
    miss: Option<Name>,
}

/// The title profile's names, read once.
fn title_names() -> &'static Names {
    static NAMES: std::sync::OnceLock<Names> = std::sync::OnceLock::new();
    NAMES.get_or_init(|| {
        let names = Names {
            resolve: crate::title::name("ambient.resolve"),
            radiance: crate::title::name("ambient.radiance"),
            air: crate::title::name("ambient.air"),
            miss: crate::title::name("ambient.miss"),
        };
        if names.resolve.is_none() && names.radiance.is_none() && names.air.is_none() && names.miss.is_none() {
            crate::title::without("the stand-in for indirect light and reflections");
        }
        names
    })
}

/// The program's part in this, by its name in the container.
pub(crate) fn role(container: &[u8]) -> Option<Role> {
    role_in(container, title_names())
}

fn role_in(container: &[u8], names: &Names) -> Option<Role> {
    let holds = |name: Option<Name>| name.is_some_and(|name| holds(container, name));
    if holds(names.resolve) {
        Some(Role::Resolve)
    } else if holds(names.radiance) {
        Some(Role::Radiance)
    } else if holds(names.air) {
        Some(Role::Air)
    } else if names.miss.is_some_and(|name| is_miss(container, name)) {
        Some(Role::Miss)
    } else {
        None
    }
}

/// The miss program's name, then the eight hex digits of a variant's hash and `_`.
fn is_miss(container: &[u8], name: Name) -> bool {
    starts(container, name).any(|at| {
        container
            .get(at + name.len..at + name.len + 9)
            .is_some_and(|w| w[..8].iter().all(u8::is_ascii_hexdigit) && w[8] == b'_')
    })
}

/// Where the resolve writes the diffuse light (R9G9B9E5 as 32-bit integers)
/// and reads the scene's depth, and where the other writes the light of
/// visible surfaces: root parameter and place in its table, in dwords.
pub(crate) const LIGHT: (u8, u32) = (1, 176);
pub(crate) const DEPTH: (u8, u32) = (0, 464);
pub(crate) const RADIANCE: (u8, u32) = (1, 16);
/// Where the light the air scatters is.
pub(crate) const AIR: (u8, u32) = (1, 32);
/// Where the miss program writes the reflected light (R11G11B10, half the
/// picture's size) and where it reads the depth it is given (a 32-bit depth
/// of the picture's size).
pub(crate) const MISS_LIGHT: (u8, u32) = (1, 104);
pub(crate) const MISS_DEPTH: (u8, u32) = (0, 1000);
/// The miss program's first root constant: which surfaces its rays are of.
pub(crate) const MISS_OPAQUE: u32 = 0;
pub(crate) const MISS_ALPHA: u32 = 1;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Set {
    Off,
    Estimate(f32),
    Constant(f32),
}

fn parse(set: &str) -> Set {
    let set = set.trim();
    let number = |t: &str| t.trim().parse::<f32>().ok().filter(|v| v.is_finite() && *v > 0.0);
    match set.strip_prefix("constant:") {
        Some(level) => number(level).map_or(Set::Off, Set::Constant),
        None => number(set).map_or(Set::Off, Set::Estimate),
    }
}

fn set() -> Set {
    static SET: OnceLock<Set> = OnceLock::new();
    *SET.get_or_init(|| parse(&std::env::var("VICTORY_AMBIENT").unwrap_or_default()))
}

/// Whether a stand-in is on (for the diffuse light or for reflections):
/// set, and the title's rays find nothing.
pub(crate) fn on() -> bool {
    (set() != Set::Off || specular().is_some()) && !crate::pipeline::builder_runs()
}

/// `VICTORY_AMBIENT_SPECULAR=<share>[,<sky>]`: reflections whose rays found
/// nothing take `share` of the estimate along the reflected direction
/// instead of the sky's light; `sky` (0 to 1, 0 if not given) of them stays
/// the title's sky, made no brighter than the estimate. Unset or 0: the
/// title's sky.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Specular {
    share: f32,
    sky: f32,
}

fn parse_specular(set: &str) -> Option<Specular> {
    let mut parts = set.split(',').map(|t| t.trim().parse::<f32>().ok().filter(|v| v.is_finite()));
    let share = parts.next().flatten().filter(|v| *v > 0.0)?;
    let sky = parts.next().flatten().map_or(0.0, |v| v.clamp(0.0, 1.0));
    Some(Specular { share, sky })
}

fn specular() -> Option<Specular> {
    static SET: OnceLock<Option<Specular>> = OnceLock::new();
    *SET.get_or_init(|| parse_specular(&std::env::var("VICTORY_AMBIENT_SPECULAR").unwrap_or_default()))
}

/// Whether the reflections' stand-in reads the depth plane of the frame's
/// depth-stencil target where the frame's table has it, before the place the
/// miss program names (on unless `VICTORY_AMBIENT_MISS_DEPTH=usual`).
///
/// In play on the Series S profile (a capture of an interior) the program's
/// own place held a depth-stencil texture of the picture's
/// size that nothing in the frame wrote: all zeros, so every point was "sky",
/// the stand-in changed nothing, and floors, table tops and glass reflected
/// the sky's light as a white-blue grain. The depth-stencil target's depth
/// plane was in the same table and held the picture's depth.
pub(crate) fn miss_frame_depth() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| !std::env::var("VICTORY_AMBIENT_MISS_DEPTH").is_ok_and(|v| v.trim() == "usual"))
}

/// `VICTORY_AMBIENT_ONCE=1`: the estimate is one bounce of the light the
/// title's own lighting put there, not of the stand-in's too.
///
/// The light the visible surfaces send out (the estimate's source) is that of
/// the frame before, which the stand-in had raised: its own light comes back
/// to it, reflected. With a share `level` of what surfaces send out, and
/// surfaces sending out a share `a` of the light they get (`e` their own),
/// the light settles at `level * e / (1 - level * a)` instead of
/// `level * (a * l + e)`: at 0.8 and walls that send out 0.6, 1.9 times
/// one bounce, more near pale surfaces and lamps (the overexposed rooms).
/// With this switch the raise notes, at the 25 places of each cell that the
/// next keep reads, which share of the light there is the title's own; the
/// keep counts each place's light by that share. Light that is the
/// surface's own (lamps) is counted down as well where the stand-in raised
/// it: shortcut, no albedo to tell the two apart.
fn once() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_AMBIENT_ONCE").is_some_and(|v| v == "1"))
}

/// The most the air scatters, as a multiple of the light around
/// (`VICTORY_AMBIENT_AIR=<multiple>`; unset or 0: what the title has).
fn air() -> f32 {
    static SET: OnceLock<f32> = OnceLock::new();
    *SET.get_or_init(|| {
        let set = std::env::var("VICTORY_AMBIENT_AIR").unwrap_or_default();
        set.trim().parse().ok().filter(|v: &f32| v.is_finite() && *v > 0.0).unwrap_or(0.0)
    })
}

/// Which colours of what the probes' memory held are taken as garbage and dropped
/// (`VICTORY_AMBIENT_FILTER`): 0 none; 1 magenta and deep blue, as before; 2 (unset) neon green
/// too. The green clause after VIctory-xmem 5a60834 (lobomfz; ported there from coastingVI by
/// way of dfmbrollins/victory-linux-nvidia; GPL-3.0-or-later, as this).
fn garbage() -> u32 {
    static SET: OnceLock<u32> = OnceLock::new();
    *SET.get_or_init(|| {
        let set = std::env::var("VICTORY_AMBIENT_FILTER").unwrap_or_default();
        let kinds = set.trim().parse().ok().filter(|v: &u32| *v <= 2).unwrap_or(2);
        tracing::info!(kinds, "probe colours taken as garbage: 0 none, 1 magenta and deep blue, 2 neon green too (VICTORY_AMBIENT_FILTER)");
        kinds
    })
}

/// Strength and radius of the creases' shade.
fn shade() -> [f32; 2] {
    static SET: OnceLock<[f32; 2]> = OnceLock::new();
    *SET.get_or_init(|| {
        let mut shade = [1.0, 0.6];
        let set = std::env::var("VICTORY_AMBIENT_SHADE").unwrap_or_default();
        for (to, v) in shade.iter_mut().zip(set.split(',')) {
            if let Ok(v) = v.trim().parse() {
                *to = v;
            }
        }
        shade
    })
}


/// Bytes of the cells' buffer and of the points'.
const CELLS: u64 = 64 * 36;
const CELL_BYTES: u64 = (2 * CELLS + 1 + 25 * CELLS + 1) * 16;
const POINT_BYTES: u64 = 160 * 90 * 48;
/// Bytes of the depth kept: a float a texel, up to 2560x1440 (a larger depth
/// is not kept, and the reflections read the frame's own alone, as before).
const DEPTH_BYTES: u64 = 2560 * 1440 * 4;

struct Pass {
    root: ID3D12RootSignature,
    keep: ID3D12PipelineState,
    mean: ID3D12PipelineState,
    place: ID3D12PipelineState,
    gather: ID3D12PipelineState,
    raise: ID3D12PipelineState,
    air: ID3D12PipelineState,
    reflect: ID3D12PipelineState,
    keep_depth: ID3D12PipelineState,
    cells: ID3D12Resource,
    points: ID3D12Resource,
    depths: ID3D12Resource,
    /// The floor's counts: the buffer bound for them, and its mapping if the host can read it
    /// ([`floor_line`]; without one the floor is off and a buffer of the card's own is bound).
    stats: Option<(ID3D12Resource, Option<usize>)>,
}
// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Pass {}
// SAFETY: as above.
unsafe impl Sync for Pass {}

fn make(device: &ID3D12Device, buffer: impl Fn(u64) -> Option<ID3D12Resource>) -> windows::core::Result<Pass> {
    let mut root: Option<ID3D12RootSignature> = None;
    let mut pipeline = |part: &str, entry| -> windows::core::Result<ID3D12PipelineState> {
        let code = crate::host::compile(&crate::shader_sources::ambient_source(part), entry, s!("cs_5_1"))?;
        // SAFETY: the root signature is inside the shader; plain creations.
        unsafe {
            if root.is_none() {
                root = Some(device.CreateRootSignature(0, &code)?);
            }
            let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
                ..Default::default()
            };
            device.CreateComputePipelineState(&desc)
        }
    };
    let keep = pipeline("KEEP", s!("keep"))?;
    let mean = pipeline("KEEP", s!("mean"))?;
    let place = pipeline("PLACE", s!("place"))?;
    let gather = pipeline("GATHER", s!("gather"))?;
    let raise = pipeline("RAISE", s!("raise"))?;
    let air = pipeline("AIR", s!("clear_air"))?;
    let reflect = pipeline("REFLECT", s!("reflect_light"))?;
    let keep_depth = pipeline("RAISE", s!("keep_depth"))?;
    let made = |bytes| buffer(bytes).ok_or_else(windows::core::Error::empty);
    Ok(Pass {
        root: root.ok_or_else(windows::core::Error::empty)?,
        keep,
        mean,
        place,
        gather,
        raise,
        air,
        reflect,
        keep_depth,
        cells: made(CELL_BYTES)?,
        points: made(POINT_BYTES)?,
        depths: made(DEPTH_BYTES)?,
        stats: None,
    })
}

fn pass() -> Option<&'static Pass> {
    static PASS: OnceLock<Option<Pass>> = OnceLock::new();
    PASS.get_or_init(|| {
        let host = host()?;
        let mut pass = make(&host.device, |bytes| host.uav_buffer(bytes))
            .inspect_err(|e| tracing::warn!(error = %e, "no stand-in for the indirect light"))
            .ok()?;
        // (Bound always, a small buffer of ours; written only with the floor on. One the host
        // reads if it can be made, else one of the card's own, and the floor stays off.)
        pass.stats = host
            .shared_buffer(STATS_BYTES)
            .map(|(buffer, data)| {
                // SAFETY: a fresh mapping of at least that many bytes.
                unsafe { std::ptr::write_bytes(data, 0, STATS_BYTES as usize) };
                (buffer, Some(data as usize))
            })
            .or_else(|| host.uav_buffer(STATS_BYTES).map(|buffer| (buffer, None)));
        pass.stats.is_some().then_some(pass)
    })
    .as_ref()
}

/// Bytes of the floor's counts (five words, and one spare).
const STATS_BYTES: u64 = 24;

/// The room's floor for the estimate (`VICTORY_AMBIENT_FLOOR=<share>`, e.g. 0.6; off by default):
/// in a close view (under three metres, fully from one metre) the indirect light is not let under
/// `share` of the light the room was seen to send out. The estimate is taken from the view: a wall
/// that fills it sends out what is already dark, and the estimate followed it down within a second
/// (a close view at a wall turned dark, grainy and blue, its figure black). The floor follows the
/// room's slow mean while the view is three metres or more deep, down as well as up (a dark room,
/// the night: a dark floor); closer, it keeps what it had until a view is open again, never under
/// the slow mean. A view with too little depth to tell (under a quarter of 144 points: a close shot
/// whose depth this pass does not see read as all sky, 50 m deep) keeps the floor and how close
/// the view was. A cut straight from a bright place into a close view of a dark one keeps the
/// bright floor until the view opens.
///
/// `VICTORY_AMBIENT_FLOOR=<share>,<least>`: in a close view the light is not under `least` either,
/// in the units of `VICTORY_AMBIENT=constant:<x>` (`0.3` lit the close view where the floor alone
/// did not: its level had fallen with the view's depth misread, 2026-12-02).
///
/// Before (2026-12-02): the floor halved in about 8 s in a close view and followed the slow mean
/// when the view read as all sky: in a close shot it fell from 7.4 to 1.9 in 20 s, then to 0.
fn floor_set() -> Floor {
    static SET: OnceLock<Floor> = OnceLock::new();
    *SET.get_or_init(|| parse_floor(std::env::var("VICTORY_AMBIENT_FLOOR").ok().as_deref()))
}

/// [`floor_set`]: the floor's share of the room's light (0: off) and the least light in a close
/// view (0: none).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Floor {
    share: f32,
    least: f32,
}

/// [`floor_set`] from the switch's value: a share from 0 (off) to 1, and the least light (0 to 4).
fn parse_floor(v: Option<&str>) -> Floor {
    let number = |s: Option<&str>| s.and_then(|v| v.trim().parse::<f32>().ok()).filter(|v| v.is_finite() && *v > 0.0);
    let mut parts = v.unwrap_or("").split(',');
    let share = number(parts.next()).map_or(0.0, |v| v.min(1.0));
    let least = if share > 0.0 { number(parts.next()).map_or(0.0, |v| v.min(4.0)) } else { 0.0 };
    Floor { share, least }
}

/// The floor's line every 5 s while it is on: frames, those in which it rose over the room's mean
/// (it lit a close view), its level and the view's distance at the last frame.
fn floor_line(stats: usize) {
    static LAST: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let now = std::time::Instant::now();
    if last.is_some_and(|t| now.duration_since(t).as_secs() < 5) {
        return;
    }
    *last = Some(now);
    let p = stats as *mut u32;
    // SAFETY: the mapping of our four words; the card may be writing (a count read early is read
    // whole the next time).
    let [frames, rose, level, dist, held] = std::array::from_fn(|k| unsafe { p.add(k).read_volatile() });
    // SAFETY: as above.
    unsafe {
        p.write_volatile(0);
        p.add(1).write_volatile(0);
        p.add(4).write_volatile(0);
    }
    if frames > 0 {
        let Floor { share, least } = floor_set();
        tracing::info!(
            frames,
            rose,
            held,
            level = f32::from_bits(level),
            distance_m = f32::from_bits(dist),
            "ambient floor (VICTORY_AMBIENT_FLOOR={share},{least}), last 5 s: in {rose} of {frames} frames it lit a close view; \
             in {held} the view had too little depth to tell how far it is (the floor held); its level {:.3}, the view {:.1} m deep",
            f32::from_bits(level),
            f32::from_bits(dist)
        );
    }
}

fn uav_barrier(list: &ID3D12GraphicsCommandList) {
    let barrier = D3D12_RESOURCE_BARRIER { Type: D3D12_RESOURCE_BARRIER_TYPE_UAV, ..Default::default() };
    // SAFETY: an open list; the barrier names no resource.
    unsafe { list.ResourceBarrier(&[barrier]) };
}

/// The depth kept (`keep_depth`): its size (width in the upper half; 0: none
/// yet) and the frame it was kept in.
static DEPTH_KEPT: AtomicU64 = AtomicU64::new(0);
static DEPTH_KEPT_IN: AtomicU64 = AtomicU64::new(0);

/// Whether the reflections' stand-in reads the depth kept by the diffuse one
/// beside the depth as it is when the miss program runs
/// (`VICTORY_AMBIENT_SPECULAR_KEPT_DEPTH=0`: the frame's own alone, as before).
fn kept_depth() -> bool {
    crate::toggled!("VICTORY_AMBIENT_SPECULAR_KEPT_DEPTH")
}

/// Whether the light of a frame has been kept: the estimate has something
/// to begin with.
static KEPT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// What the passes read and write, as views in the heap the list has set.
pub(crate) struct Views {
    /// The image the title's program just wrote.
    pub(crate) image: D3D12_GPU_DESCRIPTOR_HANDLE,
    /// The scene's depth, for [`Role::Resolve`].
    pub(crate) depth: D3D12_GPU_DESCRIPTOR_HANDLE,
    /// The size of the image, and how many slices it has.
    pub(crate) size: [u32; 2],
    pub(crate) slices: u32,
    /// The size of the depth (the image's but for [`Role::Miss`]).
    pub(crate) depth_size: [u32; 2],
}

/// For the line every ten seconds: what the stand-in for reflections did.
struct Said {
    /// Dispatches of the miss program it followed, frames they were in,
    /// and those it left as they were: of a layer it does not follow
    /// ([`follows_layer`]; their layer values in [`LEFT_LAYERS`]), and before a
    /// frame's light was kept (or no tables).
    ran: AtomicU64,
    frames: AtomicU64,
    left: AtomicU64,
    not_ready: AtomicU64,
    last_frame: AtomicU64,
    /// Bit 0 opaque surfaces, 1 alpha, 2 water, 3 others.
    layers: AtomicU64,
}

static SAID_MISS: Said = Said {
    ran: AtomicU64::new(0),
    frames: AtomicU64::new(0),
    left: AtomicU64::new(0),
    not_ready: AtomicU64::new(0),
    last_frame: AtomicU64::new(u64::MAX),
    layers: AtomicU64::new(0),
};

/// What came of a dispatch of the miss program, counted for the line.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum MissNote {
    Ran(u32),
    /// Left as the title had it: a dispatch of this layer value (the miss program's first root
    /// constant; `u32::MAX` if it could not be read), which is not followed.
    Left(u32),
    NotReady,
}

/// The layer values of the miss dispatches left as the title had them, with their counts since the
/// last line: each value is said once when first seen, the counts in the ten-second line. At most
/// [`LEFT_LAYERS_MOST`] values; past them (a constant that is not a layer, say) the rest are
/// counted together as others, said once.
static LEFT_LAYERS: Mutex<Vec<(u32, u64)>> = Mutex::new(Vec::new());

/// Distinct layer values [`LEFT_LAYERS`] keeps.
const LEFT_LAYERS_MOST: usize = 16;

/// Miss dispatches left past [`LEFT_LAYERS_MOST`] values, since the last line.
static LEFT_OTHERS: AtomicU64 = AtomicU64::new(0);

/// Whether miss dispatches of layer `layer` are followed besides opaque surfaces and the alpha
/// layer (`VICTORY_AMBIENT_SPECULAR_LAYERS=<values>`, comma-separated, as the reflections' line
/// names them; none by default). The layers left are those whose depth is not of the surface the
/// ray leaves (a layer drawn over another surface keeps that surface's depth), so the reflected
/// direction the estimate is taken along would be wrong there; a layer named here is followed as opaque surfaces are, for one whose
/// misses keep the sky's light where a room's belongs.
pub(crate) fn follows_layer(layer: u32) -> bool {
    static LAYERS: OnceLock<Vec<u32>> = OnceLock::new();
    LAYERS.get_or_init(|| parse_layers(std::env::var("VICTORY_AMBIENT_SPECULAR_LAYERS").ok().as_deref())).contains(&layer)
}

/// [`follows_layer`]'s values from the switch (decimal or `0x` hex; anything else is ignored).
fn parse_layers(v: Option<&str>) -> Vec<u32> {
    v.unwrap_or("")
        .split(',')
        .filter_map(|s| {
            let s = s.trim();
            match s.strip_prefix("0x") {
                Some(hex) => u32::from_str_radix(hex, 16).ok(),
                None => s.parse().ok(),
            }
        })
        .collect()
}

/// Counts what came of a dispatch of the miss program; every ten seconds an
/// info line says it, so a run shows that the stand-in ran and where.
pub(crate) fn note_miss(note: MissNote) {
    use AtomicOrdering::Relaxed;
    if specular().is_none() {
        return;
    }
    let s = &SAID_MISS;
    match note {
        MissNote::Ran(layer) => {
            s.ran.fetch_add(1, Relaxed);
            s.layers.fetch_or(1 << layer.min(3), Relaxed);
            let frame = crate::frame::current();
            if s.last_frame.swap(frame, Relaxed) != frame {
                s.frames.fetch_add(1, Relaxed);
            }
        }
        MissNote::Left(layer) => {
            s.left.fetch_add(1, Relaxed);
            let mut left = LEFT_LAYERS.lock().unwrap_or_else(|e| e.into_inner());
            let full = left.len() >= LEFT_LAYERS_MOST;
            match left.iter_mut().find(|(l, _)| *l == layer) {
                Some(entry) => entry.1 += 1,
                None if full => {
                    if LEFT_OTHERS.fetch_add(1, Relaxed) == 0 {
                        static SAID: std::sync::Once = std::sync::Once::new();
                        SAID.call_once(|| {
                            tracing::info!(
                                most = LEFT_LAYERS_MOST,
                                "miss dispatches of more layer values than are named: the rest are counted together as others"
                            );
                        });
                    }
                }
                None => {
                    tracing::info!(
                        layer = format_args!("{layer:#x}"),
                        "a miss dispatch of a layer the reflections' stand-in does not follow: left with the title's own \
                         light (the sky's where its rays find nothing; VICTORY_AMBIENT_SPECULAR_LAYERS follows it)"
                    );
                    left.push((layer, 1));
                }
            }
        }
        MissNote::NotReady => {
            s.not_ready.fetch_add(1, Relaxed);
        }
    }
    static LAST: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let now = std::time::Instant::now();
    let Some(since) = *last else {
        *last = Some(now);
        return;
    };
    if now.duration_since(since).as_secs_f32() < 10.0 {
        return;
    }
    *last = Some(now);
    let layers = s.layers.swap(0, Relaxed);
    let named: Vec<&str> = [(1, "opaque"), (2, "alpha"), (4, "water"), (8, "other")]
        .iter()
        .filter(|(bit, _)| layers & bit != 0)
        .map(|(_, name)| *name)
        .collect();
    let Specular { share, sky } = specular().unwrap_or(Specular { share: 0.0, sky: 0.0 });
    let by_layer: Vec<String> = {
        let mut left = LEFT_LAYERS.lock().unwrap_or_else(|e| e.into_inner());
        let mut said: Vec<String> = left.iter().filter(|(_, n)| *n > 0).map(|(l, n)| format!("{n} of layer {l:#x}")).collect();
        let others = LEFT_OTHERS.swap(0, Relaxed);
        if others > 0 {
            said.push(format!("{others} of other values"));
        }
        for entry in left.iter_mut() {
            entry.1 = 0;
        }
        said
    };
    tracing::info!(
        "a stand-in for reflections (VICTORY_AMBIENT_SPECULAR={share},{sky}) in the last {:.0} s: \
         {} frames, {} dispatches of the miss program followed (surfaces: {}), each by an estimate along \
         the reflected direction put in right after it (before the screen-space resolve); {} of layers it does not \
         follow ({}) and {} before a frame's light was kept left as the title had them",
        now.duration_since(since).as_secs_f32(),
        s.frames.swap(0, Relaxed),
        s.ran.swap(0, Relaxed),
        if named.is_empty() { "none".to_owned() } else { named.join(", ") },
        s.left.swap(0, Relaxed),
        if by_layer.is_empty() { "-".to_owned() } else { by_layer.join(", ") },
        s.not_ready.swap(0, Relaxed),
    );
}

/// By the title's program followed (resolve, radiance, air, miss): how often
/// the stand-in recorded its passes after it, how often it left the title's
/// output as it was because no frame's light had been kept yet, and the frame
/// of the first time it recorded (`u64::MAX`: never).
static FOLLOWED: [[AtomicU64; 2]; 4] = [const { [const { AtomicU64::new(0) }; 2] }; 4];
static FOLLOWED_FIRST: [AtomicU64; 4] = [const { AtomicU64::new(u64::MAX) }; 4];

/// Counts a call of [`after`] for `role`; every ten seconds an info line says
/// the counts since the start. A room left dark (the walls unlit where no
/// lamp reaches: one start in four or five from the same save, 2026-12-01)
/// is told from a lit one by it: whether the diffuse resolve was followed at
/// all, from which frame on, and whether the light was kept before it.
fn note_role(role: Role, recorded: bool) {
    use AtomicOrdering::Relaxed;
    let at = match role {
        Role::Resolve => 0,
        Role::Radiance => 1,
        Role::Air => 2,
        Role::Miss => 3,
    };
    FOLLOWED[at][usize::from(!recorded)].fetch_add(1, Relaxed);
    if recorded {
        let _ = FOLLOWED_FIRST[at].compare_exchange(u64::MAX, crate::frame::current(), Relaxed, Relaxed);
    }
    static LAST: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let now = std::time::Instant::now();
    if last.is_some_and(|since| now.duration_since(since).as_secs_f32() < 10.0) {
        return;
    }
    *last = Some(now);
    let n = |at: usize, which: usize| FOLLOWED[at][which].load(Relaxed);
    let first = |at: usize| match FOLLOWED_FIRST[at].load(Relaxed) {
        u64::MAX => "never".to_owned(),
        frame => format!("first in frame {frame}"),
    };
    tracing::info!(
        "the indirect light's stand-in since the start (frame {} now): the surfaces' light kept {} times ({}); the diffuse \
         resolve raised {} times ({}) and left as the title had it {} times before a frame's light was kept; the air's \
         light {} times ({}); reflections {} times ({}), {} left before a frame's light was kept",
        crate::frame::current(),
        n(1, 0),
        first(1),
        n(0, 0),
        first(0),
        n(0, 1),
        n(2, 0),
        first(2),
        n(3, 0),
        first(3),
        n(3, 1),
    );
}

/// After the title's program of that role, in `list` with the program's view
/// heap set. Replaces the list's compute root signature and pipeline; false
/// if it recorded nothing.
pub(crate) fn after(list: &HostList, role: Role, views: &Views) -> bool {
    use std::sync::atomic::Ordering;
    let Some(pass) = pass() else {
        return false;
    };
    // The share of the estimate, and the constant (for reflections: the
    // share of the title's sky kept); the keep runs for either stand-in.
    let (level, constant) = match (role, set(), specular()) {
        (Role::Miss, _, Some(s)) => (s.share, s.sky),
        (Role::Miss, _, None) => return false,
        (Role::Radiance, Set::Off, Some(_)) => (0.0, 0.0),
        (_, Set::Off, _) => return false,
        (_, Set::Estimate(level), _) => (level, 0.0f32),
        (_, Set::Constant(level), _) => (0.0, level),
    };
    let estimate = role == Role::Miss || constant == 0.0;
    if role != Role::Radiance && estimate && !KEPT.load(Ordering::Relaxed) {
        if role == Role::Miss {
            note_miss(MissNote::NotReady);
        }
        note_role(role, false);
        return false;
    }
    if role == Role::Air && (constant > 0.0 || air() == 0.0) {
        return false;
    }
    note_role(role, true);
    static SAID: Mutex<u32> = Mutex::new(0);
    {
        let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
        if *said < 5 {
            *said += 1;
            tracing::info!(?role, size = ?views.size, level, constant, "a stand-in for the indirect light");
        }
    }
    list.keep(&pass.cells);
    list.keep(&pass.points);
    list.keep(&pass.depths);
    if let Some((stats, _)) = &pass.stats {
        list.keep(stats);
    }
    let size_word = u64::from(views.depth_size[0]) << 32 | u64::from(views.depth_size[1]);
    let frame = crate::frame::current();
    // The depth kept, if it is of this size and of this frame or the two before.
    let kept = role == Role::Miss
        && kept_depth()
        && DEPTH_KEPT.load(Ordering::Relaxed) == size_word
        && frame.wrapping_sub(DEPTH_KEPT_IN.load(Ordering::Relaxed)) <= 2;
    let [strength, radius] = shade();
    let floats = [level, constant, strength, radius, 0.1, 0.45];
    let mut words = [0u32; 16];
    for (to, v) in words.iter_mut().zip(floats) {
        *to = v.to_bits();
    }
    words[6] = views.depth_size[0];
    words[7] = views.depth_size[1];
    words[8] = 0.04f32.to_bits();
    words[9] = 4.0f32.to_bits();
    words[10] = air().to_bits();
    words[11] = if once() { 1.0f32 } else { 0.0 }.to_bits();
    words[12] = u32::from(kept);
    words[13] = garbage();
    // (Off without memory the host reads its counts from.)
    let Floor { share: floor, least } = if matches!(pass.stats, Some((_, Some(_)))) { floor_set() } else { Floor { share: 0.0, least: 0.0 } };
    words[14] = least.to_bits();
    words[15] = floor.to_bits();
    let l = &list.list;
    // SAFETY: an open list with the heap of the views set; the title's
    // program has just used both views, so their textures are in the states
    // these views need; buffers the list keeps.
    unsafe {
        uav_barrier(l);
        l.SetComputeRootSignature(&pass.root);
        l.SetComputeRoot32BitConstants(0, 16, words.as_ptr().cast(), 0);
        l.SetComputeRootDescriptorTable(1, views.depth);
        l.SetComputeRootDescriptorTable(2, views.image);
        l.SetComputeRootUnorderedAccessView(3, pass.cells.GetGPUVirtualAddress());
        l.SetComputeRootUnorderedAccessView(4, pass.points.GetGPUVirtualAddress());
        l.SetComputeRootUnorderedAccessView(5, pass.depths.GetGPUVirtualAddress());
        if let Some((stats, _)) = &pass.stats {
            l.SetComputeRootUnorderedAccessView(6, stats.GetGPUVirtualAddress());
        }
        let run = |pso: &ID3D12PipelineState, x, y, z| {
            l.SetPipelineState(pso);
            l.Dispatch(x, y, z);
            uav_barrier(l);
        };
        match role {
            Role::Radiance => {
                run(&pass.keep, 8, 9, 1);
                run(&pass.mean, 1, 1, 1);
                KEPT.store(true, Ordering::Relaxed);
                if floor > 0.0
                    && let Some((_, Some(data))) = pass.stats
                {
                    floor_line(data);
                }
            }
            Role::Air => run(&pass.air, views.size[0].div_ceil(8), views.size[1].div_ceil(8), views.slices.div_ceil(2)),
            Role::Resolve => {
                if constant == 0.0 {
                    run(&pass.place, 8, 9, 1);
                    run(&pass.gather, 20, 45, 1);
                }
                run(&pass.raise, views.size[0].div_ceil(8), views.size[1].div_ceil(8), 1);
                if u64::from(views.depth_size[0]) * u64::from(views.depth_size[1]) * 4 <= DEPTH_BYTES {
                    run(&pass.keep_depth, views.depth_size[0].div_ceil(8), views.depth_size[1].div_ceil(8), 1);
                    DEPTH_KEPT.store(size_word, Ordering::Relaxed);
                    DEPTH_KEPT_IN.store(frame, Ordering::Relaxed);
                }
            }
            Role::Miss => {
                // The points afresh, from this frame's depth: the diffuse
                // stand-in makes them later in the frame.
                run(&pass.place, 8, 9, 1);
                run(&pass.gather, 20, 45, 1);
                run(&pass.reflect, views.size[0].div_ceil(8), views.size[1].div_ceil(8), 1);
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings() {
        assert_eq!(parse(""), Set::Off);
        assert_eq!(parse("off"), Set::Off);
        assert_eq!(parse("0"), Set::Off);
        assert_eq!(parse("0.8"), Set::Estimate(0.8));
        assert_eq!(parse("constant:0.3"), Set::Constant(0.3));
        assert_eq!(parse("constant:nan"), Set::Off);
    }

    #[test]
    fn specular_settings() {
        assert_eq!(parse_specular(""), None);
        assert_eq!(parse_specular("0"), None);
        assert_eq!(parse_specular("off"), None);
        assert_eq!(parse_specular("1"), Some(Specular { share: 1.0, sky: 0.0 }));
        assert_eq!(parse_specular("0.6, 0.25"), Some(Specular { share: 0.6, sky: 0.25 }));
        assert_eq!(parse_specular("0.6,7"), Some(Specular { share: 0.6, sky: 1.0 }));
        assert_eq!(parse_specular("0.6,x"), Some(Specular { share: 0.6, sky: 0.0 }));
    }

    #[test]
    fn roles_by_name() {
        let name = |n: &[u8]| Name { len: n.len(), fnv: fnv1a(n) };
        let names = Names {
            resolve: Some(name(b"CS_Test_Resolve")),
            radiance: Some(name(b"CS_Test_Radiance")),
            air: Some(name(b"CS_Test_Air")),
            miss: Some(name(b"CS_TestMiss_")),
        };
        let role = |c: &[u8]| role_in(c, &names);
        assert_eq!(role(b"..CS_Test_Resolve_00000001_Wrapped.."), Some(Role::Resolve));
        assert_eq!(role(b"..CS_Test_Radiance_00000002.."), Some(Role::Radiance));
        assert_eq!(role(b"CS_Test_Air_00000003"), Some(Role::Air));
        assert_eq!(role(b"CS_Resolve"), None);
        assert_eq!(role(b"..CS_TestMiss_00000004_Wrapped.."), Some(Role::Miss));
        assert_eq!(role(b"..CS_TestMiss_Extra_00000005_Wrapped.."), None);
        assert_eq!(role(b"..CS_Other_TestMiss_00000006_Wrapped.."), None);
        assert_eq!(role(b"..CS_TestMiss_0000000"), None);
    }

    #[test]
    fn the_floor_switch_is_a_share_or_off() {
        let f = |share, least| Floor { share, least };
        assert_eq!(parse_floor(None), f(0.0, 0.0));
        assert_eq!(parse_floor(Some("0.6")), f(0.6, 0.0));
        assert_eq!(parse_floor(Some(" 0 ")), f(0.0, 0.0));
        assert_eq!(parse_floor(Some("off")), f(0.0, 0.0));
        assert_eq!(parse_floor(Some("2")), f(1.0, 0.0));
        // The least light in a close view: only with the floor on, at most 4.
        assert_eq!(parse_floor(Some("0.6,0.3")), f(0.6, 0.3));
        assert_eq!(parse_floor(Some("0.6, 9")), f(0.6, 4.0));
        assert_eq!(parse_floor(Some("0,0.3")), f(0.0, 0.0));
        assert_eq!(parse_floor(Some("0.6,x")), f(0.6, 0.0));
    }

    #[test]
    fn the_layers_switch_names_values() {
        assert!(parse_layers(None).is_empty());
        assert_eq!(parse_layers(Some("2")), [2]);
        assert_eq!(parse_layers(Some(" 2, 0x3 ,x, 7")), [2, 3, 7]);
    }

    #[test]
    fn fnv1a_is_the_64_bit_one() {
        assert_eq!(fnv1a(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a(b"CS_Test_Air"), 0xf200_1d5a_9a36_765f);
    }

    /// The keep and raise as they act on the light, frame after frame, for
    /// surfaces that send out `a` of the light they get and the title's own
    /// light `title` on each (`VICTORY_AMBIENT_ONCE`'s model): the light it
    /// settles at on each surface.
    fn settle(level: f32, a: f32, title: &[f32], once: bool) -> Vec<f32> {
        let mut light = title.to_vec();
        let mut share = vec![1.0f32; title.len()];
        for _ in 0..500 {
            // Keep: what the surfaces sent out (the frame before), counted by
            // the share of the title's own light there with `once`.
            let sent: f32 = light
                .iter()
                .zip(&share)
                .map(|(l, s)| a * l * if once { *s } else { 1.0 })
                .sum::<f32>()
                / title.len() as f32;
            // Raise: never below the title's own light.
            for (i, t) in title.iter().enumerate() {
                light[i] = t.max(level * sent);
                share[i] = t / light[i].max(1e-6);
            }
        }
        light
    }

    /// Without it the stand-in's own light comes back to it: a lit wall and a
    /// dark one settle at `level a t / 2 / (1 - level a / 2)` on the dark one,
    /// a third more than one bounce at walls that send out 0.6, three
    /// quarters more at 0.9. With it, one bounce of the title's light.
    #[test]
    fn once_is_one_bounce_of_the_titles_light() {
        for a in [0.6f32, 0.9] {
            let one_bounce = 0.8 * a * 1.0 / 2.0;
            let fed = settle(0.8, a, &[1.0, 0.0], false)[1];
            let once = settle(0.8, a, &[1.0, 0.0], true)[1];
            assert!(
                (fed - one_bounce / (1.0 - 0.8 * a / 2.0)).abs() < 1e-4,
                "a={a}: fed back {fed}"
            );
            assert!((once - one_bounce).abs() < 1e-4, "a={a}: once {once}");
            assert!(fed > 1.3 * once);
        }
        // Where the title's light is above the estimate nothing changes.
        assert_eq!(settle(0.8, 0.6, &[1.0, 1.0], true), vec![1.0, 1.0]);
    }

    /// The passes compile with the system's compiler and the host takes them.
    #[test]
    fn the_passes_build() {
        let Some(host) = host() else {
            return;
        };
        make(&host.device, |bytes| host.uav_buffer(bytes)).expect("the passes");
    }
}
