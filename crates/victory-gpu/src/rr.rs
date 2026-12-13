//! DLSS Ray Reconstruction (`sl::kFeatureDLSS_RR = 1001` via Streamline
//! `sl.dlss_d.dll` + `nvngx_dlssd.dll`) in place of DLSS Super Resolution when
//! `VICTORY_DLSS_RR=1` (opt-in, default off).
//!
//! Converts the title's G-buffer targets into linear diffuse albedo (`RGBA16F`),
//! integrated specular albedo (`RGBA16F`, `EnvBRDFApprox2`), world-space normals
//! and linear roughness (`RGBA16F`, decoded from 24-bit octahedral normals and
//! `1 - gloss`), optional resampled half-res specular hit distance (`R16F`), and
//! a high-luma reactive mask (`R8_UNORM`, `Bias.Current.Color.Mask`). Falls back
//! transparently to DLSS Super Resolution in 0 ms on any frame whose G-buffer or
//! HDR input is absent (cutscenes, fades, menus).
//!
//! Ported from VODKA (`crates/larp-gpu/src/rr.rs`, GPL-3.0-or-later).

mod convert;
pub(crate) mod gbuffer;

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering::*};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::{
    D3D12_RESOURCE_STATE_ALL_SHADER_RESOURCE, ID3D12Resource,
};

use crate::host::HostList;

pub const BUILT_IN: &str =
    "pass:29/28/28/28/34/28,albedo:0,specular:2f0sq,normals:1oct24,roughness:1gloss";

const FFX_HDR: u32 = 1 << 0;
// Allow a tighter freshness window via `VICTORY_RR_FRESH_FRAMES`, but never
// extend past four frames because cached G-buffer/hit slots hold title addresses.
const MAX_FRESH_FRAMES: u64 = 4;
const GIVE_UP_AFTER: u64 = 30;
const ALL_SHADER_RESOURCE: u32 = D3D12_RESOURCE_STATE_ALL_SHADER_RESOURCE.0 as u32;

fn guide_age_limit(value: &str) -> u64 {
    value
        .trim()
        .parse::<u64>()
        .unwrap_or(MAX_FRESH_FRAMES)
        .clamp(1, MAX_FRESH_FRAMES)
}

fn fresh_frames() -> u64 {
    static LIMIT: OnceLock<u64> = OnceLock::new();
    *LIMIT.get_or_init(|| {
        guide_age_limit(&std::env::var("VICTORY_RR_FRESH_FRAMES").unwrap_or_default())
    })
}

/// Override from settings: `0` = unset (use env), `1` = off, `2` = on.
static ASKED_OVERRIDE: AtomicU8 = AtomicU8::new(0);
static GIVEN_UP: AtomicBool = AtomicBool::new(false);
/// Single-load fast-path flag checked in `draw.rs` hot paths (`OMSetRenderTargets`
/// and compute dispatches) so disabled RR has near-zero CPU overhead.
static ENABLED_FAST: AtomicBool = AtomicBool::new(false);
static FAILED_IN_A_ROW: AtomicU64 = AtomicU64::new(0);
static USED: AtomicU64 = AtomicU64::new(0);
static FELL_BACK: AtomicU64 = AtomicU64::new(0);
static LAST_TAKEN: AtomicU8 = AtomicU8::new(0);
static SWITCHES: AtomicU64 = AtomicU64::new(0);
static HIT: Mutex<Option<(usize, u64)>> = Mutex::new(None);
static VIEW: Mutex<Option<(View, u64)>> = Mutex::new(None);

fn env_flag(name: &str) -> Option<bool> {
    let v = std::env::var(name).ok()?;
    let t = v.trim();
    if t.eq_ignore_ascii_case("1")
        || t.eq_ignore_ascii_case("on")
        || t.eq_ignore_ascii_case("true")
        || t.eq_ignore_ascii_case("yes")
    {
        Some(true)
    } else if t.eq_ignore_ascii_case("0")
        || t.eq_ignore_ascii_case("off")
        || t.eq_ignore_ascii_case("false")
        || t.eq_ignore_ascii_case("no")
    {
        Some(false)
    } else {
        None
    }
}

fn enabled_by_default(name: &str) -> bool {
    env_flag(name).unwrap_or(true)
}

/// Refreshes the hot-path atomic [`ENABLED_FAST`] after RR availability or
/// user opt-in changes.
pub(crate) fn refresh_enabled() {
    let on = asked() && crate::streamline::rr_available() && !GIVEN_UP.load(Relaxed);
    ENABLED_FAST.store(on, Release);
}

/// Zero-cost atomic fast-path check for `draw.rs` dispatch hooks.
#[inline]
pub(crate) fn enabled() -> bool {
    ENABLED_FAST.load(Relaxed)
}

