//! Rules for single programs, keyed by hash: what of the translator's sources
//! and per-program tables applies to one container, as one digest
//! ([`rules_for`]) that joins the container in its cache entry's key
//! (`victory-gpu`'s `shader_cache`). The general translator sources
//! ([`crate::sources`]) are keyed globally; what only some programs reach is
//! keyed here, under the same gates `translate` reaches it by:
//!
//! - the per-program tables of [`by_hash`]'s data modules (the entries of
//!   `emit/by_hash/*.rs`): a program's key takes the entries that match it, so
//!   an edit of one entry invalidates only the programs it names;
//! - the scoped subsystem sources ([`crate::scoped_sources`]): a program's key
//!   takes the BLAKE3 of a subsystem's source only when the program reaches
//!   that subsystem (a wave64 compute program of several host waves for
//!   `own_bits` and `pair`, BVH node tests for `intersect`, cube image sites
//!   for `cube_array`, float min/max/med3 for `minmax`, MODE writes for
//!   `round16`, typed buffer stores for `buffer_store`, `ds_sub_u32` for
//!   `memory`, the one transmission tile container for `water_tile_append`);
//! - the B12 NVIDIA shadow policy's host facts (Blackwell, driver version)
//!   and override, for the one matched compute program only
//!   ([`SHADOW_TILED_CASCADES`]): a driver change keys that entry alone.
//!
//! A container nothing applies to keys [`NO_RULES`]. The gates here are
//! conservative supersets of the ones `translate` reaches the subsystems by
//! (a feature scan of the program's console code, not the lowering's own
//! analyses): a program may carry a digest it does not use, never miss one it
//! does. `tests/sources.rs` audits that core reaches the scoped subsystems
//! only at the known sites.

use crate::dxbc::{Container, FourCC};
use crate::native::{HwStage, NativeProgram, StageIo};

// The per-program tables: data entries, not translator sources. Each program's
// key takes the entries that match it (below); `crate::sources` holds none of
// them (`tests/sources.rs`).
pub(crate) mod face_programs;
pub(crate) mod last_resort;
pub(crate) mod lds_bytes;
pub(crate) mod loops_open;
pub(crate) mod rounded_point_samples;
pub(crate) mod stripped_gone;
pub(crate) mod unfolded;
pub(crate) mod water_tile;
pub(crate) mod wide_groups;
pub(crate) mod wide_skip;
pub(crate) mod write_only;

/// [`rules_for`] of a program nothing applies to.
pub const NO_RULES: [u8; 32] = [0; 32];

/// The hash `c` is known by, as a number (the first 16 hex digits of the
/// BLAKE3 of its container bytes, matching `sites::TABLE`).
pub(super) fn hash(c: &Container) -> u64 {
    let h = blake3::hash(c.raw);
    u64::from_be_bytes(h.as_bytes()[..8].try_into().expect("8 bytes"))
}

