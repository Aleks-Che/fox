//! A stand-in for the indirect light the title traces rays for.
//!
//! With the ray-tracing structure builder off (`crate::pipeline::builder_runs`)
//! the title's rays find nothing. Its program that resolves the diffuse light
//! of its screen probes (`CS_ScreenProbes_TemporalResolve_*`) then leaves the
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
//! `CS_CacheScreenSpaceRadiance`, the frame before) is averaged in 64x36
//! cells, and every point gets the mean of the cells weighted by the share of
//! its surroundings they cover, as a directional value (first-order harmonics
//! at 160x90 points, taken between them by depth).
//!
//! What it assumes: what is not on screen sends out what is (with a slow
//! mean of the last seconds, so that turning into a dark corner is not black
//! at once). No occlusion but the creases'.
//!
//! `VICTORY_AMBIENT`:
//! - unset: `1.0` (the estimate).
//! - `0`/`off`: the title's own output.
//! - a number: that share of the estimate (1: all of it).
//! - `constant:<level>`: the constant, as beloooo's fork has it.
//!
//! `VICTORY_AMBIENT_SHADE=<strength>,<radius in metres>` sets the creases.
//! `VICTORY_AMBIENT_SETTLE=<ms>[,<jump>]` has the slow mean follow by the
//! clock, not by the frame (see `settle`).
//! `VICTORY_AMBIENT_ONCE=1`: one bounce of the title's own light, without the
//! stand-in's light coming back to it ([`once`]).
//! `VICTORY_AMBIENT_CLEAN=1`: opt-in probe clamps and near-surface tile clean.
//! `VICTORY_AMBIENT_FILTER`: 0 none, 1 magenta/blue, 2 (default) + neon green.
//!
//! The air of a room is lit by the same probes: without rays they hold the
//! sky's light indoors too, a brown veil at sunset. `VICTORY_AMBIENT_AIR`
//! bounds what the air scatters by a multiple of the light around.
//!
//! `VICTORY_AMBIENT_MARCH=<multiple>` holds the raymarched in-scatter image to
//! the multiple of the room's slow mean before either reconstruct reads it,
//! and cleans NaN/Inf texels.
//!
//! Reflections are traced too, at half the picture's size: rays the
//! title's screen-space march resolves (`CS_ResolveScreenSpace`) take the
//! light seen on screen; the others go to the structures, find nothing, and
//! `CS_RayMiss` gives each the sky's light from the sky's cube maps.
//! `VICTORY_AMBIENT_SPECULAR` puts in, right after that program, the same
//! estimate taken along the reflected direction ([`Role::Miss`]); the
//! screen-space resolve that comes next still writes what it found over it.

use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::s;

use crate::host::{HostList, host};
use crate::object::This;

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
    /// Rebuilds the in-scatter marched along rays from its gathered image:
    /// followed before it runs, not after ([`clear_march`]).
    March,
    /// Gives the reflection rays that found nothing the sky's light
    /// (`CS_RayMiss`, not `CS_RayMiss_Volumetrics` nor the screen probes').
    Miss,
}

/// The program's part in this, by its name in the container.
pub(crate) fn role(container: &[u8]) -> Option<Role> {
    let has = |name: &[u8]| container.windows(name.len()).any(|w| w == name);
    if has(b"CS_ScreenProbes_TemporalResolve") {
        Some(Role::Resolve)
    } else if has(b"CS_CacheScreenSpaceRadiance") {
        Some(Role::Radiance)
    } else if has(b"CS_AccumulateLocalLightInscatteringVolume") {
        Some(Role::Air)
    } else if has(b"CS_ReconstructRaymarchClassified") {
        Some(Role::March)
    } else if is_miss(container) {
        Some(Role::Miss)
    } else {
        None
    }
}

/// `CS_RayMiss_` and the eight hex digits of a variant's hash.
fn is_miss(container: &[u8]) -> bool {
    const NAME: &[u8] = b"CS_RayMiss_";
    container.windows(NAME.len() + 9).any(|w| {
        w.starts_with(NAME)
            && w[NAME.len()..NAME.len() + 8]
                .iter()
                .all(u8::is_ascii_hexdigit)
            && w[NAME.len() + 8] == b'_'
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
/// Where the reconstructs read the gathered in-scatter (R16G16B16A16_FLOAT).
pub(crate) const MARCH: [(u8, u32); 2] = [(1, 96), (1, 112)];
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
    if set.is_empty() {
        return Set::Estimate(1.0);
    }
    if set == "off" || set == "0" {
        return Set::Off;
    }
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
    (set() != Set::Off || specular().is_some())
        && !crate::pipeline::builder_runs()
        && !crate::rt::active()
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
    let mut parts = set
        .split(',')
        .map(|t| t.trim().parse::<f32>().ok().filter(|v| v.is_finite()));
    let share = parts.next().flatten().filter(|v| *v > 0.0)?;
    let sky = parts.next().flatten().map_or(0.0, |v| v.clamp(0.0, 1.0));
    Some(Specular { share, sky })
}

fn specular() -> Option<Specular> {
    static SET: OnceLock<Option<Specular>> = OnceLock::new();
    *SET.get_or_init(|| {
        parse_specular(&std::env::var("VICTORY_AMBIENT_SPECULAR").unwrap_or_default())
    })
}

/// Whether the reflections' stand-in reads the depth plane of the frame's
/// depth-stencil target where the frame's table has it, before the place the
/// miss program names (on unless `VICTORY_AMBIENT_MISS_DEPTH=usual`).
#[allow(dead_code)]
pub(crate) fn miss_frame_depth() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| !std::env::var("VICTORY_AMBIENT_MISS_DEPTH").is_ok_and(|v| v.trim() == "usual"))
}

/// `VICTORY_AMBIENT_ONCE=1`: the estimate is one bounce of the light the
/// title's own lighting put there, not of the stand-in's too.
fn once() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_AMBIENT_ONCE").is_some_and(|v| v == "1"))
}

/// `VICTORY_AMBIENT_CLEAN=1`: opt-in probe clamps and near-surface stale
/// probe tile removal (past 100 m the sky blends back in by 250 m).
fn clean_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_AMBIENT_CLEAN").is_some_and(|v| v == "1"))
}

fn clean() -> &'static str {
    if clean_on() { "#define CLEAN\n" } else { "" }
}

/// Which colours of what the probes' memory held are taken as garbage and
/// dropped (`VICTORY_AMBIENT_FILTER`): 0 none; 1 magenta and deep blue;
/// 2 (unset) neon green too.
fn garbage() -> u32 {
    static SET: OnceLock<u32> = OnceLock::new();
    *SET.get_or_init(|| {
        let set = std::env::var("VICTORY_AMBIENT_FILTER").unwrap_or_default();
        let kinds = set.trim().parse().ok().filter(|v: &u32| *v <= 2).unwrap_or(2);
        tracing::info!(
            kinds,
            "probe colours taken as garbage: 0 none, 1 magenta and deep blue, 2 neon green too (VICTORY_AMBIENT_FILTER)"
        );
        kinds
    })
}