/// Programmatically enables/disables Ray Reconstruction (or restores env default).
pub fn ask(on: Option<bool>) {
    let code = match on {
        None => 0,
        Some(false) => 1,
        Some(true) => 2,
    };
    ASKED_OVERRIDE.store(code, Release);
    refresh_enabled();
    if !asked() {
        release_guides();
    }
}

/// Whether DLSS Ray Reconstruction was requested (`VICTORY_DLSS_RR=1`, or
/// fallback alias `VICTORY_RR=1`, opt-in default off).
pub fn asked() -> bool {
    match ASKED_OVERRIDE.load(Acquire) {
        1 => false,
        2 => true,
        _ => {
            static ENV: OnceLock<bool> = OnceLock::new();
            *ENV.get_or_init(|| {
                env_flag("VICTORY_DLSS_RR")
                    .or_else(|| env_flag("VICTORY_RR"))
                    .unwrap_or(false)
            })
        }
    }
}

/// Whether DLSS Ray Reconstruction is ready to evaluate frames.
pub(crate) fn ready() -> bool {
    asked() && crate::streamline::rr_available() && !GIVEN_UP.load(Relaxed)
}

/// Keep the DLSS Super Resolution feature resident in VRAM while DLSS Ray
/// Reconstruction is active (`VICTORY_DLSS_KEEP_SR`: default ON; `0`/`off`
/// frees SR when RR runs). Prevents synchronous stalls on cutscenes and fades
/// that briefly drop back from RR to SR.
pub(crate) fn keep_sr_with_rr() -> bool {
    static KEEP: OnceLock<bool> = OnceLock::new();
    *KEEP.get_or_init(|| enabled_by_default("VICTORY_DLSS_KEEP_SR"))
}

/// Whether the GPU has enough VRAM budget (>= 10 GiB) and free headroom
/// (>= 2 GiB) to prewarm the fallback DLSS SR feature alongside RR.
pub(crate) fn prewarm_room(budget: u64, used: u64) -> bool {
    budget >= (10 << 30) && budget.saturating_sub(used) >= (2 << 30)
}

/// Whether fallback DLSS SR should be prewarmed once alongside the first RR
/// evaluation (`VICTORY_RR_PREWARM_SR`: default ON when VRAM >= 10 GiB with
/// >= 2 GiB free).
pub(crate) fn prewarm_sr() -> bool {
    static PREWARM: OnceLock<bool> = OnceLock::new();
    if !keep_sr_with_rr() || !*PREWARM.get_or_init(|| enabled_by_default("VICTORY_RR_PREWARM_SR")) {
        return false;
    }
    crate::host::host()
        .and_then(|h| h.video_memory())
        .is_some_and(|[budget, used, _, _]| prewarm_room(budget, used))
}

/// Policy for title built-in denoisers under `VICTORY_TITLE_DENOISERS`
/// (default keeps title denoisers intact — disabling all title denoisers can
/// cause red blotches on glass; `off`/`0` or `reflections` is strictly opt-in).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TitleDenoisers {
    /// Keep all title denoisers intact (default).
    Keep,
    /// Opt-in: strip reflection denoiser only.
    ReflectionsOnly,
    /// Opt-in: disable title denoisers.
    Off,
}

fn parse_title_denoisers(raw: Option<&str>) -> TitleDenoisers {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("0" | "off" | "false" | "no") => TitleDenoisers::Off,
        Some("reflections" | "reflection") => TitleDenoisers::ReflectionsOnly,
        _ => TitleDenoisers::Keep,
    }
}

/// Returns the active title denoiser policy (`VICTORY_TITLE_DENOISERS`,
/// default [`TitleDenoisers::Keep`]).
pub fn title_denoisers() -> TitleDenoisers {
    static POLICY: OnceLock<TitleDenoisers> = OnceLock::new();
    *POLICY.get_or_init(|| {
        parse_title_denoisers(std::env::var("VICTORY_TITLE_DENOISERS").ok().as_deref())
    })
}

/// Human-readable status string for settings/overlay UI.
pub fn status() -> String {
    if !crate::streamline::rr_available() {
        return "Unavailable (Streamline sl.dlss_d.dll / nvngx_dlssd.dll missing or unsupported)."
            .to_owned();
    }
    if GIVEN_UP.load(Relaxed) {
        return "Fell back to DLSS SR after driver refusals.".to_owned();
    }
    if !asked() {
        return "Off (DLSS Super Resolution active).".to_owned();
    }
    let used = USED.load(Relaxed);
    let fell = FELL_BACK.load(Relaxed);
    if used > 0 {
        format!("Active ({used} upscalings, {fell} SR fallbacks).")
    } else {
        "On (waiting for G-buffer pass).".to_owned()
    }
}

/// Ray Reconstruction model preset (`VICTORY_RR_PRESET`, default `f` = 6).
pub(crate) fn preset() -> u32 {
    static PRESET: OnceLock<u32> = OnceLock::new();
    *PRESET.get_or_init(|| {
        let raw = std::env::var("VICTORY_RR_PRESET").unwrap_or_default();
        parse_preset(&raw)
    })
}