/// FNV-1a 64-bit fingerprint of raw GFX10 code bytes, matching `by_hash::lds_bytes`
/// and `emit::reflection_fullres`.
pub(super) fn code_key(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Per-program LDS byte allocation override from `by_hash::lds_bytes`, keyed by
/// original code length and FNV-1a 64-bit fingerprint.
pub(super) fn lds_rule(len: usize, fnv: u64) -> Option<u32> {
    lds_bytes::LDS_BYTES
        .iter()
        .find(|&&(l, h, _)| l == len && h == fnv)
        .map(|&(_, _, bytes)| bytes)
}

/// Effective LDS byte allocation for compute stage `cs` and raw code bytes:
/// uses `by_hash::lds_bytes` when matched, otherwise `cs.lds_bytes()`.
pub(super) fn lds_bytes(code: &[u8], cs: &crate::native::ComputeIo) -> u32 {
    lds_rule(code.len(), code_key(code)).unwrap_or_else(|| cs.lds_bytes())
}

thread_local! {
    /// Whether the current translation nudges non-truncating immediate point
    /// samples (`ROUNDED_POINT_SAMPLES`).
    static ROUNDED_POINTS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `f` with the sun-shadow point-sample rounding nudge on or off on this
/// thread, restoring the previous setting even on unwind.
pub(super) fn with_rounded_points<R>(on: bool, f: impl FnOnce() -> R) -> R {
    crate::scope::with_cell(&ROUNDED_POINTS, on, f)
}

/// Whether the current translation applies the point-sample rounding nudge.
pub(super) fn rounded_points_on() -> bool {
    ROUNDED_POINTS.get()
}

/// Whether `h` is listed in `by_hash::rounded_point_samples`.
pub(super) fn rounded_point_samples_of(h: u64) -> bool {
    rounded_point_samples::ROUNDED_POINT_SAMPLES.contains(&h)
}

/// Whether `c` is listed in `by_hash::rounded_point_samples`.
pub(super) fn rounded_point_samples(c: &Container) -> bool {
    rounded_point_samples_of(hash(c))
}

/// Whether `h` keeps stripped `s_cbranch_execz` branches as `ir::Left` marks
/// (`by_hash::stripped_gone`).
pub(super) fn stripped_gone_of(h: u64) -> bool {
    stripped_gone::STRIPPED_GONE.contains(&h)
}

/// Whether `c` keeps stripped `s_cbranch_execz` branches as `ir::Left` marks.
pub(super) fn stripped_gone(c: &Container) -> bool {
    stripped_gone_of(hash(c))
}

/// Whether `h` opens the cautious half of the skip stall guard (`by_hash::loops_open`).
pub(super) fn loops_open_of(h: u64) -> bool {
    loops_open::LOOPS_OPEN.contains(&h)
}

/// Whether `c` opens the cautious half of the skip stall guard.
pub(super) fn loops_open(c: &Container) -> bool {
    loops_open_of(hash(c))
}

/// `CS_ShadowRenderTiledCascadesAlphaCB`: chooses a filter for the whole
/// console wave; on NVIDIA wave32, route through exact wave-pair lowering
/// before approximate local-waves fallback so both 32-lane halves stay aligned.
pub(crate) const NVIDIA_PAIR_FIRST: u64 = 0x922e_1d0e_e1e1_9a85;

/// Whether `h` should try exact wave-pair lowering before approximate
/// local-waves fallback on host `nvidia`.
pub(super) fn nvidia_pair_first_of(h: u64, nvidia: bool) -> bool {
    nvidia && h == NVIDIA_PAIR_FIRST
}

/// Whether `c` should try exact wave-pair lowering before approximate
/// local-waves fallback on the current host.
pub(super) fn nvidia_pair_first(c: &Container) -> bool {
    nvidia_pair_first_of(hash(c), super::lower::host_is_nvidia())
}

/// B12: the title's `CS_ShadowRenderTiledCascades` compute program, by the
/// 16 hex digits of its container's BLAKE3 (`with_program`'s format). The
/// hash is not named anywhere in our tree, but the same title's container
/// translates here (`translate` takes the same format).
///
/// On NVIDIA Blackwell (RTX 50xx) with a driver in 616.00..621.00, larp's
/// `ptxas` ran out of memory compiling this program (larp #249/#230/#520/
/// #750); its `-Od` replacement sidecar avoided that. We keep no replacement
/// HLSL: the matched program's translation runs with the clean-up passes
/// off ([`super::with_shader_opt`]`(0)`), a less optimised DXIL the driver's
/// compiler may swallow instead.
///
/// Honest risk: larp's OOM was on the replacement HLSL compiled with `-O3`,
/// not necessarily on our translated DXIL. Whether this helps our output
/// must be measured on an RTX 5090 with driver 617.42 (in the range) before
/// the policy is trusted; the mechanism is portable, the effect unverified.
/// Ada/Ampere/Turing keep the full passes: unoptimised code there drew
/// blocky shadows (larp #1201).
pub(crate) const SHADOW_TILED_CASCADES: &str = "191ecaed66eea3b1";

/// Whether the program of this hash and stage is the one the NVIDIA shadow
/// policy reaches (B12): the gate [`rules_for`] keys the host facts by and
/// [`shadow_od_wanted`] applies them by, the same on both sides.
fn shadow_matched(hash: &str, stage: Option<HwStage>) -> bool {
    stage == Some(HwStage::Cs) && hash == SHADOW_TILED_CASCADES
}

/// The B12 policy decision (a port of larp `shader_replace.rs`'s
/// `nvidia_shadow_policy`, our per-hash form): whether the matched program
/// translates with the clean-up passes off (the `-Od` equivalent).
///
/// Only compute [`SHADOW_TILED_CASCADES`] is reached. `env_override`
/// (`VICTORY_NVIDIA_SHADOW_REPLACE`): `1`/`o3`/`on` force the full passes,
/// `od` forces them off, `0`/`off`/`skip` disable the policy; unset, `auto`
/// or anything else detects: Blackwell and a driver in `61600..62100`
/// (616.00..620.99 in the public form, e.g. 61742 for 617.42). Every other
/// program, and Ada/Ampere/Turing, keep the full passes (`-O3`). Pure, for
/// testing.
pub(crate) fn shadow_od_policy(
    hash: &str,
    stage: Option<HwStage>,
    env_override: Option<&str>,
    driver_version: Option<u32>,
    is_blackwell: bool,
) -> bool {
    if !shadow_matched(hash, stage) {
        return false;
    }
    match env_override.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        Some("1" | "o3" | "on") => return false,
        Some("od") => return true,
        Some("0" | "off" | "skip") => return false,
        _ => {}
    }
    is_blackwell && driver_version.is_some_and(|v| (61600..62100).contains(&v))
}

/// Whether `container`'s translation runs with the clean-up passes off
/// (B12): [`shadow_od_policy`] over the container's own hash and stage and
/// the host facts ([`super::set_host_nvidia_shadow`]). The same gate
/// [`rules_for`] feeds tag 20 by, so a cached entry is never served for a
/// different decision.
pub(crate) fn shadow_od_wanted(container: &[u8]) -> bool {
    let hash = blake3::hash(container).to_hex();
    if &hash[..16] != SHADOW_TILED_CASCADES {
        return false;
    }
    let Ok(c) = Container::parse(container) else {
        return false;
    };
    let stage = translated_program(&c).map(|p| p.stage);
    let env = std::env::var_os("VICTORY_NVIDIA_SHADOW_REPLACE");
    shadow_od_policy(
        &hash[..16],
        stage,
        env.as_deref().and_then(|v| v.to_str()),
        super::host_nvidia_driver(),
        super::host_nvidia_blackwell(),
    )
}

/// Feeds the B12 policy's key (tag 20) when the program matches: the host
/// facts and the override value, so the matched program's entry — and only
/// its — is keyed by the driver it was translated for. Returns whether
/// anything was fed. The one place [`rules_for`] and its tests share.
fn feed_shadow(
    f: &mut Feed,
    hash: &str,
    stage: Option<HwStage>,
    blackwell: bool,
    driver: Option<u32>,
    env_override: Option<&std::ffi::OsStr>,
) -> bool {
    if !shadow_matched(hash, stage) {
        return false;
    }
    f.u64(20);
    f.bytes(SHADOW_TILED_CASCADES.as_bytes());
    f.u64(u64::from(blackwell));
    f.u64(u64::from(driver.is_some()));
    f.u64(u64::from(driver.unwrap_or(0)));
    f.u64(u64::from(env_override.is_some()));
    if let Some(value) = env_override {
        f.bytes(value.as_encoded_bytes());
    }
    true
}

/// The scoped subsystem sources' digests, computed once each.
fn scoped_digest(cell: &'static std::sync::OnceLock<[u8; 32]>, text: &'static str) -> &'static [u8; 32] {
    cell.get_or_init(|| *blake3::hash(text.as_bytes()).as_bytes())
}