/// The room's floor for the estimate (`VICTORY_AMBIENT_FLOOR=<share>[,<least>]`;
/// off by default): in a close view (under 3 m, fully from 1 m) the indirect
/// light is not let under `share` of the room's light (or `least` constant).
fn floor_set() -> Floor {
    static SET: OnceLock<Floor> = OnceLock::new();
    *SET.get_or_init(|| parse_floor(std::env::var("VICTORY_AMBIENT_FLOOR").ok().as_deref()))
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Floor {
    share: f32,
    least: f32,
}

fn parse_floor(v: Option<&str>) -> Floor {
    let number = |s: Option<&str>| s.and_then(|v| v.trim().parse::<f32>().ok()).filter(|v| v.is_finite() && *v > 0.0);
    let mut parts = v.unwrap_or("").split(',');
    let share = number(parts.next()).map_or(0.0, |v| v.min(1.0));
    let least = if share > 0.0 { number(parts.next()).map_or(0.0, |v| v.min(4.0)) } else { 0.0 };
    Floor { share, least }
}

/// The most the air scatters, as a multiple of the light around
/// (`VICTORY_AMBIENT_AIR=<multiple>`; unset or 0: what the title has).
fn air() -> f32 {
    static SET: OnceLock<f32> = OnceLock::new();
    *SET.get_or_init(|| multiple(&std::env::var("VICTORY_AMBIENT_AIR").unwrap_or_default()))
}

fn multiple(set: &str) -> f32 {
    set.trim().parse().ok().filter(|v: &f32| v.is_finite() && *v > 0.0).unwrap_or(0.0)
}

/// The most the in-scatter marched along rays holds, as a multiple of the
/// room's slow mean (`VICTORY_AMBIENT_MARCH=<multiple>`; unset or 0: what
/// the title has).
pub(crate) fn march() -> f32 {
    static SET: OnceLock<f32> = OnceLock::new();
    *SET.get_or_init(|| multiple(&std::env::var("VICTORY_AMBIENT_MARCH").unwrap_or_default()))
}

/// How many times the estimate the title's own result may keep
/// (`VICTORY_AMBIENT_MOST=<multiple>`, 4 when unset).
fn most() -> f32 {
    static SET: OnceLock<f32> = OnceLock::new();
    *SET.get_or_init(|| {
        let set = std::env::var("VICTORY_AMBIENT_MOST").unwrap_or_default();
        set.trim().parse().ok().filter(|v: &f32| v.is_finite() && *v > 0.0).unwrap_or(4.0)
    })
}

/// How the slow mean of the light around follows the frames
/// (`VICTORY_AMBIENT_SETTLE=<time constant in ms>[,<jump factor>]`).
fn settle() -> Option<[f32; 2]> {
    static SET: OnceLock<Option<[f32; 2]>> = OnceLock::new();
    *SET.get_or_init(|| parse_settle(&std::env::var("VICTORY_AMBIENT_SETTLE").unwrap_or_default()))
}

fn parse_settle(set: &str) -> Option<[f32; 2]> {
    let mut parts = set.split(',').map(|p| p.trim().parse::<f32>().ok());
    let ms = parts.next().flatten().filter(|v| v.is_finite() && *v > 0.0)?;
    let jump = parts.next().flatten().filter(|v| v.is_finite() && *v >= 0.0).unwrap_or(3.0);
    Some([ms, jump])
}

/// The share of the way the slow mean goes at a keeping that comes `ms`
/// after the last.
fn follow(ms: f32) -> f32 {
    settle().map_or(0.04, |[constant, _]| 1.0 - (-ms / constant).exp())
}

/// Milliseconds since the last keeping ([`Role::Radiance`], once a frame);
/// the first, and after a pause of over a second, as a frame of 30.
fn frame_ms() -> f32 {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = crate::host::now_ms();
    let last = LAST.swap(now, AtomicOrdering::Relaxed);
    match now.saturating_sub(last) {
        0 => 1.0,
        dt if last == 0 || dt > 1000 => 33.0,
        dt => dt as f32,
    }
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

/// HLSL source for the ambient passes (synchronized with `shader_sources::AMBIENT`).
pub(crate) const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants=17, b0), DescriptorTable(SRV(t0)), DescriptorTable(UAV(u0)), UAV(u1), UAV(u2), UAV(u3), UAV(u4)"
#define CX 64
#define CY 36
#define CELLS (CX * CY)
#define PX 160
#define PY 90
cbuffer Set : register(b0) {
    float level; float constant; float strength; float radius;
    float near; float tan_y; uint width; uint height;
    float follow; float most; float air; float once;
    uint kept; uint garbage; float floor_least; float floor_share;
    float jump;
};
Texture2D<float> depth : register(t0);
// Cells: the light they send out (then, at CELLS, the slow mean), from
// CELLS + 1 on where they are, from SHARES on the share of the title's own
// light at each of the 25 places of a cell the keep reads (x; y: written).
#define SHARES (2 * CELLS + 1)
// After the shares, the room's floor: the light the room was seen to send out (rgb), and how close
// the view is now (a: 1 at a metre or less, 0 from three metres).
#define FLOOR (SHARES + 25 * CELLS)
RWStructuredBuffer<float4> cells : register(u1);
// Three a point: red, green and blue, each a mean and a direction.
RWStructuredBuffer<float4> points : register(u2);
// The scene's depth as the diffuse stand-in last read it, a row after a row
// (`keep_depth`); read too where `kept` says so.
RWStructuredBuffer<float> depths : register(u3);
// The floor's counts for the host: frames, frames the floor rose over the room's
// mean, the floor's luminance and the view's distance (as float bits), frames whose
// view had too little depth to tell how far it is (the floor held).
RWStructuredBuffer<uint> stats : register(u4);
static const float3 LUMA = float3(0.2126, 0.7152, 0.0722);

// The point seen at a texel, in metres from the eye (x right, y up, z away).
float3 seen(int2 p, float2 size) {
    int2 q = clamp(p, int2(0, 0), int2(size) - 1);
    float d = depth.Load(int3(q, 0));
    if (kept != 0u) d = max(d, depths[uint(q.y) * width + uint(q.x)]);
    float z = min(near / max(d, 1e-7), 1000.0);
    float2 ndc = (float2(p) + 0.5) / size * 2.0 - 1.0;
    return float3(ndc.x * tan_y * size.x / size.y * z, -ndc.y * tan_y * z, z);
}

#ifdef KEEP
RWTexture2D<float3> radiance : register(u0);
[RootSignature(RS)]
[numthreads(8, 4, 1)]
void keep(uint3 at : SV_DispatchThreadID) {
    uint w, h;
    radiance.GetDimensions(w, h);
    float3 sum = 0;
    for (uint y = 0; y < 5; y++) for (uint x = 0; x < 5; x++) {
        uint2 p = uint2((float2(at.xy) + (float2(x, y) + 0.5) / 5.0) * float2(w, h) / float2(CX, CY));
        float3 c = max(radiance[p], 0.0);
        // NaN or infinity: every exponent bit set (no `isnan`/`isinf`, which
        // Wine's compiler lacks).
        c = any((asuint(c) & 0x7f800000u) == 0x7f800000u) ? 0.0 : c;
#ifdef CLEAN
        c = min(c, float3(30.0, 30.0, 30.0));
#endif
        // Lamps and glints count, but not for everything.
        c /= max(1.0, dot(c, LUMA) / 20.0);
        // Not the stand-in's own light, reflected (`once`).
        float4 share = cells[SHARES + (at.y * CX + at.x) * 25 + y * 5 + x];
        sum += once > 0.0 && share.y > 0.0 ? c * saturate(share.x) : c;
    }
    cells[at.y * CX + at.x] = float4(sum / 25.0, 1.0);
}
[RootSignature(RS)]
[numthreads(1, 1, 1)]
void mean() {
    float3 sum = 0;
    for (uint i = 0; i < CELLS; i++) sum += cells[i].rgb;
    float4 was = cells[CELLS];
    float3 now = sum / CELLS;
    // (`jump` > 0: a change of more than that factor either way is
    // followed at once, as a new room is.)
    float a = max(dot(now, LUMA), 1e-5), b = max(dot(was.rgb, LUMA), 1e-5);
    float share = (jump > 0.0 && max(a / b, b / a) > jump) ? 1.0 : follow;
    float3 slow = was.a > 0.0 ? lerp(was.rgb, now, share) : now;
#ifdef CLEAN
    slow = min(slow, 2.0);
#endif
    cells[CELLS] = float4(slow, 1.0);
    if (floor_share <= 0.0 || kept == 0u || width == 0u || height == 0u) return;
    // How far the view is: the mean distance of 16x9 points of the scene from `depths` (at most 50 m each).
    float2 size = float2(width, height);
    float zsum = 0.0;
    uint zn = 0, there = 0;
    for (uint y = 0; y < 9; y++) for (uint x = 0; x < 16; x++) {
        int2 q = clamp(int2((float2(x, y) + 0.5) * size / float2(16, 9)), int2(0, 0), int2(size) - 1);
        float d = depths[uint(q.y) * width + uint(q.x)];
        float z = min(near / max(d, 1e-7), 1000.0);
        if (z > 0.0) { zsum += min(z, 50.0); zn++; }
        if (z < 50.0) there++;
    }
    float dist = zn > 0 ? zsum / zn : 50.0;
    float4 fl = cells[FLOOR];
    bool unknown = there < 36 && fl.a >= 0.0 && any(fl.rgb != 0.0);
    float3 f = unknown ? fl.rgb : fl.a < 0.0 || dist >= 3.0 || all(fl.rgb == 0.0) ? slow : max(fl.rgb, slow);
    float close = unknown ? fl.a : saturate((3.0 - dist) / 2.0);
    cells[FLOOR] = float4(f, close);
    InterlockedAdd(stats[0], 1);
    if (unknown) InterlockedAdd(stats[4], 1);
    if (close > 0.0 && dot(f, LUMA) * floor_share > dot(slow, LUMA)) InterlockedAdd(stats[1], 1);
    stats[2] = asuint(dot(f, LUMA));
    stats[3] = asuint(dist);
}
#endif

#ifdef PLACE
[RootSignature(RS)]
[numthreads(8, 4, 1)]
void place(uint3 at : SV_DispatchThreadID) {
    float2 size = float2(width, height);
    float3 p = seen(int2((float2(at.xy) + 0.5) * size / float2(CX, CY)), size);
    cells[CELLS + 1 + at.y * CX + at.x] = float4(p, p.z * p.z);
}
#endif

#ifdef GATHER
[RootSignature(RS)]
[numthreads(8, 2, 1)]
void gather(uint3 at : SV_DispatchThreadID) {
    float2 size = float2(width, height);
    float3 p = seen(int2((float2(at.xy) + 0.5) * size / float2(PX, PY)), size);
    float r2 = 0.25 + 0.0025 * p.z * p.z;
    float whole = 0;
    float3 toward = 0, light = 0, red = 0, green = 0, blue = 0;
    for (uint i = 0; i < CELLS; i++) {
        float4 c = cells[CELLS + 1 + i];
        float3 L = cells[i].rgb;
        float3 d = c.xyz - p;
        float dd = dot(d, d);
        float w = c.w / (dd + r2);
        float3 dir = d / sqrt(dd + 0.25 * r2);
        whole += w;
        toward += w * dir;
        light += w * L;
        red += w * L.r * dir;
        green += w * L.g * dir;
        blue += w * L.b * dir;
    }
    whole = max(whole, 1e-6);
    light /= whole;
    toward /= whole;
    uint at0 = (at.y * PX + at.x) * 3;
    points[at0] = float4(red / whole - light.r * toward, light.r);
    points[at0 + 1] = float4(green / whole - light.g * toward, light.g);
    points[at0 + 2] = float4(blue / whole - light.b * toward, light.b);
}
#endif

#ifdef AIR
RWTexture3D<float3> scattered : register(u0);
// No more than a multiple of the light around: of the room as the last
// seconds showed it, and of the surface seen in this direction (towards a
// window the air outside may be as bright as the sky is).
[RootSignature(RS)]
[numthreads(8, 8, 2)]
void clear_air(uint3 at : SV_DispatchThreadID) {
    uint w, h, d;
    scattered.GetDimensions(w, h, d);
    if (at.x >= w || at.y >= h || at.z >= d) return;
    float cap;
    if (constant > 0.0) {
        cap = air * constant;
    } else {
        uint2 q = min(uint2((float2(at.xy) + 0.5) / float2(w, h) * float2(PX, PY)), uint2(PX - 1, PY - 1));
        uint at0 = (q.y * PX + q.x) * 3;
        float3 seen_there = float3(points[at0].w, points[at0 + 1].w, points[at0 + 2].w);
        float far = float(at.z) / float(d);
        cap = air * lerp(dot(cells[CELLS].rgb, LUMA), dot(seen_there, LUMA), far);
    }
#ifdef CLEAN
    cap = min(cap, 0.5);
#endif
    float3 c = scattered[at];
    // A NaN or infinity in the air is summed along every view ray through
    // it: black or white patches floating in the room (tested as in `keep`).
    if (any((asuint(c) & 0x7f800000u) == 0x7f800000u)) { scattered[at] = float3(0.0, 0.0, 0.0); return; }
    float has = dot(c, LUMA);
    if (has > cap) scattered[at] = c * (cap / has);
}
#endif

#ifdef MARCH
RWTexture2D<float4> marched : register(u0);
// No more than a multiple of the room's light as the last seconds showed
// it (`air` is that multiple here); the hue and the fourth channel stay.
[RootSignature(RS)]
[numthreads(8, 8, 1)]
void clear_march(uint3 at : SV_DispatchThreadID) {
    uint w, h;
    marched.GetDimensions(w, h);
    if (at.x >= w || at.y >= h) return;
    float4 c = marched[at.xy];
    // (NaN or infinity: tested as in `keep`.)
    if (any((asuint(c.rgb) & 0x7f800000u) == 0x7f800000u)) { marched[at.xy] = float4(0.0, 0.0, 0.0, c.a); return; }
#ifdef CLEAN
    float cap = air * (constant > 0.0 ? constant : dot(cells[CELLS].rgb, LUMA));
#else
    float cap = air * dot(cells[CELLS].rgb, LUMA);
#endif
    float has = dot(c.rgb, LUMA);
    if (has > cap) marched[at.xy] = float4(c.rgb * (cap / has), c.a);
}
#endif

#ifdef REFLECT
RWTexture2D<float3> reflected : register(u0);
// Each texel of the reflections' image (half the picture's size): the light
// the points around send along the reflected direction, as `raise` takes it
// along the normal; `level` is the share, `constant` the share of the
// title's sky kept, made no brighter than that.
[RootSignature(RS)]
[numthreads(8, 8, 1)]
void reflect_light(uint3 at : SV_DispatchThreadID) {
    uint w, h;
    reflected.GetDimensions(w, h);
    if (at.x >= w || at.y >= h) return;
    float2 size = float2(width, height);
    int2 p = int2((float2(at.xy) + 0.5) * size / float2(w, h));
    float3 c = seen(p, size);
    // Nothing is reflected by the sky.
    if (c.z >= 999.0) return;
    float3 l = seen(p + int2(-1, 0), size), r = seen(p + int2(1, 0), size);
    float3 u = seen(p + int2(0, -1), size), d = seen(p + int2(0, 1), size);
    float3 dx = abs(l.z - c.z) < abs(r.z - c.z) ? c - l : r - c;
    float3 dy = abs(u.z - c.z) < abs(d.z - c.z) ? c - u : d - c;
    float3 n = normalize(cross(dy, dx) + float3(0, 0, -1e-9));
    if (dot(n, c) > 0.0) n = -n;
    float3 v = normalize(c);
    float3 ray = v - 2.0 * dot(v, n) * n;
    float2 g = (float2(p) + 0.5) / size * float2(PX, PY) - 0.5;
    int2 g0 = int2(floor(g));
    float2 f = g - float2(g0);
    float4 sr = 0, sg = 0, sb = 0;
    float sum = 0;
    for (int k = 0; k < 4; k++) {
        int2 q = clamp(g0 + int2(k & 1, k >> 1), int2(0, 0), int2(PX, PY) - 1);
        float z = seen(int2((float2(q) + 0.5) * size / float2(PX, PY)), size).z;
        float2 b = float2(k & 1 ? f.x : 1 - f.x, k >> 1 ? f.y : 1 - f.y);
        float wgt = (b.x * b.y + 1e-3) / (0.02 + abs(z - c.z) / c.z);
        uint at0 = (q.y * PX + q.x) * 3;
        sr += wgt * points[at0];
        sg += wgt * points[at0 + 1];
        sb += wgt * points[at0 + 2];
        sum += wgt;
    }
    float3 all = float3(sr.w, sg.w, sb.w) / sum;
    // Radiance from the first moments: three times the direction's share
    // for an even spread of directions, a little less for a smooth image.
    float3 found = all + 2.0 * float3(dot(sr.xyz, ray), dot(sg.xyz, ray), dot(sb.xyz, ray)) / sum;
    found = clamp(found, 0.1 * all, 3.0 * all);
    found = lerp(found, cells[CELLS].rgb, 0.2) * level;
    if (floor_share > 0.0) found = max(found, cells[FLOOR].rgb * floor_share * saturate(cells[FLOOR].a) * level);
    found = any((asuint(found) & 0x7f800000u) == 0x7f800000u) ? 0.0 : max(found, 0.0);
    float3 was = reflected[at.xy];
    was = any((asuint(was) & 0x7f800000u) == 0x7f800000u) ? 0.0 : max(was, 0.0);
    float has = dot(was, LUMA);
    was *= min(1.0, dot(found, LUMA) / max(has, 1e-6));
    reflected[at.xy] = lerp(found, was, constant);
}
#endif

#ifdef RAISE
RWTexture2D<uint> light : register(u0);
float3 unpack(uint v) {
    return float3(v & 511, (v >> 9) & 511, (v >> 18) & 511) * exp2(float(v >> 27) - 24.0);
}
uint pack(float3 c) {
    c = clamp(c, 0.0, 65408.0);
    float top = max(c.r, max(c.g, c.b));
    int e = clamp(int(floor(log2(max(top, 1e-9)))) + 16, 0, 31);
    float scale = exp2(float(24 - e));
    if (top * scale >= 511.5) { e = min(e + 1, 31); scale = exp2(float(24 - e)); }
    uint3 m = min(uint3(c * scale + 0.5), 511u);
    return m.r | (m.g << 9) | (m.b << 18) | (uint(e) << 27);
}
// The depth kept for the reflections' stand-in and the room floor's distance.
[RootSignature(RS)]
[numthreads(8, 8, 1)]
void keep_depth(uint3 at : SV_DispatchThreadID) {
    if (at.x >= width || at.y >= height) return;
    depths[at.y * width + at.x] = depth.Load(int3(at.xy, 0));
}
[RootSignature(RS)]
[numthreads(8, 8, 1)]
void raise(uint3 at : SV_DispatchThreadID) {
    float2 size = float2(width, height);
    if (at.x >= width || at.y >= height) return;
    int2 p = int2(at.xy);
    float3 c = seen(p, size);
    float3 l = seen(p + int2(-1, 0), size), r = seen(p + int2(1, 0), size);
    float3 u = seen(p + int2(0, -1), size), d = seen(p + int2(0, 1), size);
    float3 dx = abs(l.z - c.z) < abs(r.z - c.z) ? c - l : r - c;
    float3 dy = abs(u.z - c.z) < abs(d.z - c.z) ? c - u : d - c;
    float3 n = normalize(cross(dy, dx) + float3(0, 0, -1e-9));
    if (dot(n, c) > 0.0) n = -n;
    // How open it is (as in beloooo's cd9f78ce).
    float open = 1.0;
    float px = min(radius * size.y / (2.0 * tan_y * c.z), 128.0);
    float noise = frac(52.9829189 * frac(dot(float2(p), float2(0.06711056, 0.00583715))));
    if (strength > 0.0 && px >= 1.5 && c.z < 400.0) {
        float sum = 0.0;
        const int N = 12;
        for (int i = 0; i < N; i++) {
            float a = i * 2.399963 + noise * 6.2831853;
            float2 o = float2(cos(a), sin(a)) * (sqrt((i + 0.5) / N) * px);
            float3 v = seen(p + int2(round(o)), size) - c;
            float vv = dot(v, v);
            float over = dot(v, n) - 0.004 * c.z - 0.005;
            sum += max(over, 0.0) / sqrt(vv + 1e-6) * saturate(1.0 - vv / (radius * radius));
        }
        open = saturate(1.0 - strength * 2.0 * sum / N);
    }
    float3 found;
    if (constant > 0.0) {
        found = float3(1.0, 0.98, 0.94) * constant * open;
        light[p] = pack(found);
        return;
    }
    // Between the four points around, those at its own depth first; which
    // four is dithered a little.
    float2 g = (float2(p) + 0.5) / size * float2(PX, PY) - 0.5 + (noise - 0.5) * 0.5;
    int2 g0 = int2(floor(g));
    float2 f = g - float2(g0);
    float4 sr = 0, sg = 0, sb = 0;
    float sum = 0;
    for (int k = 0; k < 4; k++) {
        int2 q = clamp(g0 + int2(k & 1, k >> 1), int2(0, 0), int2(PX, PY) - 1);
        float z = seen(int2((float2(q) + 0.5) * size / float2(PX, PY)), size).z;
        float2 b = float2(k & 1 ? f.x : 1 - f.x, k >> 1 ? f.y : 1 - f.y);
        float w = (b.x * b.y + 1e-3) / (0.02 + abs(z - c.z) / c.z);
        uint at0 = (q.y * PX + q.x) * 3;
        sr += w * points[at0];
        sg += w * points[at0 + 1];
        sb += w * points[at0 + 2];
        sum += w;
    }
    float3 all = float3(sr.w, sg.w, sb.w) / sum;
    found = all + 1.2 * float3(dot(sr.xyz, n), dot(sg.xyz, n), dot(sb.xyz, n)) / sum;
    found = clamp(found, 0.2 * all, 2.5 * all);
    found = lerp(found, cells[CELLS].rgb, 0.2) * level * open;
    if (floor_share > 0.0) found = max(found, cells[FLOOR].rgb * floor_share * saturate(cells[FLOOR].a) * level * open);
    if (floor_share > 0.0 && floor_least > 0.0)
        found = max(found, float3(1.0, 0.98, 0.94) * floor_least * saturate(cells[FLOOR].a) * open);
    found = any((asuint(found) & 0x7f800000u) == 0x7f800000u) ? 0.0 : max(found, 0.0);
    float3 was = unpack(light[p]);
    was = any((asuint(was) & 0x7f800000u) == 0x7f800000u) ? 0.0 : max(was, 0.0);
    // Magenta/violet garbage the probes' memory held (green far under red and blue).
    if (garbage >= 1u && was.g < 0.5 * min(was.r, was.b) && max(was.r, was.b) > 0.02) was = 0.0;
    // Deep blue garbage (blue over 2.5x green and over red).
    if (garbage >= 1u && was.b > 2.5 * was.g && was.b > was.r && was.b > 0.02) was = 0.0;
    // Neon green garbage (green over 1.8x red and blue), after VIctory-xmem 5a60834.
    if (garbage >= 2u && was.g > 1.8 * max(was.r, was.b) && was.g > 0.05) was = 0.0;
    // What the program left counts as far as it can be true: the sky's light
    // outdoors, not the blocks of other memory.
    float top = max(dot(found, LUMA) * most, 1e-6);
    float has = dot(was, LUMA);
    was *= min(1.0, top / max(has, 1e-6));
#ifdef CLEAN
    // Without ray tracing, CS_ScreenProbes_TemporalResolve leaves stale probe
    // tiles (16x16 blocks) where probes got no hits, and `max` keeps them.
    // Near surfaces take `found`; past 100 m `was` comes back, fully by 250 m.
    float sky = saturate((c.z - 100.0) / 150.0);
    float3 now = lerp(found, max(was, found), sky);
#else
    float3 now = max(was, found);
#endif
    light[p] = pack(now);
    if (once > 0.0) {
        // At the places the next keep reads, the share of the light that is
        // the title's own.
        float2 gc = (float2(p) + 0.5) / size * float2(CX, CY);
        uint2 cell = min(uint2(gc), uint2(CX - 1, CY - 1));
        uint2 k = min(uint2((gc - float2(cell)) * 5.0), uint2(4, 4));
        uint2 q = uint2((float2(cell) + (float2(k) + 0.5) / 5.0) * size / float2(CX, CY));
        if (q.x == uint(p.x) && q.y == uint(p.y)) {
            float share = dot(was, LUMA) / max(dot(now, LUMA), 1e-6);
            cells[SHARES + (cell.y * CX + cell.x) * 25 + k.y * 5 + k.x] = float4(share, 1.0, 0.0, 0.0);
        }
    }
}
#endif
"#;

/// Bytes of the cells' buffer, points', kept depth, and floor stats.
const CELLS: u64 = 64 * 36;
const CELL_BYTES: u64 = (2 * CELLS + 1 + 25 * CELLS + 1) * 16;
const POINT_BYTES: u64 = 160 * 90 * 48;
/// Bytes of the depth kept: a float a texel, up to 2560x1440.
const DEPTH_BYTES: u64 = 2560 * 1440 * 4;
/// Bytes of the floor's counts (five words, and one spare).
const STATS_BYTES: u64 = 24;

struct Pass {
    root: ID3D12RootSignature,
    keep: ID3D12PipelineState,
    mean: ID3D12PipelineState,
    place: ID3D12PipelineState,
    gather: ID3D12PipelineState,
    raise: ID3D12PipelineState,
    keep_depth: ID3D12PipelineState,
    air: ID3D12PipelineState,
    reflect: ID3D12PipelineState,
    /// The optional clamp for the marched in-scatter.
    march: Option<ID3D12PipelineState>,
    cells: ID3D12Resource,
    points: ID3D12Resource,
    depths: ID3D12Resource,
    stats: Option<(ID3D12Resource, Option<usize>)>,
}
// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Pass {}
// SAFETY: as above.
unsafe impl Sync for Pass {}

fn make(device: &ID3D12Device, buffer: impl Fn(u64) -> Option<ID3D12Resource>) -> windows::core::Result<Pass> {
    let mut root: Option<ID3D12RootSignature> = None;
    let mut pipeline = |part: &str, entry| -> windows::core::Result<ID3D12PipelineState> {
        let code = crate::host::compile(&format!("#define {part}\n{}{SOURCE}", clean()), entry, s!("cs_5_1"))?;
        // SAFETY: the root signature is built here (Wine-safe); plain creations.
        unsafe {
            if root.is_none() {
                use crate::rootsig::Param;
                root = Some(crate::rootsig::make(
                    device,
                    &[
                        Param::Constants { register: 0, count: 17 },
                        Param::SrvTable { register: 0, count: 1, visibility: D3D12_SHADER_VISIBILITY_ALL },
                        Param::UavTable { register: 0, count: 1 },
                        Param::Uav(1),
                        Param::Uav(2),
                        Param::Uav(3),
                        Param::Uav(4),
                    ],
                    "indirect light stand-in",
                )?);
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
    let keep_depth = pipeline("RAISE", s!("keep_depth"))?;
    let air = pipeline("AIR", s!("clear_air"))?;
    let reflect = pipeline("REFLECT", s!("reflect_light"))?;
    let march = (march() > 0.0)
        .then(|| pipeline("MARCH", s!("clear_march")))
        .and_then(|made| made.inspect_err(|e| tracing::warn!(error = %e, "no clamp of the marched in-scatter")).ok());
    let made = |bytes| buffer(bytes).ok_or_else(windows::core::Error::empty);
    Ok(Pass {
        root: root.ok_or_else(windows::core::Error::empty)?,
        keep,
        mean,
        place,
        gather,
        raise,
        keep_depth,
        air,
        reflect,
        march,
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

/// The floor's line every 5 s while it is on: frames, those in which it rose over the room's mean,
/// its level and the view's distance at the last frame.
fn floor_line(stats: usize) {
    static LAST: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let now = std::time::Instant::now();
    if last.is_some_and(|t| now.duration_since(t).as_secs() < 5) {
        return;
    }
    *last = Some(now);
    let p = stats as *mut u32;
    // SAFETY: the mapping of our five words; the card may be writing.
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

fn uav_barrier_for(list: &ID3D12GraphicsCommandList, resource: Option<&ID3D12Resource>) {
    let mut barrier = D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                pResource: std::mem::ManuallyDrop::new(resource.cloned()),
            }),
        },
    };
    // SAFETY: an open list; resource (if any) stays live across the call and is dropped right after.
    unsafe {
        list.ResourceBarrier(std::slice::from_ref(&barrier));
        std::mem::ManuallyDrop::drop(&mut (*barrier.Anonymous.UAV).pResource);
    }
}

/// The depth kept (`keep_depth`): its size (width in the upper half; 0: none
/// yet) and the frame it was kept in.
static DEPTH_KEPT: AtomicU64 = AtomicU64::new(0);
static DEPTH_KEPT_IN: AtomicU64 = AtomicU64::new(0);

/// Whether the reflections' stand-in reads the depth kept by the diffuse one
/// beside the depth as it is when the miss program runs
/// (`VICTORY_AMBIENT_SPECULAR_KEPT_DEPTH=0`: the frame's own alone, as before).
fn kept_depth() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_AMBIENT_SPECULAR_KEPT_DEPTH").is_none_or(|v| v != "0"))
}

/// Whether the light of a frame has been kept: the estimate has something
/// to begin with.
static KEPT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// What the passes read and write, as views in the heap the list has set.
pub(crate) struct Views {
    /// The image the title's program just wrote.
    pub(crate) image: D3D12_GPU_DESCRIPTOR_HANDLE,
    /// Host resource backing `image` (for per-resource UAV barriers).
    pub(crate) resource: Option<ID3D12Resource>,
    /// The scene's depth, for [`Role::Resolve`] and [`Role::Miss`].
    pub(crate) depth: D3D12_GPU_DESCRIPTOR_HANDLE,
    /// The size of the image, and how many slices it has.
    pub(crate) size: [u32; 2],
    pub(crate) slices: u32,
    /// The size of the depth (the image's but for [`Role::Miss`]).
    pub(crate) depth_size: [u32; 2],
}

/// For the line every ten seconds: what the stand-in for reflections did.
struct Said {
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
    /// Water layer left as the title had it (preserved for existing callers).
    Water,
    /// Left as the title had it: a dispatch of this layer value (the miss program's
    /// first root constant; `u32::MAX` if it could not be read), which is not followed.
    #[allow(dead_code)]
    Left(u32),
    NotReady,
}

static LEFT_LAYERS: Mutex<Vec<(u32, u64)>> = Mutex::new(Vec::new());
const LEFT_LAYERS_MOST: usize = 16;
static LEFT_OTHERS: AtomicU64 = AtomicU64::new(0);

/// Whether miss dispatches of layer `layer` are followed besides opaque surfaces
/// and the alpha layer (`VICTORY_AMBIENT_SPECULAR_LAYERS=<values>`, comma-separated).
#[allow(dead_code)]
pub(crate) fn follows_layer(layer: u32) -> bool {
    static LAYERS: OnceLock<Vec<u32>> = OnceLock::new();
    LAYERS
        .get_or_init(|| parse_layers(std::env::var("VICTORY_AMBIENT_SPECULAR_LAYERS").ok().as_deref()))
        .contains(&layer)
}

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
        MissNote::Water => {
            s.left.fetch_add(1, Relaxed);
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
         {} frames, {} dispatches of CS_RayMiss followed (surfaces: {}), each by an estimate along \
         the reflected direction put in right after it (before CS_ResolveScreenSpace); {} of layers it does not \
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

static FOLLOWED: [[AtomicU64; 2]; 4] = [const { [const { AtomicU64::new(0) }; 2] }; 4];
static FOLLOWED_FIRST: [AtomicU64; 4] = [const { AtomicU64::new(u64::MAX) }; 4];

fn note_role(role: Role, recorded: bool) {
    use AtomicOrdering::Relaxed;
    let at = match role {
        Role::Resolve => 0,
        Role::Radiance => 1,
        Role::Air => 2,
        Role::Miss => 3,
        Role::March => return,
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
        (Role::Radiance, Set::Off | Set::Constant(_), Some(_)) => (0.0, 0.0),
        (_, Set::Off, _) => return false,
        (_, Set::Estimate(level), _) => (level, 0.0f32),
        (_, Set::Constant(level), _) => (0.0, level),
    };
    let kept = KEPT.load(Ordering::Relaxed);
    if role == Role::Radiance
        && (constant > 0.0 || (matches!(set(), Set::Constant(_)) && crate::draw::raymiss_left_out()))
    {
        return false;
    }
    if role == Role::March || role == Role::Air && air() == 0.0 {
        return false;
    }
    let estimate = role == Role::Miss || constant == 0.0;
    if role != Role::Radiance && estimate && !kept {
        if role == Role::Miss {
            note_miss(MissNote::NotReady);
        }
        note_role(role, false);
        return false;
    }
    note_role(role, true);
    static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    if SAID.load(Ordering::Relaxed) < 5 && SAID.fetch_add(1, Ordering::Relaxed) < 5 {
        tracing::info!(?role, size = ?views.size, level, constant, "a stand-in for the indirect light");
    }
    list.keep(&pass.cells);
    list.keep(&pass.points);
    list.keep(&pass.depths);
    if let Some((stats, _)) = &pass.stats {
        list.keep(stats);
    }
    let size_word = u64::from(views.depth_size[0]) << 32 | u64::from(views.depth_size[1]);
    let frame = crate::frame::current();
    let kept_word = DEPTH_KEPT.load(Ordering::Relaxed);
    let kept_recent = frame.wrapping_sub(DEPTH_KEPT_IN.load(Ordering::Relaxed)) <= 2;
    let use_kept_depth = match role {
        Role::Miss => kept_depth() && kept_word == size_word && kept_recent,
        Role::Radiance => kept_word != 0 && kept_recent,
        _ => false,
    };
    let [strength, radius] = shade();
    let floats = [level, constant, strength, radius, 0.1, 0.45];
    let mut words = [0u32; 17];
    for (to, v) in words.iter_mut().zip(floats) {
        *to = v.to_bits();
    }
    if role == Role::Radiance && use_kept_depth {
        words[6] = (kept_word >> 32) as u32;
        words[7] = kept_word as u32;
    } else {
        words[6] = views.depth_size[0];
        words[7] = views.depth_size[1];
    }
    // (The mean alone reads `follow` and `jump`; the clock is asked at a keeping only.)
    if role == Role::Radiance {
        words[8] = follow(frame_ms()).to_bits();
        words[16] = settle().map_or(0.0, |[_, jump]| jump).to_bits();
    } else {
        words[8] = 0.04f32.to_bits();
    }
    words[9] = most().to_bits();
    words[10] = air().to_bits();
    words[11] = if once() { 1.0f32 } else { 0.0 }.to_bits();
    words[12] = u32::from(use_kept_depth);
    words[13] = garbage();
    let Floor { share: floor, least } = if matches!(pass.stats, Some((_, Some(_)))) {
        floor_set()
    } else {
        Floor { share: 0.0, least: 0.0 }
    };
    words[14] = least.to_bits();
    words[15] = floor.to_bits();
    let l = &list.list;
    // SAFETY: an open list with the heap of the views set; the title's
    // program has just used both views, so their textures are in the states
    // these views need; buffers the list keeps.
    unsafe {
        uav_barrier_for(l, views.resource.as_ref());
        l.SetComputeRootSignature(&pass.root);
        l.SetComputeRoot32BitConstants(0, 17, words.as_ptr().cast(), 0);
        // Only the resolve and miss roles read depth (`t0`). The radiance and air
        // roles have only an image UAV, which is not a valid descriptor for
        // this SRV range even when their shaders leave the range unused.
        if matches!(role, Role::Resolve | Role::Miss) {
            l.SetComputeRootDescriptorTable(1, views.depth);
        }
        l.SetComputeRootDescriptorTable(2, views.image);
        l.SetComputeRootUnorderedAccessView(3, pass.cells.GetGPUVirtualAddress());
        l.SetComputeRootUnorderedAccessView(4, pass.points.GetGPUVirtualAddress());
        l.SetComputeRootUnorderedAccessView(5, pass.depths.GetGPUVirtualAddress());
        if let Some((stats, _)) = &pass.stats {
            l.SetComputeRootUnorderedAccessView(6, stats.GetGPUVirtualAddress());
        }
        let run = |pso: &ID3D12PipelineState, x, y, z, out_res: Option<&ID3D12Resource>| {
            l.SetPipelineState(pso);
            l.Dispatch(x, y, z);
            uav_barrier_for(l, out_res);
        };
        match role {
            Role::Radiance => {
                run(&pass.keep, 8, 9, 1, Some(&pass.cells));
                run(&pass.mean, 1, 1, 1, Some(&pass.cells));
                KEPT.store(true, Ordering::Relaxed);
                if floor > 0.0
                    && let Some((_, Some(data))) = pass.stats
                {
                    floor_line(data);
                }
            }
            Role::Air => run(
                &pass.air,
                views.size[0].div_ceil(8),
                views.size[1].div_ceil(8),
                views.slices.div_ceil(2),
                views.resource.as_ref(),
            ),
            Role::March => {}
            Role::Resolve => {
                if constant == 0.0 {
                    run(&pass.place, 8, 9, 1, Some(&pass.cells));
                    run(&pass.gather, 20, 45, 1, Some(&pass.points));
                }
                run(
                    &pass.raise,
                    views.size[0].div_ceil(8),
                    views.size[1].div_ceil(8),
                    1,
                    views.resource.as_ref(),
                );
                if u64::from(views.depth_size[0]) * u64::from(views.depth_size[1]) * 4 <= DEPTH_BYTES {
                    run(
                        &pass.keep_depth,
                        views.depth_size[0].div_ceil(8),
                        views.depth_size[1].div_ceil(8),
                        1,
                        Some(&pass.depths),
                    );
                    DEPTH_KEPT.store(size_word, Ordering::Relaxed);
                    DEPTH_KEPT_IN.store(frame, Ordering::Relaxed);
                }
            }
            Role::Miss => {
                // The points afresh, from this frame's depth: the diffuse
                // stand-in makes them later in the frame.
                run(&pass.place, 8, 9, 1, Some(&pass.cells));
                run(&pass.gather, 20, 45, 1, Some(&pass.points));
                run(
                    &pass.reflect,
                    views.size[0].div_ceil(8),
                    views.size[1].div_ceil(8),
                    1,
                    views.resource.as_ref(),
                );
            }
        }
    }
    true
}

/// Holds `image` (the gathered in-scatter a reconstruct is about to read:
/// to unordered access, clamped, back) to [`march`] times the slow mean's
/// luminance, hue kept. Sets the list's view heap and replaces its compute
/// root signature and pipeline; false if it recorded nothing.
pub(crate) fn clear_march(list: &HostList, image: This) -> bool {
    use std::sync::atomic::Ordering;
    let (Some(pass), Some(host)) = (pass(), host()) else {
        return false;
    };
    let Some(clamp) = &pass.march else {
        return false;
    };
    let constant = match set() {
        Set::Estimate(_) => {
            if !KEPT.load(Ordering::Relaxed) {
                return false;
            }
            0.0f32
        }
        Set::Constant(level) if clean_on() => level,
        _ => return false,
    };
    let Some(copy) = crate::resource::host_copy(image) else {
        return false;
    };
    // SAFETY: a live resource.
    let d = unsafe { copy.texture.GetDesc() };
    // (R16G16B16A16_FLOAT.)
    if d.Format.0 != 10
        || d.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
        || d.Flags.0 & D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS.0 == 0
    {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            tracing::warn!(format = d.Format.0, flags = d.Flags.0, width = d.Width, "marched in-scatter: an image that cannot be clamped");
        });
        return false;
    }
    let views = match copy.march_uav(&host.device) {
        Ok(views) => views,
        Err(e) => {
            static WARN: std::sync::Once = std::sync::Once::new();
            WARN.call_once(|| tracing::warn!(error = %e, "no UAV for the marched in-scatter"));
            return false;
        }
    };
    const WRITTEN: u32 = D3D12_RESOURCE_STATE_UNORDERED_ACCESS.0 as u32;
    const READ: u32 =
        (D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE.0 | D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE.0) as u32;
    list.settle(&copy, WRITTEN);
    list.keep(&pass.cells);
    list.keep(&pass.points);
    list.keep(&pass.depths);
    if let Some((stats, _)) = &pass.stats {
        list.keep(stats);
    }
    let mut words = [0u32; 17];
    words[1] = constant.to_bits();
    words[10] = march().to_bits();
    let l = &list.list;
    // (The title's gathers before it wrote the image through other views.)
    uav_barrier_for(l, Some(&copy.texture));
    // SAFETY: the list's texture state holds this exact copy and its immutable heap until reset.
    unsafe {
        let gpu = views.GetGPUDescriptorHandleForHeapStart();
        l.SetDescriptorHeaps(&[Some(views.clone())]);
        l.SetComputeRootSignature(&pass.root);
        l.SetComputeRoot32BitConstants(0, 17, words.as_ptr().cast(), 0);
        l.SetComputeRootDescriptorTable(2, gpu);
        l.SetComputeRootUnorderedAccessView(3, pass.cells.GetGPUVirtualAddress());
        l.SetComputeRootUnorderedAccessView(4, pass.points.GetGPUVirtualAddress());
        l.SetComputeRootUnorderedAccessView(5, pass.depths.GetGPUVirtualAddress());
        if let Some((stats, _)) = &pass.stats {
            l.SetComputeRootUnorderedAccessView(6, stats.GetGPUVirtualAddress());
        }
        l.SetPipelineState(clamp);
        l.Dispatch((d.Width as u32).div_ceil(8), d.Height.div_ceil(8), 1);
    }
    uav_barrier_for(l, Some(&copy.texture));
    list.settle(&copy, READ);
    #[cfg(feature = "diagnostics")]
    {
        crate::capture::note_target(image);
        list.note_op(|| format!("ambient March target={image:p}"));
    }
    static TOLD: Mutex<u32> = Mutex::new(0);
    let mut said = TOLD.lock().unwrap_or_else(|e| e.into_inner());
    if *said < 4 {
        *said += 1;
        tracing::info!(width = d.Width, height = d.Height, most = march(), "the marched in-scatter is held to the light of the room");
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings() {
        assert_eq!(parse(""), Set::Estimate(1.0));
        assert_eq!(parse("off"), Set::Off);
        assert_eq!(parse("0"), Set::Off);
        assert_eq!(parse("0.8"), Set::Estimate(0.8));
        assert_eq!(parse("constant:0.3"), Set::Constant(0.3));
        assert_eq!(parse("constant:nan"), Set::Off);
        assert_eq!(parse_settle(""), None);
        assert_eq!(parse_settle("0"), None);
        assert_eq!(parse_settle("250"), Some([250.0, 3.0]));
        assert_eq!(parse_settle("250, 0"), Some([250.0, 0.0]));
        assert_eq!(multiple(""), 0.0);
        assert_eq!(multiple("0"), 0.0);
        assert_eq!(multiple("-1"), 0.0);
        assert_eq!(multiple("nan"), 0.0);
        assert_eq!(multiple(" 1.5 "), 1.5);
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
    fn the_floor_switch_is_a_share_or_off() {
        let f = |share, least| Floor { share, least };
        assert_eq!(parse_floor(None), f(0.0, 0.0));
        assert_eq!(parse_floor(Some("0.6")), f(0.6, 0.0));
        assert_eq!(parse_floor(Some(" 0 ")), f(0.0, 0.0));
        assert_eq!(parse_floor(Some("off")), f(0.0, 0.0));
        assert_eq!(parse_floor(Some("2")), f(1.0, 0.0));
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
    fn roles_by_name() {
        assert_eq!(role(b"..CS_ScreenProbes_TemporalResolve_a911b49c_Wrapped.."), Some(Role::Resolve));
        assert_eq!(role(b"..CS_CacheScreenSpaceRadiance_eed2fc35.."), Some(Role::Radiance));
        assert_eq!(role(b"CS_AccumulateLocalLightInscatteringVolume_7e2f5eef"), Some(Role::Air));
        assert_eq!(role(b"..CS_ReconstructRaymarchClassifiedFull_2d384eab_Wrapped.."), Some(Role::March));
        assert_eq!(role(b"CS_ReconstructRaymarchClassifiedNoAlpha_2d384eab"), Some(Role::March));
        assert_eq!(role(b"CS_ReconstructRaymarch_High_66f3d2a0"), None);
        assert_eq!(role(b"CS_TemporalResolve"), None);
        assert_eq!(role(b"..CS_RayMiss_de6b91a6_Wrapped.."), Some(Role::Miss));
        assert_eq!(role(b"..CS_RayMiss_Volumetrics_3c5d8c00_Wrapped.."), None);
        assert_eq!(role(b"..CS_ScreenProbe_RayMiss_80a88544_Wrapped.."), None);
    }

    /// The keep and raise as they act on the light, frame after frame, for
    /// surfaces that send out `a` of the light they get and the title's own
    /// light `title` on each (`VICTORY_AMBIENT_ONCE`'s model).
    fn settle_model(level: f32, a: f32, title: &[f32], once: bool) -> Vec<f32> {
        let mut light = title.to_vec();
        let mut share = vec![1.0f32; title.len()];
        for _ in 0..500 {
            let sent: f32 = light
                .iter()
                .zip(&share)
                .map(|(l, s)| a * l * if once { *s } else { 1.0 })
                .sum::<f32>()
                / title.len() as f32;
            for (i, t) in title.iter().enumerate() {
                light[i] = t.max(level * sent);
                share[i] = t / light[i].max(1e-6);
            }
        }
        light
    }

    #[test]
    fn once_is_one_bounce_of_the_titles_light() {
        for a in [0.6f32, 0.9] {
            let one_bounce = 0.8 * a * 1.0 / 2.0;
            let fed = settle_model(0.8, a, &[1.0, 0.0], false)[1];
            let once = settle_model(0.8, a, &[1.0, 0.0], true)[1];
            assert!((fed - one_bounce / (1.0 - 0.8 * a / 2.0)).abs() < 1e-4, "a={a}: fed back {fed}");
            assert!((once - one_bounce).abs() < 1e-4, "a={a}: once {once}");
            assert!(fed > 1.3 * once);
        }
        assert_eq!(settle_model(0.8, 0.6, &[1.0, 1.0], true), vec![1.0, 1.0]);
    }

    /// The passes compile with the system's compiler and the host takes them.
    #[test]
    fn the_passes_build() {
        let Some(host) = host() else {
            return;
        };
        make(&host.device, |bytes| host.uav_buffer(bytes)).expect("the passes");
        crate::host::compile(&format!("#define MARCH\n{SOURCE}"), s!("clear_march"), s!("cs_5_1")).expect("the march clamp");
        for (part, entry) in [
            ("KEEP", s!("keep")),
            ("KEEP", s!("mean")),
            ("AIR", s!("clear_air")),
            ("MARCH", s!("clear_march")),
            ("RAISE", s!("raise")),
            ("RAISE", s!("keep_depth")),
            ("REFLECT", s!("reflect_light")),
        ] {
            crate::host::compile(&format!("#define {part}\n#define CLEAN\n{SOURCE}"), entry, s!("cs_5_1")).expect(part);
        }
    }
}