fn parse_preset(raw: &str) -> u32 {
    match raw.trim().to_ascii_lowercase().as_str() {
        "default" => 0,
        "d" => 4,
        "e" => 5,
        "f" => 6,
        "g" => 7,
        "h" => 8,
        "i" => 9,
        "j" => 10,
        "k" => 11,
        "l" => 12,
        "m" => 13,
        _ => 6,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Roughness {
    Packed,
    Slot(usize),
    Gloss(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Normals {
    Plain,
    Oct24,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Specular {
    Albedo,
    F0,
    F0Squared,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Map {
    pub pass: Vec<u32>,
    pub albedo: usize,
    pub specular: usize,
    pub specular_kind: Specular,
    pub normals: usize,
    pub normals_kind: Normals,
    pub roughness: Roughness,
    pub specular_motion: Option<usize>,
}

fn slot_and_suffix(key: &str, value: &str) -> Result<(usize, String), String> {
    let digits = value.chars().take_while(char::is_ascii_digit).count();
    let slot = value[..digits]
        .parse::<usize>()
        .map_err(|_| format!("{key}: `{value}` is not a slot number"))?;
    Ok((slot, value[digits..].trim().to_ascii_lowercase()))
}

impl Map {
    pub(crate) fn parse(spec: &str) -> Result<Map, String> {
        let mut pass = None;
        let (mut albedo, mut specular, mut normals, mut roughness, mut specular_motion) =
            (None, None, None, None, None);
        for part in spec.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let (key, value) = part
                .split_once(':')
                .ok_or_else(|| format!("`{part}` is not key:value"))?;
            let (key, value) = (key.trim().to_ascii_lowercase(), value.trim());
            let plain = |v: &str| match slot_and_suffix(&key, v)? {
                (n, s) if s.is_empty() => Ok(n),
                (_, s) => Err(format!("{key}: `{s}` after the slot means nothing here")),
            };
            match key.as_str() {
                "pass" => {
                    let formats = value
                        .split('/')
                        .map(|f| match f.trim() {
                            "_" => Ok(0),
                            f => f
                                .parse::<u32>()
                                .map_err(|_| format!("pass: `{f}` is not a format number")),
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    pass = Some(formats);
                }
                "albedo" => albedo = Some(plain(value)?),
                "specular" => {
                    let (n, s) = slot_and_suffix(&key, value)?;
                    let kind = match s.as_str() {
                        "" => Specular::Albedo,
                        "f0" => Specular::F0,
                        "f0sq" => Specular::F0Squared,
                        _ => return Err(format!("specular: `{s}` is not f0 or f0sq")),
                    };
                    specular = Some((n, kind));
                }
                "normals" => {
                    let (n, s) = slot_and_suffix(&key, value)?;
                    let kind = match s.as_str() {
                        "" => Normals::Plain,
                        "oct24" => Normals::Oct24,
                        _ => return Err(format!("normals: `{s}` is not oct24")),
                    };
                    normals = Some((n, kind));
                }
                "roughness" => {
                    let (n, s) = slot_and_suffix(&key, value)?;
                    if !matches!(s.as_str(), "" | "a" | "gloss") {
                        return Err(format!("roughness: `{s}` is not a or gloss"));
                    }
                    roughness = Some((n, s));
                }
                "specmv" => specular_motion = Some(plain(value)?),
                _ => return Err(format!("unknown key `{key}`")),
            }
        }
        let missing = |name: &str| format!("no {name}");
        let pass = pass.ok_or_else(|| missing("pass"))?;
        let albedo = albedo.ok_or_else(|| missing("albedo"))?;
        let (specular, specular_kind) = specular.ok_or_else(|| missing("specular"))?;
        let (normals, normals_kind) = normals.ok_or_else(|| missing("normals"))?;
        let (rough_slot, how) = roughness.ok_or_else(|| missing("roughness"))?;
        let red_free = normals_kind == Normals::Oct24;
        let roughness = match (how.as_str(), rough_slot == normals) {
            ("a", true) if red_free => {
                return Err(format!("roughness:{rough_slot}a conflicts with oct24 normals"));
            }
            ("a", true) => Roughness::Packed,
            ("a", false) => {
                return Err(format!(
                    "roughness:{rough_slot}a must match normals slot ({normals})"
                ));
            }
            (_, true) if !red_free => {
                return Err(format!("roughness:{rough_slot} collides with plain normals"));
            }
            ("gloss", _) => Roughness::Gloss(rough_slot),
            _ => Roughness::Slot(rough_slot),
        };
        let map = Map {
            pass,
            albedo,
            specular,
            specular_kind,
            normals,
            normals_kind,
            roughness,
            specular_motion,
        };
        for (name, slot) in map.slots() {
            match map.pass.get(slot) {
                None => {
                    return Err(format!(
                        "{name}:{slot}: slot past pass length {}",
                        map.pass.len()
                    ));
                }
                Some(0) => return Err(format!("{name}:{slot}: null slot")),
                Some(_) => {}
            }
        }
        Ok(map)
    }

    pub(crate) fn slots(&self) -> Vec<(&'static str, usize)> {
        let mut slots = vec![
            ("albedo", self.albedo),
            ("specular", self.specular),
            ("normals", self.normals),
        ];
        if let Roughness::Slot(s) | Roughness::Gloss(s) = self.roughness {
            slots.push(("roughness", s));
        }
        if let Some(s) = self.specular_motion {
            slots.push(("specmv", s));
        }
        slots
    }

    fn roughness_slot(&self) -> usize {
        match self.roughness {
            Roughness::Packed => self.normals,
            Roughness::Slot(s) | Roughness::Gloss(s) => s,
        }
    }

    pub(crate) fn converts(&self) -> bool {
        self.normals_kind != Normals::Plain
            || self.specular_kind != Specular::Albedo
            || matches!(self.roughness, Roughness::Gloss(_))
            || self.roughness_slot() == self.normals && self.roughness != Roughness::Packed
            || self.pass.get(self.albedo).is_some_and(|&f| srgb(f))
    }

    fn plain_normals_refused(&self, format: u32) -> Option<String> {
        (self.normals_kind == Normals::Plain && !matches!(format, 2 | 6 | 10))
            .then(|| format!("format {format} is not RGB16F, RGBA16F or RGBA32F"))
    }
}

pub(crate) fn map() -> Option<Result<&'static Map, &'static str>> {
    static MAP: OnceLock<Option<Result<Map, String>>> = OnceLock::new();
    MAP.get_or_init(|| {
        let raw = std::env::var("VICTORY_RR_GBUFFER").ok();
        let spec = raw.as_deref().unwrap_or(BUILT_IN).trim();
        if spec.eq_ignore_ascii_case("none") {
            None
        } else {
            Some(Map::parse(spec))
        }
    })
    .as_ref()
    .map(|r| r.as_ref().map_err(String::as_str))
}

fn srgb(format: u32) -> bool {
    matches!(format, 29 | 72 | 75 | 78 | 91 | 93 | 99)
}

pub(crate) fn typeless(format: u32) -> bool {
    matches!(
        format,
        1 | 5 | 9 | 15 | 19 | 23 | 27 | 33 | 39 | 48 | 53 | 60 | 70 | 73 | 76 | 79 | 82 | 83 | 90 | 92 | 94 | 97
    )
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct View {
    pub world_to_view: [[f32; 4]; 4],
    pub view_to_world: [[f32; 4]; 4],
    pub position: [f32; 3],
    pub scale: [f32; 2],
}

impl View {
    pub(crate) fn of_constants(words: &[u32]) -> Option<View> {
        if words.len() < 51 {
            return None;
        }
        let w = |i: usize| f32::from_bits(words[i]);
        let block = |at: usize| -> [[f32; 4]; 4] {
            std::array::from_fn(|r| std::array::from_fn(|c| w(at + r * 4 + c)))
        };
        let (rotation, inverse) = (block(0), block(32));
        let dot = |a: &[f32; 4], b: &[f32; 4]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
        let rotation_rows = (0..3).all(|i| {
            (0..3).all(|j| {
                (dot(&rotation[i], &rotation[j]) - f32::from(u8::from(i == j))).abs() < 1e-3
            }) && rotation[i][3] == 0.0
        });
        let no_translation =
            rotation[3] == [0.0, 0.0, 0.0, 1.0] && inverse[3] == [0.0, 0.0, 0.0, 1.0];
        let transposed =
            (0..3).all(|i| (0..3).all(|j| (rotation[i][j] - inverse[j][i]).abs() < 1e-4));
        let scale = [w(16), w(21)].map(|s| if s.is_finite() && s > 0.0 { s } else { 0.0 });
        if !(rotation_rows && no_translation && transposed) {
            return None;
        }
        let position = [w(48), w(49), w(50)];
        if !position.iter().all(|p| p.is_finite()) {
            return None;
        }
        let mut world_to_view = rotation;
        // Row-vector convention (`v_row * M`): row 3 holds `-pos * R` so `[pos, 1] * WTV == [0, 0, 0, 1]`.
        for j in 0..3 {
            world_to_view[3][j] = -(position[0] * rotation[0][j]
                + position[1] * rotation[1][j]
                + position[2] * rotation[2][j]);
        }
        world_to_view[3][3] = 1.0;
        let mut view_to_world = inverse;
        view_to_world[3] = [position[0], position[1], position[2], 1.0];
        Some(View {
            world_to_view,
            view_to_world,
            position,
            scale,
        })
    }
}

pub(crate) fn note_view(words: &[u32]) {
    if let Some(view) = View::of_constants(words) {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            tracing::info!(
                forward = ?view.view_to_world[2],
                position = ?view.position,
                "captured camera view (Ray Reconstruction / DLSS-G)"
            );
        }
        *VIEW.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((view, crate::frame::current() + 1));
    }
}

pub(crate) fn note_hit_distance(resource: usize) {
    *HIT.lock().unwrap_or_else(|e| e.into_inner()) =
        Some((resource, crate::frame::current() + 1));
}

fn turned_off(cell: &OnceLock<bool>, name: &str) -> bool {
    *cell.get_or_init(|| env_flag(name) == Some(false))
}

fn camera_off() -> bool {
    static OFF: OnceLock<bool> = OnceLock::new();
    turned_off(&OFF, "VICTORY_RR_CAMERA")
}

fn translation_off() -> bool {
    static OFF: OnceLock<bool> = OnceLock::new();
    turned_off(&OFF, "VICTORY_RR_TRANSLATION")
}

fn hit_off() -> bool {
    static OFF: OnceLock<bool> = OnceLock::new();
    turned_off(&OFF, "VICTORY_RR_HIT")
}

fn view(fresh: &std::ops::RangeInclusive<u64>) -> Option<View> {
    if camera_off() {
        return None;
    }
    let (mut v, frame) = (*VIEW.lock().unwrap_or_else(|e| e.into_inner()))?;
    if !fresh.contains(&frame) {
        return None;
    }
    if translation_off() {
        v.world_to_view[3] = [0.0, 0.0, 0.0, 1.0];
        v.view_to_world[3] = [0.0, 0.0, 0.0, 1.0];
    }
    Some(v)
}

/// Latest fresh title camera view for Streamline DLSS-G (#3838), independent
/// of Ray Reconstruction's `VICTORY_RR_CAMERA` / `VICTORY_RR_TRANSLATION` flags.
pub(crate) fn latest_view() -> Option<View> {
    let now = crate::frame::current() + 1;
    let limit = fresh_frames();
    let fresh = now.saturating_sub(limit)..=now;
    let (v, frame) = (*VIEW.lock().unwrap_or_else(|e| e.into_inner()))?;
    fresh.contains(&frame).then_some(v)
}

pub(super) fn has_evaluated() -> bool {
    LAST_TAKEN.load(Relaxed) != 0
}

pub(crate) fn switching(by_rr: bool) -> bool {
    let want = if by_rr { 2 } else { 1 };
    let last = LAST_TAKEN.load(Relaxed);
    last != 0 && last != want
}

pub(crate) fn took(by_rr: bool) {
    let want = if by_rr { 2 } else { 1 };
    let before = LAST_TAKEN.swap(want, Relaxed);
    if before != 0 && before != want {
        let switches = SWITCHES.fetch_add(1, Relaxed) + 1;
        if switches <= 10 || switches.is_multiple_of(100) {
            tracing::info!(
                switches,
                to = if by_rr {
                    "Ray Reconstruction"
                } else {
                    "DLSS SR"
                },
                "DLSS: switched denoiser"
            );
        }
    }
}

pub(crate) fn eval_succeeded() {
    FAILED_IN_A_ROW.store(0, Relaxed);
    USED.fetch_add(1, Relaxed);
}

/// Discards cached G-buffer, hit-distance, and camera-view guides from frames
/// other than `keep_frame`. On a camera reset, keeping the current frame
/// retains this frame's bindings while discarding stale addresses from earlier
/// frames before a target rebuild.
pub(crate) fn reset_guides(keep_frame: Option<u64>) {
    gbuffer::reset(keep_frame);
    let _ = HIT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take_if(|(_, frame)| Some(*frame) != keep_frame);
    let _ = VIEW
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take_if(|(_, frame)| Some(*frame) != keep_frame);
}

pub(crate) fn release_guides() {
    reset_guides(None);
    convert::release_targets();
}

pub(crate) fn eval_failed(code: i32) {
    let _ = fallback(&format!(
        "Streamline slEvaluateFeature(FEATURE_DLSS_RR) failed: {} ({code})",
        crate::streamline::abi::result_name(code)
    ));
    if FAILED_IN_A_ROW.fetch_add(1, Relaxed) + 1 >= GIVE_UP_AFTER
        && !GIVEN_UP.swap(true, Relaxed)
    {
        refresh_enabled();
        tracing::warn!(
            "Ray Reconstruction: {GIVE_UP_AFTER} consecutive refusals; falling back to DLSS SR for this run"
        );
    }
}

/// Prepared G-buffer guide textures and their current host D3D12 states for
/// `slEvaluateFeature(FEATURE_DLSS_RR)`.
pub(crate) struct Guides {
    pub albedo: (ID3D12Resource, u32),
    pub specular: (ID3D12Resource, u32),
    pub normals: (ID3D12Resource, u32),
    pub roughness: Option<(ID3D12Resource, u32)>,
    pub hit: Option<(ID3D12Resource, u32)>,
    pub reactive: Option<(ID3D12Resource, u32)>,
    pub specular_mv: Option<(ID3D12Resource, u32)>,
    pub packed: bool,
    pub view: Option<View>,
    _held: Vec<crate::resource::Held>,
}

fn fallback(why: &str) -> Option<Guides> {
    FELL_BACK.fetch_add(1, Relaxed);
    static LAST: Mutex<String> = Mutex::new(String::new());
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if *last != why {
        tracing::warn!(
            used = USED.load(Relaxed),
            fell_back = FELL_BACK.load(Relaxed),
            "Ray Reconstruction: {why}; DLSS SR upscales this frame"
        );
        why.clone_into(&mut last);
    }
    None
}

fn prepared_texture(
    list: &HostList,
    resource: usize,
    name: &str,
    held: &mut Vec<crate::resource::Held>,
    least: [u32; 2],
) -> Result<(ID3D12Resource, u32), String> {
    let Some(pinned) = crate::resource::hold(resource as crate::object::This) else {
        return Err(format!("{name}: texture released"));
    };
    let this = pinned.get();
    held.push(pinned);
    if crate::external::prepare_input(list, this).is_none() {
        return Err(format!("{name}: input could not be prepared"));
    }
    let Some((tex, state)) = crate::external::host_texture(list, this, ALL_SHADER_RESOURCE) else {
        return Err(format!("{name}: no host copy"));
    };
    // SAFETY: live D3D12 resource.
    let desc = unsafe { tex.GetDesc() };
    if desc.Width < u64::from(least[0]) || desc.Height < least[1] {
        return Err(format!(
            "{name} is {}x{}, smaller than render {}x{}",
            desc.Width, desc.Height, least[0], least[1]
        ));
    }
    list.keep(&tex);
    Ok((tex, state))
}

/// Captures and converts this frame's G-buffer guides for DLSS Ray
/// Reconstruction (`slEvaluateFeature(FEATURE_DLSS_RR)`). Returns `None` on
/// frames without a fresh G-buffer (menus, cutscenes, fades) so the caller
/// falls back seamlessly to DLSS SR.
pub(crate) fn capture_frame(
    list: &HostList,
    render: [u32; 2],
    flags: u32,
    color: Option<&ID3D12Resource>,
) -> Option<Guides> {
    if !ready() {
        return None;
    }
    let map = match map() {
        None => return fallback("VICTORY_RR_GBUFFER=none disables G-buffer detection"),
        Some(Err(why)) => return fallback(&format!("VICTORY_RR_GBUFFER invalid: {why}")),
        Some(Ok(map)) => map,
    };
    if flags & FFX_HDR == 0 {
        return fallback("colour input is not HDR");
    }
    let now = crate::frame::current() + 1;
    let bound = if let Some(bound) = gbuffer::latest_for(render) {
        bound
    } else if let Some(other) = gbuffer::latest() {
        return fallback(&format!(
            "G-buffer size {}x{} != render {}x{}",
            other.size[0], other.size[1], render[0], render[1]
        ));
    } else {
        return fallback(&format!(
            "G-buffer {} not yet seen",
            gbuffer::pass_key(&map.pass)
        ));
    };
    let limit = fresh_frames();
    let fresh = now.saturating_sub(limit)..=now;
    if !fresh.contains(&bound.frame) {
        return fallback(&format!(
            "G-buffer {} not bound in the last {limit} frames",
            gbuffer::pass_key(&map.pass)
        ));
    }
    let mut held = Vec::new();
    let mut hit_tex = None;
    if !hit_off() {
        let noted = *HIT.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((res, frame)) = noted
            && fresh.contains(&frame)
            && let Ok((tex, state)) =
                prepared_texture(list, res, "specular hit distance", &mut held, [1, 1])
            && matches!(unsafe { tex.GetDesc() }.Format.0 as u32, 41 | 54)
        {
            hit_tex = Some((tex, state));
        }
    }
    let mut slot_tex = |slot: usize, name: &str| -> Result<(ID3D12Resource, u32), String> {
        let &addr = bound
            .slots
            .get(slot)
            .ok_or_else(|| format!("{name}: slot {slot} missing"))?;
        prepared_texture(list, addr, name, &mut held, render)
    };
    let view = view(&fresh);
    if map.converts() {
        let mut cache: Vec<(usize, ID3D12Resource)> = Vec::new();
        let mut get_slot = |slot: usize, name: &str| -> Result<ID3D12Resource, String> {
            if let Some((_, t)) = cache.iter().find(|(s, _)| *s == slot) {
                return Ok(t.clone());
            }
            let (t, _) = slot_tex(slot, name)?;
            cache.push((slot, t.clone()));
            Ok(t)
        };
        let albedo_in = match get_slot(map.albedo, "albedo") {
            Ok(t) => t,
            Err(why) => return fallback(&why),
        };
        let normals_in = match get_slot(map.normals, "normals") {
            Ok(t) => t,
            Err(why) => return fallback(&why),
        };
        let rough_in = match get_slot(map.roughness_slot(), "roughness") {
            Ok(t) => t,
            Err(why) => return fallback(&why),
        };
        let specular_in = match get_slot(map.specular, "specular") {
            Ok(t) => t,
            Err(why) => return fallback(&why),
        };
        let inputs = [
            convert::Input {
                texture: &albedo_in,
                view_format: map.pass[map.albedo],
            },
            convert::Input {
                texture: &normals_in,
                view_format: map.pass[map.normals],
            },
            convert::Input {
                texture: &rough_in,
                view_format: map.pass[map.roughness_slot()],
            },
            convert::Input {
                texture: &specular_in,
                view_format: map.pass[map.specular],
            },
        ];
        if let Some(why) = map.plain_normals_refused(convert::view_format(&inputs[1]).0 as u32) {
            return fallback(&format!("normals: {why}"));
        }
        let specular_mv = map
            .specular_motion
            .and_then(|slot| slot_tex(slot, "specular motion vectors").ok())
            .filter(|(t, _)| matches!(unsafe { t.GetDesc() }.Format.0, 16 | 34));
        let made = match convert::record(
            list,
            render,
            convert::Kinds::of(map),
            &inputs,
            hit_tex.as_ref().map(|(t, _)| t),
            color,
            view,
        ) {
            Ok(m) => m,
            Err(why) => return fallback(&why),
        };
        let convert::Outputs {
            albedo,
            specular,
            normals,
            hit,
            reactive,
        } = made;
        return Some(Guides {
            albedo: (albedo, ALL_SHADER_RESOURCE),
            specular: (specular, ALL_SHADER_RESOURCE),
            normals: (normals, ALL_SHADER_RESOURCE),
            roughness: None,
            hit: hit.map(|t| (t, ALL_SHADER_RESOURCE)),
            reactive: reactive.map(|t| (t, ALL_SHADER_RESOURCE)),
            specular_mv,
            packed: true,
            view,
            _held: held,
        });
    }
    let albedo = match slot_tex(map.albedo, "albedo") {
        Ok(t) => t,
        Err(why) => return fallback(&why),
    };
    let specular = match slot_tex(map.specular, "specular") {
        Ok(t) => t,
        Err(why) => return fallback(&why),
    };
    let normals = match slot_tex(map.normals, "normals") {
        Ok(t) => t,
        Err(why) => return fallback(&why),
    };
    let roughness = match map.roughness {
        Roughness::Packed => None,
        Roughness::Slot(s) | Roughness::Gloss(s) => match slot_tex(s, "roughness") {
            Ok(t) => Some(t),
            Err(why) => return fallback(&why),
        },
    };
    let specular_mv = map
        .specular_motion
        .and_then(|s| slot_tex(s, "specular motion vectors").ok());
    let hit = hit_tex.filter(|(t, _)| {
        // SAFETY: live texture.
        let desc = unsafe { t.GetDesc() };
        desc.Width >= u64::from(render[0]) && desc.Height >= render[1]
    });
    Some(Guides {
        albedo,
        specular,
        normals,
        roughness,
        hit,
        reactive: None,
        specular_mv,
        packed: map.roughness == Roughness::Packed,
        view,
        _held: held,
    })
}

/// Counts for the periodic DLSS log line: `(rr_used, sr_fallbacks, switches)`.
pub(crate) fn line_counts() -> (u64, u64, u64) {
    (
        USED.load(Relaxed),
        FELL_BACK.load(Relaxed),
        SWITCHES.load(Relaxed),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_map_matches_default_gbuffer() {
        let map = Map::parse(BUILT_IN).unwrap();
        assert_eq!(map.pass, vec![29, 28, 28, 28, 34, 28]);
        assert_eq!((map.albedo, map.specular, map.normals), (0, 2, 1));
        assert_eq!(
            (map.normals_kind, map.specular_kind, map.roughness),
            (Normals::Oct24, Specular::F0Squared, Roughness::Gloss(1))
        );
        assert!(map.converts());
        assert_eq!(map.roughness_slot(), 1);
    }

    #[test]
    fn switching_triggers_reset_only_when_changing_mode() {
        LAST_TAKEN.store(0, Relaxed);
        assert!(!switching(true) && !switching(false));
        took(false);
        assert!(!switching(false));
        assert!(switching(true));
        took(true);
        assert!(!switching(true));
        assert!(switching(false));
        LAST_TAKEN.store(0, Relaxed);
    }

    #[test]
    fn default_rr_preset_is_f_and_parses_presets() {
        assert_eq!(parse_preset(""), 6);
        assert_eq!(parse_preset("default"), 0);
        assert_eq!(parse_preset("d"), 4);
        assert_eq!(parse_preset("E"), 5);
        assert_eq!(parse_preset("f"), 6);
    }

    #[test]
    fn prewarm_room_requires_10_gib_budget_and_2_gib_free() {
        let gib = 1u64 << 30;
        assert!(prewarm_room(16 * gib, 8 * gib));
        assert!(prewarm_room(10 * gib, 8 * gib));
        assert!(!prewarm_room(10 * gib, 9 * gib));
        assert!(!prewarm_room(8 * gib, 4 * gib));
    }

    #[test]
    fn title_denoisers_default_to_keep() {
        assert_eq!(parse_title_denoisers(None), TitleDenoisers::Keep);
        assert_eq!(parse_title_denoisers(Some("1")), TitleDenoisers::Keep);
        assert_eq!(parse_title_denoisers(Some("0")), TitleDenoisers::Off);
        assert_eq!(parse_title_denoisers(Some("off")), TitleDenoisers::Off);
        assert_eq!(
            parse_title_denoisers(Some("reflections")),
            TitleDenoisers::ReflectionsOnly
        );
    }

    #[test]
    fn view_world_to_view_maps_camera_position_to_origin() {
        let r = [
            [0.0f32, -1.0, 0.0, 0.0],
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ];
        let inv = [
            [0.0f32, 1.0, 0.0, 0.0],
            [-1.0, 0.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ];
        let pos = [12.5f32, -34.25, 7.75];
        let mut words = vec![0u32; 51];
        for row in 0..4 {
            for col in 0..4 {
                words[row * 4 + col] = r[row][col].to_bits();
                words[32 + row * 4 + col] = inv[row][col].to_bits();
            }
        }
        words[16] = 1.0f32.to_bits();
        words[21] = 1.0f32.to_bits();
        words[48] = pos[0].to_bits();
        words[49] = pos[1].to_bits();
        words[50] = pos[2].to_bits();

        let view = View::of_constants(&words).expect("valid camera constants");
        let p = [pos[0], pos[1], pos[2], 1.0f32];
        let mut transformed = [0.0f32; 4];
        for j in 0..4 {
            transformed[j] = (0..4).map(|i| p[i] * view.world_to_view[i][j]).sum();
        }
        for (actual, expected) in transformed.iter().zip([0.0f32, 0.0, 0.0, 1.0]) {
            assert!((actual - expected).abs() < 1e-5, "got {transformed:?}");
        }
        assert_eq!(view.view_to_world[3], [pos[0], pos[1], pos[2], 1.0]);
    }

    #[test]
    fn guide_age_limit_clamps_within_one_to_four() {
        assert_eq!(guide_age_limit(""), MAX_FRESH_FRAMES);
        assert_eq!(guide_age_limit("0"), 1);
        assert_eq!(guide_age_limit("1"), 1);
        assert_eq!(guide_age_limit("2"), 2);
        assert_eq!(guide_age_limit("4"), 4);
        assert_eq!(guide_age_limit("600"), MAX_FRESH_FRAMES);
        assert_eq!(guide_age_limit("invalid"), MAX_FRESH_FRAMES);
    }

    #[test]
    fn view_freshness_and_reset_guides_discard_stale_entries() {
        let dummy = View {
            world_to_view: [
                [1.0, 0.0, 0.0, 0.0],
                [0.0, 1.0, 0.0, 0.0],
                [0.0, 0.0, 1.0, 0.0],
                [0.0, 0.0, 0.0, 1.0],
            ],
            view_to_world: [
                [1.0, 0.0, 0.0, 0.0],
                [0.0, 1.0, 0.0, 0.0],
                [0.0, 0.0, 1.0, 0.0],
                [1.0, 2.0, 3.0, 1.0],
            ],
            position: [1.0, 2.0, 3.0],
            scale: [1.0, 1.0],
        };
        *VIEW.lock().unwrap_or_else(|e| e.into_inner()) = Some((dummy, 10));
        *HIT.lock().unwrap_or_else(|e| e.into_inner()) = Some((0x1234, 10));
        assert!(view(&(10..=14)).is_some());
        assert!(view(&(15..=19)).is_none());

        reset_guides(Some(10));
        assert!(VIEW.lock().unwrap_or_else(|e| e.into_inner()).is_some());
        assert!(HIT.lock().unwrap_or_else(|e| e.into_inner()).is_some());

        reset_guides(Some(11));
        assert!(VIEW.lock().unwrap_or_else(|e| e.into_inner()).is_none());
        assert!(HIT.lock().unwrap_or_else(|e| e.into_inner()).is_none());
    }
}