fn scoped_own_bits() -> &'static [u8; 32] {
    static DIGEST: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    scoped_digest(&DIGEST, crate::SCOPED_OWN_BITS)
}

fn scoped_intersect() -> &'static [u8; 32] {
    static DIGEST: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    scoped_digest(&DIGEST, crate::SCOPED_INTERSECT)
}

fn scoped_pair() -> &'static [u8; 32] {
    static DIGEST: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    scoped_digest(&DIGEST, crate::SCOPED_PAIR)
}

fn scoped_water_tile() -> &'static [u8; 32] {
    static DIGEST: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    scoped_digest(&DIGEST, crate::SCOPED_WATER_TILE)
}

fn scoped_cube_array() -> &'static [u8; 32] {
    static DIGEST: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    scoped_digest(&DIGEST, crate::SCOPED_CUBE_ARRAY)
}

fn scoped_minmax() -> &'static [u8; 32] {
    static DIGEST: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    scoped_digest(&DIGEST, crate::SCOPED_MINMAX)
}

fn scoped_round16() -> &'static [u8; 32] {
    static DIGEST: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    scoped_digest(&DIGEST, crate::SCOPED_ROUND16)
}

fn scoped_buffer_store() -> &'static [u8; 32] {
    static DIGEST: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    scoped_digest(&DIGEST, crate::SCOPED_BUFFER_STORE)
}

fn scoped_memory() -> &'static [u8; 32] {
    static DIGEST: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    scoped_digest(&DIGEST, crate::SCOPED_MEMORY)
}

fn scoped_rayquery() -> &'static [u8; 32] {
    static DIGEST: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    scoped_digest(&DIGEST, crate::SCOPED_RAYQUERY)
}

fn scoped_sites_plan() -> &'static [u8; 32] {
    static DIGEST: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    scoped_digest(&DIGEST, crate::SCOPED_SITES_PLAN)
}

fn scoped_meshexact() -> &'static [u8; 32] {
    static DIGEST: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    scoped_digest(&DIGEST, crate::SCOPED_MESHEXACT)
}

fn scoped_meshcounts() -> &'static [u8; 32] {
    static DIGEST: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    scoped_digest(&DIGEST, crate::SCOPED_MESHCOUNTS)
}

fn scoped_perm() -> &'static [u8; 32] {
    static DIGEST: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    scoped_digest(&DIGEST, crate::SCOPED_PERM)
}

fn scoped_reflection_fullres() -> &'static [u8; 32] {
    static DIGEST: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    scoped_digest(&DIGEST, crate::SCOPED_REFLECTION_FULLRES)
}

fn scoped_postfx() -> &'static [u8; 32] {
    static DIGEST: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    scoped_digest(&DIGEST, crate::SCOPED_POSTFX)
}

/// Combines a program's base [`rules_for`] digest with any active post-processing
/// strips (`emit/postfx.rs`). Returns `rules` unchanged when `!strips.any()` so
/// keeping all post-processing effects ON incurs 0% cache invalidation; when any
/// strip is active, mixes in the strip mask and `SCOPED_POSTFX`'s digest.
pub fn postfx_key(rules: [u8; 32], strips: super::postfx::Strips) -> [u8; 32] {
    if !strips.any() {
        return rules;
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update(&rules);
    hasher.update(b"postfx strips");
    hasher.update(&[
        u8::from(strips.vignette),
        u8::from(strips.gradient),
        u8::from(strips.dof),
        u8::from(strips.heat_haze),
    ]);
    hasher.update(scoped_postfx());
    *hasher.finalize().as_bytes()
}

/// The program `translate` builds from a container: its first vertex, pixel,
/// compute or mesh program (`emit::translate_plain`), or none.
fn translated_program(c: &Container) -> Option<NativeProgram> {
    let dxil = c.part(FourCC::DXIL).or(c.part(FourCC::ACCC))?;
    crate::native_programs(dxil.data)
        .ok()?
        .into_iter()
        .find(|p| matches!(p.stage, HwStage::Vs | HwStage::Ps | HwStage::Cs | HwStage::Ms))
}

/// The threads to a group of a compute program (0 of any other stage).
fn cs_threads(program: Option<&NativeProgram>) -> u32 {
    match program.map(|p| &p.io) {
        Some(StageIo::Cs(cs)) => cs.threads.iter().product::<u32>(),
        _ => 0,
    }
}

/// What of the console code reaches the scoped subsystems: a scan of the
/// program's instructions, a conservative superset of the lowering's own
/// analyses (which decide per site, not per program).
#[derive(Default)]
struct Features {
    /// `image_bvh_intersect_ray` / `image_bvh64_intersect_ray` (`intersect`).
    bvh: bool,
    /// A cube image site, `dim` 3 (`cube_array`).
    cube: bool,
    /// Float maximum, minimum or median of three (`minmax`).
    minmax: bool,
    /// A MODE write: `s_round_mode` or `s_setreg*` (`round16`).
    round16: bool,
    /// A typed-format buffer store (`buffer_store`).
    buffer_store: bool,
    /// `ds_sub_u32`, an LDS atomic subtraction (`memory`).
    memory: bool,
}

impl Features {
    /// Every feature: what a program that does not decode conservatively
    /// carries (its translation fails anyway; the key must not be the one of
    /// a program that reaches nothing).
    const ALL: Self = Self {
        bvh: true,
        cube: true,
        minmax: true,
        round16: true,
        buffer_store: true,
        memory: true,
    };
}

fn scan_features(code: &[u8]) -> Features {
    let Ok(list) = crate::gfx10::decode(code) else {
        return Features::ALL;
    };
    let mut f = Features::default();
    for inst in &list {
        let Some(name) = inst.name() else { continue };
        f.bvh |= matches!(name, "image_bvh_intersect_ray" | "image_bvh64_intersect_ray");
        if let crate::gfx10::Fields::Image { dim, .. } = inst.fields(true) {
            f.cube |= dim == 3;
        }
        f.minmax |= matches!(
            name,
            "v_max_f32" | "v_min_f32" | "v_max3_f32" | "v_min3_f32" | "v_med3_f32"
        ) || name.contains("max_f16")
            || name.contains("min_f16")
            || name.contains("max3_f16")
            || name.contains("min3_f16")
            || name.contains("med3_f16");
        f.round16 |= matches!(name, "s_round_mode" | "s_setreg_imm32_b32" | "s_setreg_b32");
        f.buffer_store |= name.starts_with("buffer_store_format_");
        f.memory |= name == "ds_sub_u32";
    }
    f
}

/// The rules and scoped subsystem sources that apply to `container`, as one
/// digest for its cache entry's key; [`NO_RULES`] when none applies. The
/// tables' entries are fed only when they match this program, the scoped
/// digests only under the gates `translate` reaches them by (supersets: the
/// host's wave size and the switches are in the global key beside this one).
pub fn rules_for(container: &[u8]) -> [u8; 32] {
    let Ok(c) = Container::parse(container) else {
        return NO_RULES;
    };
    // The hash run logs name the program by (`emit::with_program`), beside the
    // digest the container's own header carries (the wide/write-only tables).
    let hash = blake3::hash(container).to_hex();
    let hex16 = &hash[..16];
    let h = self::hash(&c);
    let program = translated_program(&c);
    let host32 = super::lower::host_max_wave() == 32;
    let threads = cs_threads(program.as_ref());
    let wave64_cs = program.as_ref().is_some_and(|p| p.wave64 && p.stage == HwStage::Cs);
    let code_bytes = program.as_ref().map(|p| p.patched_code());
    let features = code_bytes
        .as_deref()
        .map(scan_features)
        .unwrap_or(Features::ALL);
    let code_features = code_bytes
        .as_deref()
        .map(crate::gfx10::scan_features)
        .unwrap_or(crate::gfx10::CodeFeatures::ALL);

    let mut f = Feed(blake3::Hasher::new());
    let mut any = false;
    macro_rules! tag {
        ($tag:expr) => {{
            f.u64($tag);
            any = true;
        }};
    }

    // The wave-wide default's tables, by the header digest and group size
    // (`emit::wide_by_default`).
    for (want, table) in [
        (64u32, &wide_groups::GROUPS_OF_64[..]),
        (128, &wide_groups::GROUPS_OF_128[..]),
        (512, &wide_groups::GROUPS_OF_512[..]),
    ] {
        if threads == want {
            for entry in table.iter().filter(|e| **e == c.digest) {
                tag!(1);
                f.bytes(entry);
            }
        }
    }
    // The write-only LDS retry's kernels (`emit::known_write_only_kernel`).
    for entry in write_only::WRITE_ONLY_KERNELS.iter().filter(|e| **e == c.digest) {
        tag!(2);
        f.bytes(entry);
    }
    // The LDS bounds' default exemption (`analysis::lds_bounds_exempt`).
    for entry in face_programs::FACE_PROGRAMS.iter().filter(|h| **h == hex16) {
        tag!(3);
        f.bytes(entry.as_bytes());
    }
    // The wave-wide last resort's default skip (`analysis::wide_fallback_skipped`,
    // prefixes) and the LDS last resort's default list (`analysis::last_resort_wanted`).
    for entry in wide_skip::WIDE_SKIP_DEFAULT.iter().filter(|h| hex16.starts_with(*h)) {
        tag!(4);
        f.bytes(entry.as_bytes());
    }
    for entry in last_resort::LAST_RESORT_DEFAULT.iter().filter(|h| hex16.starts_with(*h)) {
        tag!(5);
        f.bytes(entry.as_bytes());
    }
    // The folded form's default skip, by the texts the container holds
    // (`emit::fold_named`).
    for text in unfolded::UNFOLDED_BY_DEFAULT.iter().filter(|t| {
        let t = t.as_bytes();
        c.parts.iter().any(|p| p.data.windows(t.len()).any(|w| w == t))
    }) {
        tag!(6);
        f.bytes(text.as_bytes());
    }
    // The one transmission tile program (`emit::water_tile_append`).
    if c.digest == water_tile::CONTAINER_ID {
        tag!(7);
        f.bytes(&water_tile::CONTAINER_ID);
        f.u64(water_tile::PROGRAM_ID);
        f.usize(water_tile::PROGRAM_BYTES);
    }

    // The scoped subsystems, under the gates `translate` reaches them by.
    // `own_bits`: a wave64 compute program of more than 32 threads on a host
    // of 32-lane waves (`lower.rs`'s exchange, `own_bits::find`).
    if wave64_cs && host32 && threads > 32 {
        tag!(11);
        f.bytes(scoped_own_bits());
    }
    // `intersect`: the console's ray-tracing node test.
    if features.bvh {
        tag!(12);
        f.bytes(scoped_intersect());
    }
    // `pair`: a wave64 compute program of whole console waves on a 32-lane
    // host (`emit_once`'s last form, `widen`'s pairs).
    if wave64_cs && host32 && threads >= 64 && threads % 64 == 0 {
        tag!(13);
        f.bytes(scoped_pair());
    }
    // `water_tile_append`: the one container, on a 32-lane host
    // (`translate_plain`).
    if host32 && c.digest == water_tile::CONTAINER_ID {
        tag!(14);
        f.bytes(scoped_water_tile());
    }
    // `cube_array`: cube image sites.
    if features.cube {
        tag!(15);
        f.bytes(scoped_cube_array());
    }
    // `minmax`: float maximum, minimum, median of three.
    if features.minmax {
        tag!(16);
        f.bytes(scoped_minmax());
    }
    // `round16`: MODE writes.
    if features.round16 {
        tag!(17);
        f.bytes(scoped_round16());
    }
    // `buffer_store`: typed-format buffer stores.
    if features.buffer_store {
        tag!(18);
        f.bytes(scoped_buffer_store());
    }
    // `memory`: LDS atomic subtraction.
    if features.memory {
        tag!(19);
        f.bytes(scoped_memory());
    }
    // B12: the NVIDIA shadow policy's host facts and override, only for the
    // one matched program (`shadow_od_policy`): a driver update invalidates
    // that single entry (PARTIAL). The facts are deliberately not in the
    // global build (`victory-gpu`'s `shader_cache`), which would invalidate
    // every kept translation (FULL) on each driver change.
    if feed_shadow(
        &mut f,
        hex16,
        program.as_ref().map(|p| p.stage),
        super::host_nvidia_blackwell(),
        super::host_nvidia_driver(),
        std::env::var_os("VICTORY_NVIDIA_SHADOW_REPLACE").as_deref(),
    ) {
        any = true;
    }
    // C2 HWRT: per-program ray-query sites (`emit/sites/table.rs`, tag 8) and
    // scoped lowering/planning (`emit/rayquery.rs` and `emit/sites/plan.rs`,
    // tag 21), keyed ONLY when `VICTORY_HW_RT=1` and the program is listed in
    // `sites::TABLE`. Toggling `VICTORY_HW_RT` preserves every non-RT entry.
    if feed_hw_rt(&mut f, h, super::sites::hw_rt(), scoped_rayquery(), scoped_sites_plan()) {
        any = true;
    }
    // B1-scoped exact mesh output counts (`emit/meshexact.rs` + `emit/meshcounts.rs`,
    // tag 22), keyed ONLY for mesh shaders (`HwStage::Ms`) — 0% invalidation on VS/PS/CS.
    if feed_mesh_exact(
        &mut f,
        program.as_ref().map(|p| p.stage),
        super::meshexact::mesh_exact(),
        scoped_meshexact(),
        scoped_meshcounts(),
    ) {
        any = true;
    }
    // Sun shadow pyramid point-sample rounding nudge (`by_hash/rounded_point_samples.rs`).
    if rounded_point_samples_of(h) {
        tag!(9);
        f.u64(h);
    }
    // Stripped-form gone marks (`by_hash/stripped_gone.rs`) and open-loop stall
    // guard relaxation (`by_hash/loops_open.rs`).
    if stripped_gone_of(h) {
        tag!(23);
        f.u64(h);
    }
    if loops_open_of(h) {
        tag!(24);
        f.u64(h);
    }
    // NVIDIA wave-pair-first routing for `CS_ShadowRenderTiledCascadesAlphaCB`.
    if nvidia_pair_first_of(h, super::lower::host_is_nvidia()) {
        tag!(25);
        f.u64(h);
    }
    // `perm`: `v_perm_b32` and `v_movrel*` indexed VGPR lowering (`emit/lower/perm.rs`).
    if code_features.perm_or_indexed_vgpr {
        tag!(26);
        f.bytes(scoped_perm());
    }
    // Ultra GI full-res reflection in-place rewrites (`emit/reflection_fullres.rs`)
    // and LDS byte overrides (`by_hash/lds_bytes.rs`).
    if let Some(p) = program.as_ref().filter(|p| p.stage == HwStage::Cs) {
        let len = p.code.len();
        let fnv = code_key(&p.code);
        let lds = lds_rule(len, fnv);
        if super::reflection_fullres::matches_code(len, fnv) || lds.is_some() {
            tag!(27);
            f.usize(len);
            f.u64(fnv);
            if let Some(bytes) = lds {
                f.u32(bytes);
            }
            f.bytes(scoped_reflection_fullres());
        }
    }

    if any { *f.0.finalize().as_bytes() } else { NO_RULES }
}

/// Feeds the B1-scoped exact mesh output counts digests and mode (tag 22) ONLY
/// for mesh shaders (`HwStage::Ms`). Returns whether anything was fed.
fn feed_mesh_exact(
    f: &mut Feed,
    stage: Option<HwStage>,
    mode: super::meshexact::MeshExact,
    meshexact_digest: &[u8; 32],
    meshcounts_digest: &[u8; 32],
) -> bool {
    if stage != Some(HwStage::Ms) {
        return false;
    }
    f.u64(22);
    f.u64(u64::from(mode == super::meshexact::MeshExact::Live));
    f.bytes(meshexact_digest);
    f.bytes(meshcounts_digest);
    true
}

/// Feeds the C2 HWRT per-program site data (tag 8) and scoped subsystem
/// digests (`SCOPED_RAYQUERY`, `SCOPED_SITES_PLAN`, tag 21) when `hw_rt` is on
/// and `h` is listed in `sites::TABLE`. Returns whether anything was fed.
fn feed_hw_rt(
    f: &mut Feed,
    h: u64,
    hw_rt: bool,
    rayquery_digest: &[u8; 32],
    sites_plan_digest: &[u8; 32],
) -> bool {
    if !hw_rt || !super::sites::feed(h, f) {
        return false;
    }
    f.u64(21);
    f.bytes(rayquery_digest);
    f.bytes(sites_plan_digest);
    true
}

/// The encoding [`rules_for`] digests: every number as 8 bytes little-endian,
/// a list with its length first, bytes as they are.
pub(super) struct Feed(blake3::Hasher);

impl Feed {
    pub(super) fn u64(&mut self, v: u64) {
        self.0.update(&v.to_le_bytes());
    }

    pub(super) fn usize(&mut self, v: usize) {
        self.u64(v as u64);
    }

    pub(super) fn u32(&mut self, v: u32) {
        self.u64(u64::from(v));
    }

    pub(super) fn u8(&mut self, v: u8) {
        self.u64(u64::from(v));
    }

    pub(super) fn list<T>(&mut self, items: &[T], mut each: impl FnMut(&mut Self, &T)) {
        self.usize(items.len());
        for item in items {
            each(self, item);
        }
    }

    pub(super) fn bytes(&mut self, v: &[u8]) {
        self.usize(v.len());
        self.0.update(v);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = SHADOW_TILED_CASCADES;

    /// B12: only the matched compute program on Blackwell with a driver in
    /// 616.00..621.00 gets the passes-off form; everything else keeps them.
    #[test]
    fn shadow_policy_reaches_only_the_matched_program_on_affected_blackwell() {
        // Matched, Blackwell, driver in range (617.42 is 61742).
        assert!(shadow_od_policy(HASH, Some(HwStage::Cs), None, Some(61742), true));
        // Range edges: 61600 in, 62099 in; 61599 and 62100 out.
        assert!(shadow_od_policy(HASH, Some(HwStage::Cs), None, Some(61600), true));
        assert!(shadow_od_policy(HASH, Some(HwStage::Cs), None, Some(62099), true));
        assert!(!shadow_od_policy(HASH, Some(HwStage::Cs), None, Some(61599), true));
        assert!(!shadow_od_policy(HASH, Some(HwStage::Cs), None, Some(62100), true));
        // No driver fact: no policy (an offline translate knows no driver).
        assert!(!shadow_od_policy(HASH, Some(HwStage::Cs), None, None, true));
        // Ada/Ampere/Turing (not Blackwell): the full passes, no blocky shadows.
        assert!(!shadow_od_policy(HASH, Some(HwStage::Cs), None, Some(61742), false));
        // Other stages and other hashes are never reached.
        assert!(!shadow_od_policy(HASH, Some(HwStage::Ps), None, Some(61742), true));
        assert!(!shadow_od_policy(HASH, Some(HwStage::Vs), None, Some(61742), true));
        assert!(!shadow_od_policy(HASH, None, None, Some(61742), true));
        assert!(!shadow_od_policy("0000000000000000", Some(HwStage::Cs), None, Some(61742), true));
    }

    /// `VICTORY_NVIDIA_SHADOW_REPLACE`: o3 forces the full passes, od the
    /// passes-off form, 0/off/skip disable the policy; auto/unset detects.
    #[test]
    fn shadow_policy_overrides_force_o3_od_or_off() {
        for value in ["1", "o3", "on", "O3", " o3 "] {
            assert!(
                !shadow_od_policy(HASH, Some(HwStage::Cs), Some(value), Some(61742), true),
                "{value} must force the full passes"
            );
        }
        for value in ["od", "OD", " od "] {
            // Forced even without Blackwell or a driver fact.
            assert!(shadow_od_policy(HASH, Some(HwStage::Cs), Some(value), Some(61742), false));
            assert!(shadow_od_policy(HASH, Some(HwStage::Cs), Some(value), None, false));
        }
        for value in ["0", "off", "skip"] {
            assert!(
                !shadow_od_policy(HASH, Some(HwStage::Cs), Some(value), Some(61742), true),
                "{value} must disable the policy"
            );
        }
        for value in [None, Some("auto"), Some("nonsense")] {
            assert!(shadow_od_policy(HASH, Some(HwStage::Cs), value, Some(61742), true));
            assert!(!shadow_od_policy(HASH, Some(HwStage::Cs), value, Some(61742), false));
        }
        // No override reaches another program.
        assert!(!shadow_od_policy("0000000000000000", Some(HwStage::Cs), Some("od"), Some(61742), true));
        assert!(!shadow_od_policy(HASH, Some(HwStage::Ps), Some("od"), Some(61742), true));
    }

    /// The driver fact keys the matched program's rules and nothing else:
    /// a driver change flips that one digest (PARTIAL), unmatched programs
    /// carry no shadow key at all.
    #[test]
    fn shadow_facts_key_only_the_matched_program() {
        fn digest(hash: &str, stage: Option<HwStage>, blackwell: bool, driver: Option<u32>) -> Option<[u8; 32]> {
            let mut f = Feed(blake3::Hasher::new());
            feed_shadow(&mut f, hash, stage, blackwell, driver, None).then(|| *f.0.finalize().as_bytes())
        }
        let base = digest(HASH, Some(HwStage::Cs), true, Some(61742));
        assert!(base.is_some());
        // Another driver: another key for this program alone.
        assert_ne!(base, digest(HASH, Some(HwStage::Cs), true, Some(61800)));
        // The Blackwell fact and a missing driver fact are keyed too.
        assert_ne!(base, digest(HASH, Some(HwStage::Cs), false, Some(61742)));
        assert_ne!(base, digest(HASH, Some(HwStage::Cs), true, None));
        // Unmatched hash or stage: nothing fed, whatever the facts.
        assert_eq!(digest("0000000000000000", Some(HwStage::Cs), true, Some(61742)), None);
        assert_eq!(digest(HASH, Some(HwStage::Ps), true, Some(61742)), None);
        assert_eq!(digest(HASH, None, true, Some(61742)), None);
        // The override value is part of the same key.
        let mut plain = Feed(blake3::Hasher::new());
        feed_shadow(&mut plain, HASH, Some(HwStage::Cs), true, Some(61742), None);
        let mut forced = Feed(blake3::Hasher::new());
        feed_shadow(&mut forced, HASH, Some(HwStage::Cs), true, Some(61742), Some(std::ffi::OsStr::new("od")));
        assert_ne!(plain.0.finalize(), forced.0.finalize());
    }

    /// Bytes that are no container want no shadow policy (and `rules_for`
    /// of them stays `NO_RULES` whatever the host facts are).
    #[test]
    fn garbage_containers_want_no_shadow_policy() {
        assert!(!shadow_od_wanted(b"not a container"));
        assert!(!shadow_od_wanted(&[]));
        super::super::set_host_nvidia_shadow(true, Some(61742));
        assert_eq!(rules_for(b"not a container"), NO_RULES);
        super::super::set_host_nvidia_shadow(false, None);
    }

    /// C2 HWRT: `VICTORY_HW_RT` is registered in `SWITCHES`, off by default,
    /// and every entry in `sites::TABLE` has a unique hash and consistent
    /// lookup metadata.
    #[test]
    fn hw_rt_defaults_off_and_table_is_consistent() {
        assert!(
            super::super::switches().any(|s| s == "VICTORY_HW_RT"),
            "VICTORY_HW_RT must be captured in SWITCHES"
        );
        if std::env::var_os("VICTORY_HW_RT").is_none() {
            assert!(!super::super::sites::hw_rt(), "VICTORY_HW_RT must default to off");
        }
        let hashes = super::super::sites::table_hashes();
        assert_eq!(hashes.len(), super::super::sites::PROGRAMS);
        assert!(hashes.len() >= 7);
        for (i, &h) in hashes.iter().enumerate() {
            assert_ne!(h, 0);
            assert!(super::super::sites::listed(h));
            assert_eq!(super::super::sites::program(h), Some(i));
            assert_eq!(super::super::sites::program_hash(i), Some(h));
            assert!(
                !hashes[..i].contains(&h),
                "duplicate hash {h:#018x} in sites::TABLE"
            );
        }
        let total = super::super::sites::sites_listed();
        assert!(total > 0);
        for n in 0..total {
            assert!(super::super::sites::counter_site(n).is_some());
            let k = super::super::sites::view_slot(n as u32).expect("view slot");
            assert!(k < u32::from(super::super::sites::RTAS_VIEWS));
        }
    }

    /// C2 HWRT scoped keying: when `VICTORY_HW_RT` is off, nothing is fed even
    /// for listed RT programs; when on, ONLY listed RT programs receive tag 8
    /// and the scoped `SCOPED_RAYQUERY` / `SCOPED_SITES_PLAN` digests, and
    /// flipping either scoped digest changes ONLY listed programs.
    #[test]
    fn hw_rt_rules_key_only_listed_programs_when_enabled() {
        let listed = super::super::sites::first_table_hash();
        let unlisted = 0xdead_beef_cafe_babe;
        assert!(!super::super::sites::listed(unlisted));
        let rq = *scoped_rayquery();
        let plan = *scoped_sites_plan();
        let mut rq_flipped = rq;
        rq_flipped[0] ^= 0xff;
        let mut plan_flipped = plan;
        plan_flipped[0] ^= 0xff;

        let digest = |h: u64, on: bool, r: &[u8; 32], p: &[u8; 32]| -> Option<[u8; 32]> {
            let mut f = Feed(blake3::Hasher::new());
            feed_hw_rt(&mut f, h, on, r, p).then(|| *f.0.finalize().as_bytes())
        };

        // Off: neither listed nor unlisted carries any HWRT rule.
        assert_eq!(digest(listed, false, &rq, &plan), None);
        assert_eq!(digest(unlisted, false, &rq, &plan), None);

        // On: unlisted still carries none; listed gets a digest sensitive to
        // both SCOPED_RAYQUERY and SCOPED_SITES_PLAN.
        assert_eq!(digest(unlisted, true, &rq, &plan), None);
        assert_eq!(digest(unlisted, true, &rq_flipped, &plan), None);
        assert_eq!(digest(unlisted, true, &rq, &plan_flipped), None);

        let base = digest(listed, true, &rq, &plan).expect("listed hash must feed");
        assert_ne!(base, digest(listed, true, &rq_flipped, &plan).expect("rq flip"));
        assert_ne!(base, digest(listed, true, &rq, &plan_flipped).expect("plan flip"));
    }

    #[test]
    fn mesh_exact_rules_key_only_mesh_stage() {
        use super::super::meshexact::MeshExact;
        let me = *scoped_meshexact();
        let mc = *scoped_meshcounts();
        let mut me_flipped = me;
        me_flipped[0] ^= 0xff;
        let digest = |stage: Option<HwStage>, mode: MeshExact, a: &[u8; 32], b: &[u8; 32]| {
            let mut f = Feed(blake3::Hasher::new());
            feed_mesh_exact(&mut f, stage, mode, a, b).then(|| *f.0.finalize().as_bytes())
        };
        for stage in [None, Some(HwStage::Vs), Some(HwStage::Ps), Some(HwStage::Cs)] {
            assert_eq!(digest(stage, MeshExact::Live, &me, &mc), None);
            assert_eq!(digest(stage, MeshExact::Off, &me, &mc), None);
        }
        let live = digest(Some(HwStage::Ms), MeshExact::Live, &me, &mc).expect("Ms feeds");
        let off = digest(Some(HwStage::Ms), MeshExact::Off, &me, &mc).expect("Ms feeds");
        let flipped = digest(Some(HwStage::Ms), MeshExact::Live, &me_flipped, &mc).expect("Ms feeds");
        assert_ne!(live, off);
        assert_ne!(live, flipped);
    }

    #[test]
    fn postfx_key_is_identity_when_default_and_distinct_when_stripped() {
        use super::super::postfx::Strips;
        let rules = [0x5Au8; 32];
        assert_eq!(postfx_key(rules, Strips::default()), rules);
        let vig = postfx_key(rules, Strips { vignette: true, ..Strips::default() });
        let dof = postfx_key(rules, Strips { dof: true, ..Strips::default() });
        let both = postfx_key(rules, Strips { vignette: true, dof: true, ..Strips::default() });
        assert_ne!(vig, rules);
        assert_ne!(dof, rules);
        assert_ne!(vig, dof);
        assert_ne!(both, vig);
        assert_ne!(both, dof);
    }

    #[test]
    fn wave1_scoped_tables_and_routes_are_consistent() {
        // Sun shadow pyramid point-sample rounding.
        assert!(rounded_point_samples_of(0x52a8_6f2c_41d1_882b));
        assert!(!rounded_point_samples_of(0x1111_2222_3333_4444));
        assert!(!rounded_points_on());
        with_rounded_points(true, || assert!(rounded_points_on()));
        assert!(!rounded_points_on());

        // Every `LOOPS_OPEN` entry is also in `STRIPPED_GONE`, while
        // `CS_TV_Tiled` (`0x5dc3b25986622949`) stays cautiously guarded.
        assert!(!loops_open::LOOPS_OPEN.is_empty());
        for &h in loops_open::LOOPS_OPEN {
            assert!(
                stripped_gone_of(h),
                "LOOPS_OPEN hash {h:016x} must also be listed in STRIPPED_GONE"
            );
        }
        assert!(stripped_gone_of(0x5dc3_b259_8662_2949));
        assert!(!loops_open_of(0x5dc3_b259_8662_2949));

        // NVIDIA wave-pair-first route only activates for `922e1d0ee1e19a85` on NVIDIA.
        assert!(nvidia_pair_first_of(NVIDIA_PAIR_FIRST, true));
        assert!(!nvidia_pair_first_of(NVIDIA_PAIR_FIRST, false));
        assert!(!nvidia_pair_first_of(0x191e_caed_66ee_a3b1, true));

        // Ultra GI full-res reflection LDS overrides.
        assert_eq!(lds_rule(8512, 0x425f_4f8e_ab8c_7578), Some(4608));
        assert_eq!(lds_rule(9728, 0x4a91_3b36_d8c4_f41d), Some(4608));
        assert_eq!(lds_rule(8512, 0), None);
    }
}
